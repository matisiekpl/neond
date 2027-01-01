pub mod admin;
pub mod settings;

use base64::prelude::*;
use hmac::Hmac;
use hmac::Mac;
use neon_compute_api::responses::{ComputeConfig, ComputeCtlConfig};
use neon_compute_api::spec::{
    Cluster, ComputeAudit, ComputeMode, ComputeSpec, Database, PageserverConnectionInfo,
    PageserverShardConnectionInfo, PageserverShardInfo, PgIdent, Role,
};
use neon_utils::auth::Scope;
use neon_utils::id::{NodeId, TenantId, TimelineId};
use neon_utils::shard::{ShardCount, ShardIndex};
use rcgen::{
    BasicConstraints, CertificateParams, DistinguishedName, DnValue, ExtendedKeyUsagePurpose, IsCa,
    Issuer, KeyPair, KeyUsagePurpose,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::str::FromStr;
use std::time::Duration;
use tempfile::TempDir;

use crate::mgmt::service::logs::{LogChannel, LogStream, LogsService};
use crate::utils::death;
#[cfg(unix)]
use crate::utils::process_group;
use crate::utils::stdout::wait_for_output_timeout;

use crate::mgmt::model::branch::Branch;
use admin::AdminConnection;
use settings::ComputeSettings;
use crate::mgmt::model::project::PgVersion;
use neon_control_plane::postgresql_conf::PostgresConf;
use postgres_protocol::authentication::sasl::{ChannelBinding, ScramSha256};

use crate::mgmt::dto::config::Config;
use crate::mgmt::dto::error::{AppError, Result};
use base64::{Engine as _, engine::general_purpose};
use rand::{Rng, RngCore};

fn path_str<'path>(path: &'path std::path::Path) -> Result<&'path str> {
    path.to_str()
        .ok_or_else(|| AppError::ComputeProcessStartupFailed {
            reason: format!("path contains non-UTF-8 characters: {}", path.display()),
        })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, diesel_derive_enum::DbEnum)]
#[ExistingTypePath = "crate::mgmt::schema::schema::sql_types::ComputeEndpointStatus"]
#[serde(rename_all = "lowercase")]
pub enum ComputeEndpointStatus {
    Starting,
    Running,
    Stopping,
    Stopped,
    Failed,
}

pub struct ComputeEndpoint {
    branch: Branch,
    pg_version: PgVersion,
    port: Option<u16>,
    preferred_port: Option<u16>,
    metrics_port: Option<u16>,
    pooler_port: Option<u16>,
    preferred_pooler_port: Option<u16>,
    pid: Option<u32>,
    pgbouncer_pid: Option<u32>,
    compute_dir: TempDir,
    socket_directory: TempDir,
    child: Option<Child>,
    pgbouncer_child: Option<Child>,
    status: ComputeEndpointStatus,
    channel_binding_signature: Option<Vec<u8>>,
    config: Config,
    logs_service: Arc<LogsService>,
}

#[derive(Clone)]
pub struct ComputeEndpointInfo {
    pub(crate) status: ComputeEndpointStatus,
    pub(crate) port: u16,
    pub(crate) pooler_port: Option<u16>,
    pub(crate) admin_connection: AdminConnection,
}

impl ComputeEndpoint {
    pub fn new(
        config: Config,
        branch: Branch,
        pg_version: PgVersion,
        preferred_port: Option<u16>,
        preferred_pooler_port: Option<u16>,
        logs_service: Arc<LogsService>,
    ) -> Result<Self> {
        let pgdata_dir = TempDir::with_prefix(format!("compute_{}_", branch.timeline_id))
            .map_err(|error| AppError::ComputeStartupFailed {
                reason: error.to_string(),
            })?;
        let socket_directory = tempfile::Builder::new()
            .prefix("neond_")
            .rand_bytes(16)
            .permissions(fs::Permissions::from_mode(0o700))
            .tempdir_in("/tmp")
            .map_err(|error| AppError::ComputeStartupFailed {
                reason: format!("failed to create socket directory: {}", error),
            })?;

        Ok(Self {
            config,
            branch,
            pg_version,
            port: None,
            preferred_port,
            metrics_port: None,
            pooler_port: None,
            preferred_pooler_port,
            pid: None,
            pgbouncer_pid: None,
            compute_dir: pgdata_dir,
            socket_directory,
            child: None,
            pgbouncer_child: None,
            status: ComputeEndpointStatus::Stopped,
            channel_binding_signature: None,
            logs_service,
        })
    }

