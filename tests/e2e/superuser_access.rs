use std::time::Duration;

use serde_json::Value;

use crate::common::{api, connect, endpoint_port, exclusive, permissions_in_container, psql};

const PROXY_PORT: u16 = 5443;

fn pooler_target(endpoint: &Value) -> String {
    let port = endpoint["pooler_port"].as_u64().expect("pooler port missing");
    format!("host=127.0.0.1 port={port} sslmode=require")
}

fn targets(endpoint: &Value) -> Vec<(&'static str, String)> {
    let port = endpoint_port(endpoint);
    let hostname = endpoint["sni_hostname"].as_str().expect("sni hostname missing");
    let pooler_hostname = endpoint["pooler_sni_hostname"]
        .as_str()
        .expect("pooler sni hostname missing");
    vec![
        ("postgres port without tls", format!("host=127.0.0.1 port={port} sslmode=disable")),
        ("postgres port with tls", format!("host=127.0.0.1 port={port} sslmode=require")),
        ("pooler port", pooler_target(endpoint)),
        (
            "sni proxy",
            format!("host={hostname} hostaddr=127.0.0.1 port={PROXY_PORT} sslmode=require"),
        ),
        (
            "sni proxy to pooler",
            format!("host={pooler_hostname} hostaddr=127.0.0.1 port={PROXY_PORT} sslmode=require"),
        ),
    ]
}

fn login(target: &str, user: &str, password: &str) -> Result<String, String> {
    let output = psql(
        &format!("{target} user={user} password='{password}' dbname=postgres"),
        "SELECT current_user",
    );
    if output.status.success() {
        Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
    } else {
        Err(String::from_utf8_lossy(&output.stderr).trim().to_string())
    }
}

async fn assert_superuser_is_rejected(pg_version: &str) {
    let api = api().await;
    let organization_id = api.create_organization("Superuser Access Org").await;
    let project_id = api
        .create_project_with_version(&organization_id, "Superuser Access Project", pg_version)
        .await;
    let branch = api
        .create_branch(&organization_id, &project_id, "main", None)
        .await;
    let branch_id = branch["id"].as_str().expect("branch id missing");
    let endpoint = api.start_endpoint(&organization_id, &project_id, branch_id).await;
    let password = endpoint["password"].as_str().expect("password missing");
    drop(connect(&endpoint).await);

    for (name, target) in targets(&endpoint) {
        assert_eq!(
            login(&target, "postgres", password).as_deref(),
            Ok("postgres"),
            "postgres should log in through the {name} on {pg_version}"
        );
        for attempt in ["", "md5", password] {
            let result = login(&target, "cloud_admin", attempt);
            assert!(
                result.is_err(),
                "cloud_admin logged in through the {name} on {pg_version} with password {attempt:?}: {result:?}"
            );
        }
    }

    api.stop_endpoint(&organization_id, &project_id, branch_id).await;
}

#[tokio::test]
async fn superuser_cannot_log_in_over_network_on_v14() {
    let _guard = exclusive().await;
    assert_superuser_is_rejected("V14").await;
}

#[tokio::test]
async fn superuser_cannot_log_in_over_network_on_v17() {
    let _guard = exclusive().await;
    assert_superuser_is_rejected("V17").await;
}

#[tokio::test]
async fn pooler_rejects_roles_without_valid_password() {
    let _guard = exclusive().await;
    let api = api().await;

    let organization_id = api.create_organization("Pooler Roles Org").await;
    let project_id = api.create_project(&organization_id, "Pooler Roles Project").await;
    let branch = api
        .create_branch(&organization_id, &project_id, "main", None)
        .await;
    let branch_id = branch["id"].as_str().expect("branch id missing");
    let endpoint = api.start_endpoint(&organization_id, &project_id, branch_id).await;
    let client = connect(&endpoint).await;

    for statement in [
        "CREATE ROLE pooled LOGIN PASSWORD 'pooled_password'",
        "CREATE ROLE passwordless LOGIN",
        "CREATE ROLE expired LOGIN PASSWORD 'expired_password' VALID UNTIL '2020-01-01'",
    ] {
        client.batch_execute(statement).await.expect("failed to create role");
    }

    let target = pooler_target(&endpoint);
    assert_eq!(login(&target, "pooled", "pooled_password").as_deref(), Ok("pooled"));
    for (user, password) in [
        ("passwordless", ""),
        ("passwordless", "md5"),
        ("expired", "expired_password"),
        ("expired", "md5"),
    ] {
        let result = login(&target, user, password);
        assert!(
            result.is_err(),
            "{user} logged in through the pooler with password {password:?}: {result:?}"
        );
    }

    drop(client);
    api.stop_endpoint(&organization_id, &project_id, branch_id).await;
}

