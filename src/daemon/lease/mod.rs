use std::fs::{File, OpenOptions};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use aws_sdk_s3::config::http::HttpResponse;
use aws_sdk_s3::error::SdkError;
use aws_sdk_s3::primitives::ByteStream;
use fs2::FileExt;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::mgmt::dto::config::RemoteStorageConfig;

const LEASE_KEY: &str = "control-plane/.lock";
const LOCAL_LOCK_FILENAME: &str = ".lock";
const LEASE_TTL: Duration = Duration::from_secs(300);
const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(60);

#[derive(Debug)]
pub enum LeaseError {
    LocalAlreadyHeld { path: PathBuf },
    S3AlreadyHeld { bucket: String, key: String },
    LocalIo { reason: String },
    S3Error { reason: String },
}

impl std::fmt::Display for LeaseError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            LeaseError::LocalAlreadyHeld { path } => {
                write!(f, "local lock already held at {}", path.display())
            }
            LeaseError::S3AlreadyHeld { bucket, key } => {
                write!(f, "S3 lease already held at s3://{}/{}", bucket, key)
            }
            LeaseError::LocalIo { reason } => write!(f, "local lock io error: {}", reason),
            LeaseError::S3Error { reason } => write!(f, "S3 lock error: {}", reason),
        }
    }
}

impl std::error::Error for LeaseError {}

struct S3Component {
    client: aws_sdk_s3::Client,
    bucket: String,
    etag: Arc<Mutex<String>>,
    heartbeat: JoinHandle<()>,
    stop: CancellationToken,
}

pub struct DaemonLease {
    local_lock_path: PathBuf,
    local_lock_file: Option<File>,
    s3: Option<S3Component>,
    lost: CancellationToken,
}

impl DaemonLease {
    pub async fn acquire(
        daemon_directory: &Path,
        remote_storage_config: Option<&RemoteStorageConfig>,
    ) -> Result<Self, LeaseError> {
        let local_lock_path = daemon_directory.join(LOCAL_LOCK_FILENAME);
        let local_lock_file = acquire_local_lock(&local_lock_path)?;

        let lost = CancellationToken::new();
        let s3 = match remote_storage_config {
            Some(remote) => Some(acquire_s3_lock(remote, lost.clone()).await?),
            None => None,
        };

        Ok(Self {
            local_lock_path,
            local_lock_file: Some(local_lock_file),
            s3,
            lost,
        })
    }

    pub fn lost_token(&self) -> CancellationToken {
        self.lost.clone()
    }

    pub async fn release(mut self) {
        if let Some(s3) = self.s3.take() {
            s3.stop.cancel();
            let _ = s3.heartbeat.await;
            if self.lost.is_cancelled() {
                tracing::warn!(
                    "Daemon lease s3://{}/{} was lost, leaving it to its current holder",
                    s3.bucket,
                    LEASE_KEY
                );
            } else {
                let etag = s3.etag.lock().unwrap().clone();
                match s3
                    .client
                    .delete_object()
                    .bucket(&s3.bucket)
                    .key(LEASE_KEY)
                    .if_match(etag)
                    .send()
                    .await
                {
                    Ok(_) => tracing::info!(
                        "Daemon lease released (s3://{}/{})",
                        s3.bucket,
                        LEASE_KEY
                    ),
                    Err(error) => tracing::warn!(
                        "Failed to delete S3 lock object s3://{}/{}: {}. It can be taken over after {}s without renewal.",
                        s3.bucket,
                        LEASE_KEY,
                        error,
                        LEASE_TTL.as_secs()
                    ),
                }
            }
        }

        self.local_lock_file.take();
        tracing::info!(
            "Daemon lease released ({})",
            self.local_lock_path.display()
        );
    }
}

fn acquire_local_lock(path: &Path) -> Result<File, LeaseError> {
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)
        .map_err(|error| LeaseError::LocalIo {
            reason: error.to_string(),
        })?;

    match file.try_lock_exclusive() {
        Ok(()) => Ok(file),
        Err(error) if error.raw_os_error() == fs2::lock_contended_error().raw_os_error() => {
            Err(LeaseError::LocalAlreadyHeld {
                path: path.to_path_buf(),
            })
        }
        Err(error) => Err(LeaseError::LocalIo {
            reason: error.to_string(),
        }),
    }
}