    pub fn get_branch(&self) -> &Branch {
        &self.branch
    }

    pub fn launch(&mut self) -> Result<()> {
        if self.status == ComputeEndpointStatus::Running {
            return Err(AppError::ComputeStartupFailed {
                reason: "Compute endpoint is already running".to_string(),
            });
        }
        if self.status == ComputeEndpointStatus::Starting {
            return Err(AppError::ComputeStartupFailed {
                reason: "Compute endpoint is already starting".to_string(),
            });
        }
        if self.status == ComputeEndpointStatus::Stopping {
            return Err(AppError::ComputeStartupFailed {
                reason: "Compute endpoint is currently stopping".to_string(),
            });
        }

        let port = self.resolve_port()?;
        self.port = Some(port);

        self.status = ComputeEndpointStatus::Starting;

        self.generate_certificates()?;
        let config = self.generate_config()?;
        let config_path = self.compute_dir.path().join("config.json");
        let config_json = serde_json::to_string_pretty(&config).map_err(|error| {
            AppError::ComputeProcessStartupFailed {
                reason: error.to_string(),
            }
        })?;
        fs::write(&config_path, config_json).map_err(|error| {
            AppError::ComputeProcessStartupFailed {
                reason: error.to_string(),
            }
        })?;

        let compute_ctl_binary = self.config.neon_binaries_directory.join("compute_ctl");
        let pgbin = self
            .config
            .pg_install_directory
            .join(format!("{}/bin/postgres", self.pg_version));

        let connection_string = format!(
            "postgresql://cloud_admin@{}:{}/postgres",
            path_str(self.socket_directory.path())?.replace('/', "%2F"),
            port
        );

        let mut cmd = Command::new(&compute_ctl_binary);
        death::configure_death_signal(&mut cmd);

        let metrics_port =
            crate::utils::ports::allocate_random_port().map_err(|error| {
                AppError::ComputeProcessStartupFailed {
                    reason: format!("failed to allocate metrics port: {}", error),
                }
            })?;
        self.metrics_port = Some(metrics_port);

        let pg_data_path = self.compute_dir.path().join("pg_data");
        let mut child = cmd
            .env_clear()
            .env("OTEL_SDK_DISABLED", "true")
            .env("MALLOC_ARENA_MAX", "2")
            .env("MALLOC_MMAP_THRESHOLD_", "131072")
            .arg("--pgdata")
            .arg(path_str(&pg_data_path)?)
            .arg("--pgbin")
            .arg(path_str(&pgbin)?)
            .arg("--compute-id")
            .arg(format!("compute-{}", self.branch.timeline_id))
            .arg("--connstr")
            .arg(&connection_string)
            .arg("--config")
            .arg(path_str(&config_path)?)
            .arg("--external-http-port")
            .arg(metrics_port.to_string())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|error| AppError::ComputeProcessStartupFailed {
                reason: error.to_string(),
            })?;