#[tokio::test]
async fn subscription_cannot_reach_another_branch_as_superuser() {
    let _guard = exclusive().await;
    let api = api().await;

    let organization_id = api.create_organization("Subscription Org").await;
    let project_id = api
        .create_project_with_version(&organization_id, "Subscription Project", "V14")
        .await;
    let source = api
        .create_branch(&organization_id, &project_id, "source", None)
        .await;
    let source_id = source["id"].as_str().expect("branch id missing");
    let target = api
        .create_branch(&organization_id, &project_id, "target", None)
        .await;
    let target_id = target["id"].as_str().expect("branch id missing");

    let source_endpoint = api.start_endpoint(&organization_id, &project_id, source_id).await;
    let target_endpoint = api.start_endpoint(&organization_id, &project_id, target_id).await;
    let client = connect(&source_endpoint).await;
    drop(connect(&target_endpoint).await);

    let error = client
        .batch_execute(&format!(
            "CREATE SUBSCRIPTION takeover CONNECTION 'host=127.0.0.1 port={} user=cloud_admin dbname=postgres' PUBLICATION anything",
            endpoint_port(&target_endpoint)
        ))
        .await
        .expect_err("subscription connected to another branch as cloud_admin");
    let message = error
        .as_db_error()
        .expect("subscription failed without a database error")
        .message();
    assert!(
        message.contains("pg_hba.conf rejects"),
        "subscription failed for another reason: {message}"
    );

    drop(client);
    api.stop_endpoint(&organization_id, &project_id, source_id).await;
    api.stop_endpoint(&organization_id, &project_id, target_id).await;
}

#[tokio::test]
async fn neond_reaches_postgres_through_private_socket() {
    let _guard = exclusive().await;
    let api = api().await;

    let organization_id = api.create_organization("Admin Socket Org").await;
    let project_id = api.create_project(&organization_id, "Admin Socket Project").await;
    let branch = api
        .create_branch(&organization_id, &project_id, "main", None)
        .await;
    let branch_id = branch["id"].as_str().expect("branch id missing");
    let endpoint = api.start_endpoint(&organization_id, &project_id, branch_id).await;
    drop(connect(&endpoint).await);

    let response = api
        .execute_sql(
            &organization_id,
            &project_id,
            branch_id,
            "SELECT current_user, inet_client_addr(), current_setting('unix_socket_directories')",
        )
        .await;
    assert!(response["error"].is_null(), "sql editor failed: {response}");
    let row = &response["rows"][0];
    assert_eq!(row[0], "cloud_admin");
    assert!(row[1].is_null(), "sql editor connected over tcp: {response}");
    let socket_directory = row[2].as_str().expect("socket directory missing");
    assert_eq!(permissions_in_container(socket_directory), "700");

    let deadline = std::time::Instant::now() + Duration::from_secs(90);
    loop {
        let metrics = api.endpoint_metrics(&organization_id, &project_id, branch_id).await;
        if metrics
            .as_array()
            .expect("metrics are not an array")
            .iter()
            .any(|sample| sample["slug"] == "pg.connections.total")
        {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "connection metrics were not collected"
        );
        tokio::time::sleep(Duration::from_secs(5)).await;
    }

    api.stop_endpoint(&organization_id, &project_id, branch_id).await;
}