async fn acquire_s3_lock(
    remote_storage_config: &RemoteStorageConfig,
    lost: CancellationToken,
) -> Result<S3Component, LeaseError> {
    let client = remote_storage_config.s3_client().await;
    let bucket = remote_storage_config.bucket.clone();
    let instance_id = Uuid::new_v4();
    let already_held = || LeaseError::S3AlreadyHeld {
        bucket: bucket.clone(),
        key: LEASE_KEY.to_string(),
    };

    let etag = loop {
        let error = match client
            .put_object()
            .bucket(&bucket)
            .key(LEASE_KEY)
            .if_none_match("*")
            .body(lease_body(instance_id))
            .send()
            .await
        {
            Ok(output) => break required_etag(output.e_tag())?,
            Err(error) => error,
        };
        if response_status(&error) != Some(412) {
            return Err(LeaseError::S3Error {
                reason: error.to_string(),
            });
        }

        let Some((observed_etag, owned)) = read_lease(&client, &bucket, instance_id).await? else {
            continue;
        };
        if owned {
            break observed_etag;
        }
        tracing::warn!(
            "Daemon lease s3://{}/{} is held, waiting {}s to see whether it is renewed",
            bucket,
            LEASE_KEY,
            LEASE_TTL.as_secs()
        );
        tokio::time::sleep(LEASE_TTL).await;
        let Some((current_etag, _)) = read_lease(&client, &bucket, instance_id).await? else {
            continue;
        };
        if current_etag != observed_etag {
            return Err(already_held());
        }

        match client
            .put_object()
            .bucket(&bucket)
            .key(LEASE_KEY)
            .if_match(current_etag)
            .body(lease_body(instance_id))
            .send()
            .await
        {
            Ok(output) => {
                tracing::warn!(
                    "Took over stale daemon lease s3://{}/{} that was not renewed for {}s",
                    bucket,
                    LEASE_KEY,
                    LEASE_TTL.as_secs()
                );
                break required_etag(output.e_tag())?;
            }
            Err(error) if response_status(&error) == Some(404) => continue,
            Err(error) if matches!(response_status(&error), Some(409) | Some(412)) => {
                match read_lease(&client, &bucket, instance_id).await? {
                    Some((owned_etag, true)) => break owned_etag,
                    _ => return Err(already_held()),
                }
            }
            Err(error) => {
                return Err(LeaseError::S3Error {
                    reason: error.to_string(),
                });
            }
        }
    };

    let etag = Arc::new(Mutex::new(etag));
    let stop = CancellationToken::new();
    let heartbeat = tokio::spawn(run_heartbeat(
        client.clone(),
        bucket.clone(),
        instance_id,
        Arc::clone(&etag),
        stop.clone(),
        lost,
    ));

    Ok(S3Component {
        client,
        bucket,
        etag,
        heartbeat,
        stop,
    })
}

async fn run_heartbeat(
    client: aws_sdk_s3::Client,
    bucket: String,
    instance_id: Uuid,
    etag: Arc<Mutex<String>>,
    stop: CancellationToken,
    lost: CancellationToken,
) {
    let mut last_renewed = Instant::now();
    loop {
        tokio::select! {
            _ = stop.cancelled() => return,
            _ = tokio::time::sleep(HEARTBEAT_INTERVAL) => {}
        }

        let current_etag = etag.lock().unwrap().clone();
        match client
            .put_object()
            .bucket(&bucket)
            .key(LEASE_KEY)
            .if_match(current_etag)
            .body(lease_body(instance_id))
            .send()
            .await
        {
            Ok(output) => match output.e_tag() {
                Some(renewed_etag) => {
                    *etag.lock().unwrap() = renewed_etag.to_string();
                    last_renewed = Instant::now();
                }
                None => tracing::warn!(
                    "Daemon lease renewal of s3://{}/{} returned no ETag",
                    bucket,
                    LEASE_KEY
                ),
            },
            Err(error) if matches!(response_status(&error), Some(404) | Some(412)) => {
                match read_lease(&client, &bucket, instance_id).await {
                    Ok(Some((owned_etag, true))) => {
                        *etag.lock().unwrap() = owned_etag;
                        last_renewed = Instant::now();
                    }
                    Ok(_) => {
                        tracing::error!(
                            "Daemon lease s3://{}/{} was taken over by another neond process",
                            bucket,
                            LEASE_KEY
                        );
                        lost.cancel();
                        return;
                    }
                    Err(error) => tracing::warn!(
                        "Failed to verify daemon lease s3://{}/{}: {}",
                        bucket,
                        LEASE_KEY,
                        error
                    ),
                }
            }
            Err(error) => tracing::warn!(
                "Failed to renew daemon lease s3://{}/{}: {}",
                bucket,
                LEASE_KEY,
                error
            ),
        }

        if last_renewed.elapsed() >= LEASE_TTL - HEARTBEAT_INTERVAL {
            tracing::error!(
                "Daemon lease s3://{}/{} was not renewed for {}s and may be taken over",
                bucket,
                LEASE_KEY,
                last_renewed.elapsed().as_secs()
            );
            lost.cancel();
            return;
        }
    }
}

fn lease_body(instance_id: Uuid) -> ByteStream {
    ByteStream::from(
        format!("{}:{}", instance_id, chrono::Utc::now().timestamp_millis()).into_bytes(),
    )
}

fn response_status<E>(error: &SdkError<E, HttpResponse>) -> Option<u16> {
    error
        .raw_response()
        .map(|response| response.status().as_u16())
}

fn required_etag(etag: Option<&str>) -> Result<String, LeaseError> {
    etag.map(str::to_string).ok_or_else(|| LeaseError::S3Error {
        reason: "S3 response is missing the ETag of the lease object".to_string(),
    })
}

async fn read_lease(
    client: &aws_sdk_s3::Client,
    bucket: &str,
    instance_id: Uuid,
) -> Result<Option<(String, bool)>, LeaseError> {
    let output = match client.get_object().bucket(bucket).key(LEASE_KEY).send().await {
        Ok(output) => output,
        Err(error) if response_status(&error) == Some(404) => return Ok(None),
        Err(error) => {
            return Err(LeaseError::S3Error {
                reason: error.to_string(),
            });
        }
    };
    let etag = required_etag(output.e_tag())?;
    let body = output
        .body
        .collect()
        .await
        .map_err(|error| LeaseError::S3Error {
            reason: error.to_string(),
        })?
        .into_bytes();
    let owned = body.starts_with(format!("{}:", instance_id).as_bytes());
    Ok(Some((etag, owned)))
}