        let pid = child.id();
        self.pid = Some(pid);

        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| AppError::ComputeProcessStartupFailed {
                reason: "stdout was not piped".to_string(),
            })?;

        let stderr = child
            .stderr
            .take()
            .ok_or_else(|| AppError::ComputeProcessStartupFailed {
                reason: "stderr was not piped".to_string(),
            })?;

        let branch_id = self.branch.id;

        let stdout_logs = Arc::clone(&self.logs_service);
        std::thread::spawn(move || {
            use std::io::BufRead;
            let reader = std::io::BufReader::new(stdout);
            for line in reader.lines() {
                if let Ok(line) = line {
                    stdout_logs.ingest(LogChannel::ComputeEndpoint(branch_id), line, LogStream::Stdout);
                }
            }
        });

        let stderr_logs = Arc::clone(&self.logs_service);
        let stderr_sink: Box<dyn Fn(String) + Send + 'static> = Box::new(move |line: String| {
            stderr_logs.ingest(LogChannel::ComputeEndpoint(branch_id), line, LogStream::Stderr);
        });

        let result = wait_for_output_timeout(
            stderr,
            "listening on Unix socket",
            true,
            true,
            Some(std::time::Duration::from_secs(50)),
            Some(stderr_sink),
        );

        if let Err(e) = result {
            tracing::error!(
                "Compute endpoint {} failed to start: {}",
                self.branch.timeline_id,
                e
            );
            #[cfg(unix)]
            unsafe {
                libc::killpg(pid as i32, libc::SIGKILL);
            }
            child.kill().ok();
            child.wait().ok();
            self.status = ComputeEndpointStatus::Failed;
            self.pid = None;
            self.metrics_port = None;
            return Err(AppError::ComputeProcessStartupFailed {
                reason: e.to_string(),
            });
        }

        self.child = Some(child);

        if let Err(e) = self.start_pgbouncer() {
            tracing::error!(
                "Failed to start pgbouncer for compute endpoint {}, continuing without pooling: {}",
                self.branch.timeline_id,
                e
            );
        }

        self.status = ComputeEndpointStatus::Running;
        tracing::info!(
            "Compute endpoint {} started on PID: {}, port: {}",
            self.branch.timeline_id,
            pid,
            port,
        );

        Ok(())
    }

    fn start_pgbouncer(&mut self) -> Result<()> {
        let pgbouncer_bin = match self.config.pgbouncer_bin.clone() {
            Some(path) => path,
            None => {
                tracing::info!(
                    "pgbouncer disabled (binary not found); skipping pooler for branch {}",
                    self.branch.timeline_id
                );
                return Ok(());
            }
        };

        let pg_port = self.port.ok_or_else(|| AppError::ComputeProcessStartupFailed {
            reason: "postgres port not allocated before pgbouncer startup".to_string(),
        })?;

        let pooler_port = self.resolve_pooler_port()?;
        self.pooler_port = Some(pooler_port);

        let compute_dir = self.compute_dir.path();
        let userlist_path = compute_dir.join("userlist.txt");
        let userlist_contents = format!("\"postgres\" \"{}\"\n", self.branch.password);
        fs::write(&userlist_path, userlist_contents).map_err(|error| {
            AppError::ComputeProcessStartupFailed {
                reason: format!("failed to write userlist.txt: {}", error),
            }
        })?;

        let config_path = compute_dir.join("pgbouncer.ini");
        let server_pem_path = compute_dir.join("server.pem");
        let server_key_path = compute_dir.join("server.key");

        let mut conf = ini::Ini::new();
        conf.with_section(Some("databases")).set(
            "*",
            format!("host=127.0.0.1 port={} auth_user=postgres", pg_port),
        );
        conf.with_section(Some("pgbouncer"))
            .set("listen_addr", "0.0.0.0")
            .set("listen_port", pooler_port.to_string())
            .set("unix_socket_dir", "")
            .set("auth_type", "scram-sha-256")
            .set("auth_user", "postgres")
            .set("auth_file", path_str(&userlist_path)?)
            .set(
                "auth_query",
                "SELECT usename, passwd FROM pg_catalog.pg_shadow WHERE usename=$1 AND NOT usesuper AND passwd IS NOT NULL AND (valuntil IS NULL OR valuntil > now())",
            )
            .set("pool_mode", "transaction")
            .set("max_client_conn", "1000")
            .set("default_pool_size", "20")
            .set("min_pool_size", "0")
            .set("reserve_pool_size", "5")
            .set("server_reset_query", "DISCARD ALL")
            .set("ignore_startup_parameters", "extra_float_digits,search_path,options")
            .set("server_tls_sslmode", "disable")
            .set("client_tls_sslmode", "require")
            .set("client_tls_key_file", path_str(&server_key_path)?)
            .set("client_tls_cert_file", path_str(&server_pem_path)?)
            .set("log_connections", "1")
            .set("log_disconnections", "1")
            .set("log_pooler_errors", "1")
            .set("application_name_add_host", "1");

        let mut write_opts = ini::WriteOption::default();
        write_opts.kv_separator = " = ";
        conf.write_to_file_opt(&config_path, write_opts).map_err(|error| {
            AppError::ComputeProcessStartupFailed {
                reason: format!("failed to write pgbouncer.ini: {}", error),
            }
        })?;

        let mut cmd = Command::new(&pgbouncer_bin);
        death::configure_death_signal(&mut cmd);

        let mut child = cmd
            .env_clear()
            .arg("-q")
            .arg(path_str(&config_path)?)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|error| AppError::ComputeProcessStartupFailed {
                reason: format!("failed to spawn pgbouncer: {}", error),
            })?;

        let pgbouncer_pid = child.id();
        self.pgbouncer_pid = Some(pgbouncer_pid);

        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| AppError::ComputeProcessStartupFailed {
                reason: "pgbouncer stdout was not piped".to_string(),
            })?;

        let stderr = child
            .stderr
            .take()
            .ok_or_else(|| AppError::ComputeProcessStartupFailed {
                reason: "pgbouncer stderr was not piped".to_string(),
            })?;

        let branch_id = self.branch.id;

        let stdout_logs = Arc::clone(&self.logs_service);
        std::thread::spawn(move || {
            use std::io::BufRead;
            let reader = std::io::BufReader::new(stdout);
            for line in reader.lines().map_while(|line| line.ok()) {
                stdout_logs.ingest(LogChannel::Pgbouncer(branch_id), line, LogStream::Stdout);
            }
        });

        let stderr_logs = Arc::clone(&self.logs_service);
        std::thread::spawn(move || {
            use std::io::BufRead;
            let reader = std::io::BufReader::new(stderr);
            for line in reader.lines().map_while(|line| line.ok()) {
                stderr_logs.ingest(LogChannel::Pgbouncer(branch_id), line, LogStream::Stderr);
            }
        });

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
        let address: std::net::SocketAddr = format!("127.0.0.1:{}", pooler_port)
            .parse()
            .map_err(|_| AppError::ComputeSocketAddressInvalid {
                addr: format!("127.0.0.1:{}", pooler_port),
            })?;
        let mut ready = false;
        while std::time::Instant::now() < deadline {
            if std::net::TcpStream::connect_timeout(
                &address,
                std::time::Duration::from_millis(200),
            )
            .is_ok()
            {
                ready = true;
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }

        if !ready {
            child.kill().ok();
            child.wait().ok();
            self.pgbouncer_pid = None;
            self.pooler_port = None;
            return Err(AppError::ComputeProcessStartupFailed {
                reason: "pgbouncer did not start listening within timeout".to_string(),
            });
        }

        self.pgbouncer_child = Some(child);
        tracing::info!(
            "pgbouncer for branch {} started on PID: {}, port: {}",
            self.branch.timeline_id,
            pgbouncer_pid,
            pooler_port,
        );

        Ok(())
    }

    async fn stop_pgbouncer(&mut self) {
        if let Some(mut child) = self.pgbouncer_child.take() {
            #[cfg(unix)]
            {
                let pid = child.id() as i32;
                if unsafe { libc::killpg(pid, libc::SIGINT) } != 0 {
                    tracing::warn!(
                        "Failed to signal pgbouncer process group {}: {}",
                        pid,
                        std::io::Error::last_os_error()
                    );
                }
                for _ in 0..50 {
                    match child.try_wait() {
                        Ok(Some(_)) => {
                            self.pgbouncer_pid = None;
                            self.pooler_port = None;
                            self.logs_service
                                .drop_channel(LogChannel::Pgbouncer(self.branch.id));
                            return;
                        }
                        Ok(None) => {
                            tokio::time::sleep(std::time::Duration::from_millis(100)).await
                        }
                        Err(_) => break,
                    }
                }
            }
            child.kill().ok();
            child.wait().ok();
        }
        self.pgbouncer_pid = None;
        self.pooler_port = None;
        self.logs_service
            .drop_channel(LogChannel::Pgbouncer(self.branch.id));
    }

    pub async fn shutdown(&mut self) -> Result<()> {
        if self.status == ComputeEndpointStatus::Stopped {
            return Err(AppError::ComputeShutdownFailed {
                reason: "Compute endpoint is already stopped".to_string(),
            });
        }
        if self.status == ComputeEndpointStatus::Stopping {
            return Err(AppError::ComputeShutdownFailed {
                reason: "Compute endpoint is already stopping".to_string(),
            });
        }

        self.status = ComputeEndpointStatus::Stopping;

        self.stop_pgbouncer().await;

        if let Some(mut child) = self.child.take() {
            #[cfg(unix)]
            {
                let pid = child.id() as i32;
                tracing::debug!("Sending SIGINT to compute process group: {}", pid);
                if unsafe { libc::killpg(pid, libc::SIGINT) } != 0 {
                    tracing::warn!(
                        "Failed to signal compute process group {}: {}",
                        pid,
                        std::io::Error::last_os_error()
                    );
                }
                let mut compute_ctl_exited = false;
                for _ in 0..50 {
                    match child.try_wait() {
                        Ok(Some(_)) => {
                            compute_ctl_exited = true;
                            break;
                        }
                        Ok(None) => {
                            tokio::time::sleep(std::time::Duration::from_millis(100)).await
                        }
                        Err(e) => {
                            tracing::warn!(
                                "Error waiting for compute endpoint {}: {}",
                                self.branch.timeline_id,
                                e
                            );
                            break;
                        }
                    }
                }
                if !compute_ctl_exited {
                    tracing::warn!(
                        "Compute endpoint {} did not stop gracefully, sending SIGKILL",
                        self.branch.timeline_id
                    );
                }
            }
            child.kill().ok();
            child.wait().ok();
            #[cfg(unix)]
            self.stop_process_group(child.id() as i32).await;
        }

        self.status = ComputeEndpointStatus::Stopped;
        self.pid = None;
        self.metrics_port = None;
        tracing::info!("Compute endpoint {} stopped", self.branch.timeline_id);
        Ok(())
    }

    #[cfg(unix)]
    async fn stop_process_group(&self, process_group_id: i32) {
        for (timeout_seconds, signal) in [(30, libc::SIGQUIT), (10, libc::SIGKILL)] {
            if process_group::wait_for_exit(process_group_id, Duration::from_secs(timeout_seconds)).await {
                return;
            }
            tracing::warn!(
                "Postgres of compute endpoint {} is still running after {} seconds, sending signal {}",
                self.branch.timeline_id,
                timeout_seconds,
                signal
            );
            unsafe { libc::killpg(process_group_id, signal) };
        }
        process_group::wait_for_exit(process_group_id, Duration::from_secs(5)).await;
    }

    pub fn get_status(&self) -> ComputeEndpointStatus {
        self.status
    }

    pub fn get_port(&self) -> u16 {
        self.port.unwrap_or(0)
    }

    pub fn get_admin_connection(&self) -> AdminConnection {
        AdminConnection {
            socket_directory: self.socket_directory.path().to_path_buf(),
            port: self.get_port(),
        }
    }

    pub fn get_pid(&self) -> Option<u32> {
        self.pid
    }

    pub fn get_metrics_port(&self) -> Option<u16> {
        self.metrics_port
    }

    pub fn get_pooler_port(&self) -> Option<u16> {
        self.pooler_port
    }

    fn scram_password(&self) -> String {
        postgres_protocol::password::scram_sha_256(
            String::from(self.branch.password.clone()).as_bytes(),
        )
    }

    fn generate_certificates(&mut self) -> Result<()> {
        let cert_error = |component: &str, reason: String| AppError::ComputeCertificateGenerationFailed {
            component: component.to_string(),
            reason,
        };
        let write_cert_file = |path: std::path::PathBuf, contents: String, component: &str| -> Result<()> {
            fs::write(path, contents).map_err(|error| cert_error(component, error.to_string()))
        };
        let printable = |value: &str, component: &str| -> Result<DnValue> {
            value
                .try_into()
                .map(DnValue::PrintableString)
                .map_err(|error: rcgen::Error| cert_error(component, error.to_string()))
        };

        let ca_key = KeyPair::generate().map_err(|error| cert_error("ca_key", error.to_string()))?;
        let mut ca_params = CertificateParams::default();
        ca_params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        ca_params.key_usages = vec![KeyUsagePurpose::KeyCertSign, KeyUsagePurpose::CrlSign];
        ca_params.distinguished_name = {
            let mut dn = DistinguishedName::new();
            dn.push(rcgen::DnType::CommonName, printable("neond", "ca_cert")?);
            dn
        };
        let ca_cert = ca_params
            .self_signed(&ca_key)
            .map_err(|error| cert_error("ca_cert", error.to_string()))?;

        let issuer = Issuer::new(ca_params, &ca_key);

        write_cert_file(
            self.compute_dir.path().join("root_ca.pem"),
            ca_cert.pem(),
            "root_ca.pem",
        )?;
        write_cert_file(
            self.compute_dir.path().join("root_ca.key"),
            ca_key.serialize_pem(),
            "root_ca.key",
        )?;

        let server_key =
            KeyPair::generate().map_err(|error| cert_error("server_key", error.to_string()))?;
        let mut server_params = CertificateParams::new(vec!["localhost".to_string()])
            .map_err(|error| cert_error("server_params", error.to_string()))?;
        server_params.distinguished_name = {
            let mut dn = DistinguishedName::new();
            dn.push(
                rcgen::DnType::CommonName,
                printable("neond-server", "server_cert")?,
            );
            dn
        };
        server_params.key_usages = vec![KeyUsagePurpose::DigitalSignature];
        let server_cert = server_params
            .signed_by(&server_key, &issuer)
            .map_err(|error| cert_error("server_cert", error.to_string()))?;

        write_cert_file(
            self.compute_dir.path().join("server.pem"),
            server_cert.pem(),
            "server.pem",
        )?;
        let server_key_path = self.compute_dir.path().join("server.key");
        write_cert_file(
            server_key_path.clone(),
            server_key.serialize_pem(),
            "server.key",
        )?;
        #[cfg(unix)]
        {
            fs::set_permissions(&server_key_path, fs::Permissions::from_mode(0o600))
                .map_err(|error| cert_error("server.key_permissions", error.to_string()))?;
        }

        let client_key =
            KeyPair::generate().map_err(|error| cert_error("client_key", error.to_string()))?;
        let mut client_params = CertificateParams::default();
        client_params.distinguished_name = {
            let mut dn = DistinguishedName::new();
            dn.push(
                rcgen::DnType::CommonName,
                printable("neond-client", "client_cert")?,
            );
            dn
        };
        client_params.key_usages = vec![KeyUsagePurpose::DigitalSignature];
        client_params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ClientAuth];
        let client_cert = client_params
            .signed_by(&client_key, &issuer)
            .map_err(|error| cert_error("client_cert", error.to_string()))?;

        write_cert_file(
            self.compute_dir.path().join("client.pem"),
            client_cert.pem(),
            "client.pem",
        )?;
        write_cert_file(
            self.compute_dir.path().join("client.key"),
            client_key.serialize_pem(),
            "client.key",
        )?;

        let cert_der = server_cert.der();
        let channel_binding_signature = Sha256::digest(cert_der.as_ref()).to_vec();
        self.channel_binding_signature = Some(channel_binding_signature);
        Ok(())
    }

    fn resolve_port(&self) -> Result<u16> {
        if let Some(preferred) = self.preferred_port {
            if std::net::TcpListener::bind(("127.0.0.1", preferred)).is_ok() {
                return Ok(preferred);
            }
            tracing::warn!(
                "Preferred port {} for branch {} is unavailable, falling back to random port",
                preferred,
                self.branch.timeline_id
            );
        }
        self.generate_random_port()
    }

    fn resolve_pooler_port(&self) -> Result<u16> {
        if let Some(preferred) = self.preferred_pooler_port {
            if std::net::TcpListener::bind(("127.0.0.1", preferred)).is_ok() {
                return Ok(preferred);
            }
            tracing::warn!(
                "Preferred pooler port {} for branch {} is unavailable, falling back to random port",
                preferred,
                self.branch.timeline_id
            );
        }
        self.generate_random_port()
    }

    fn generate_random_port(&self) -> Result<u16> {
        const MAX_ATTEMPTS: usize = 100;
        let mut rng = rand::rng();
        for _ in 0..MAX_ATTEMPTS {
            let port = rng.random_range(self.config.port_range.0..=self.config.port_range.1);

            if std::net::TcpListener::bind(("127.0.0.1", port)).is_ok() {
                return Ok(port);
            }
        }
        Err(AppError::ComputePortAllocationFailed)
    }

    fn setup_pg_conf(&self) -> Result<PostgresConf> {
        let mut conf = PostgresConf::new();

        conf.append("max_wal_senders", "10");
        conf.append("wal_log_hints", "off");
        conf.append("max_replication_slots", "10");
        conf.append("hot_standby", "on");

        let settings = ComputeSettings::resolve(&self.branch);
        conf.append("shared_buffers", &format!("{}MB", settings.shared_buffers_mb));
        conf.append("effective_cache_size", &format!("{}MB", settings.effective_cache_size_mb));
        conf.append("work_mem", &format!("{}MB", settings.work_mem_mb));
        conf.append("maintenance_work_mem", &format!("{}MB", settings.maintenance_work_mem_mb));
        conf.append("max_connections", &settings.max_connections.to_string());

        conf.append("effective_io_concurrency", "100");
        conf.append("random_page_cost", "1.1");
        conf.append("fsync", "off");
        conf.append("synchronous_commit", "on");

        conf.append("wal_level", "logical");
        conf.append("wal_sender_timeout", "60s");
        conf.append("wal_keep_size", "0");
        conf.append("restart_after_crash", "off");

        conf.append("listen_addresses", "0.0.0.0");
        conf.append("unix_socket_directories", path_str(self.socket_directory.path())?);
        conf.append("port", &self.port.unwrap_or(0).to_string());
        conf.append("shared_preload_libraries", "neon");

        conf.append("jit", "off");

        conf.append("statement_timeout", "0");
        conf.append("idle_in_transaction_session_timeout", "600000");

        conf.append("autovacuum_max_workers", "4");
        conf.append("autovacuum_naptime", "10s");
        conf.append("autovacuum_vacuum_scale_factor", "0.05");
        conf.append("autovacuum_analyze_scale_factor", "0.02");
        conf.append("autovacuum_vacuum_cost_limit", "2000");

        conf.append("log_min_duration_statement", "1000");
        conf.append("log_connections", "on");
        conf.append("log_disconnections", "on");
        conf.append("log_checkpoints", "on");
        conf.append("log_lock_waits", "on");
        conf.append("log_temp_files", "0");
        conf.append("log_autovacuum_min_duration", "1000");
        conf.append("log_line_prefix", "'%m [%p] %q%u@%d '");

        conf.append_line("");
        conf.append("max_replication_write_lag", "500MB");
        conf.append("max_replication_flush_lag", "10GB");

        conf.append("synchronous_standby_names", "walproposer");
        conf.append("neon.safekeepers", "localhost:5454");

        conf.append("password_encryption", "scram-sha-256");

        conf.append_line("");
        self.write_pg_hba()?;
        let hba_path = self.compute_dir.path().join("pg_hba.conf");
        conf.append("hba_file", path_str(&hba_path)?);

        conf.append_line("");
        conf.append("ssl", "on");
        let server_pem_path = self.compute_dir.path().join("server.pem");
        conf.append("ssl_cert_file", path_str(&server_pem_path)?);
        let server_key_path = self.compute_dir.path().join("server.key");
        conf.append("ssl_key_file", path_str(&server_key_path)?);
        let root_ca_path = self.compute_dir.path().join("root_ca.pem");
        conf.append("ssl_ca_file", path_str(&root_ca_path)?);

        Ok(conf)
    }

    fn write_pg_hba(&self) -> Result<()> {
        let pg_hba = include_str!("pg_hba.conf");
        fs::write(self.compute_dir.path().join("pg_hba.conf"), pg_hba).map_err(|error| {
            AppError::ComputeProcessStartupFailed {
                reason: format!("failed to write pg_hba.conf: {}", error),
            }
        })
    }

    fn generate_config(&self) -> Result<ComputeConfig> {
        let postgresql_conf = self.setup_pg_conf()?.to_string();

        let tenant_id_value = self.branch.project_id.simple().to_string();
        let tenant_id = TenantId::from_str(&tenant_id_value).map_err(|_| {
            AppError::TenantIdInvalid {
                value: tenant_id_value,
            }
        })?;
        let timeline_id_value = self.branch.timeline_id.simple().to_string();
        let timeline_id = TimelineId::from_str(&timeline_id_value).map_err(|_| {
            AppError::TimelineIdInvalid {
                value: timeline_id_value,
            }
        })?;

        let mut shards = HashMap::new();
        shards.insert(
            ShardIndex::unsharded(),
            PageserverShardInfo {
                pageservers: vec![PageserverShardConnectionInfo {
                    id: Some(NodeId(1)),
                    libpq_url: Some("postgres://cloud_admin@127.0.0.1:64000".to_string()),
                    grpc_url: None,
                }],
            },
        );

        let password = self.scram_password();
        let spec = ComputeSpec {
            format_version: 1.0,
            operation_uuid: None,
            features: vec![],
            swap_size_bytes: None,
            disk_quota_bytes: None,
            disable_lfc_resizing: None,
            cluster: Cluster {
                cluster_id: None,
                name: None,
                state: None,
                roles: vec![Role {
                    name: PgIdent::from("postgres"),
                    encrypted_password: Some(password),
                    options: None,
                }],
                databases: vec![Database {
                    name: PgIdent::from("postgres"),
                    owner: PgIdent::from("postgres"),
                    options: None,
                    restrict_conn: false,
                    invalid: false,
                }],
                postgresql_conf: Some(postgresql_conf),
                settings: None,
            },
            delta_operations: None,
            skip_pg_catalog_updates: false,
            tenant_id: Some(tenant_id),
            timeline_id: Some(timeline_id),
            pageserver_connection_info: Some(PageserverConnectionInfo {
                shard_count: ShardCount::unsharded(),
                stripe_size: None,
                shards,
                prefer_protocol: Default::default(),
            }),
            pageserver_connstring: Some("postgres://cloud_admin@127.0.0.1:64000".to_string()),
            shard_stripe_size: None,
            project_id: None,
            branch_id: None,
            endpoint_id: Some(format!("compute-{}", self.branch.timeline_id)),
            safekeepers_generation: None,
            safekeeper_connstrings: vec!["127.0.0.1:5454".to_string()],
            mode: ComputeMode::Primary,
            storage_auth_token: Some(
                self.config
                    .component_auth
                    .generate_token(Scope::Tenant, Some(tenant_id))?,
            ),
            remote_extensions: None,
            pgbouncer_settings: None,
            local_proxy_config: None,
            reconfigure_concurrency: 1,
            drop_subscriptions_before_start: false,
            audit_log_level: ComputeAudit::Disabled,
            logs_export_host: None,
            endpoint_storage_addr: None,
            endpoint_storage_token: None,
            autoprewarm: false,
            offload_lfc_interval_seconds: None,
            suspend_timeout_seconds: -1,
            databricks_settings: None,
        };

        Ok(ComputeConfig {
            spec: Some(spec),
            compute_ctl_config: ComputeCtlConfig::default(),
        })
    }
}

impl Drop for ComputeEndpoint {
    fn drop(&mut self) {
        if self.status == ComputeEndpointStatus::Running
            || self.status == ComputeEndpointStatus::Starting
        {
            if let Some(mut child) = self.child.take() {
                #[cfg(unix)]
                unsafe {
                    libc::killpg(child.id() as i32, libc::SIGKILL);
                }
                child.kill().ok();
                child.wait().ok();
            }
            if let Some(mut pgbouncer_child) = self.pgbouncer_child.take() {
                pgbouncer_child.kill().ok();
                pgbouncer_child.wait().ok();
            }
            self.status = ComputeEndpointStatus::Stopped;
        }
    }
}
