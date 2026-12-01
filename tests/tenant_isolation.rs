mod common;
use common::TestDirectory;
use modorch::ShutdownReceipt;
use modorch_fedengine::{FedEngineConfig, FedEngineDatabaseDefinition};
use modorch_fedengine_test_host::FedEngine;
use serde_json::{Value, json};
use std::{net::SocketAddr, time::Duration};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpStream,
};
use tokio_postgres::NoTls;

fn tenant_config(dir: &TestDirectory) -> FedEngineConfig {
    let mut c = FedEngineConfig::load("config/application.toml").unwrap();
    c.management.enabled = true;
    c.management.tenant_isolation = true;
    c.management.listen = "127.0.0.1:0".into();
    c.management.credentials_directory = dir.path().join("secrets").to_string_lossy().into();
    c.pgwire.listen = "127.0.0.1:0".into();
    c.pgwire.allow_cross_database = false;
    c.duckdb.database_path = dir.path().join("state.duckdb").to_string_lossy().into();
    c.duckdb.temp_directory = dir.path().join("tmp").to_string_lossy().into();
    c.duckdb.threads = 1;
    c.duckdb.max_workers = 2;
    c.shutdown.grace_period_secs = 1;
    c.users.clear();
    c.datasources.clear();
    c.grants.clear();
    c.capabilities.clear();
    c.virtual_databases.clear();
    c
}

async fn http(
    address: SocketAddr,
    method: &str,
    path: &str,
    key: Option<&str>,
    body: Option<Value>,
) -> (u16, Value) {
    let mut socket = TcpStream::connect(address).await.unwrap();
    let payload = body.map(|v| v.to_string()).unwrap_or_default();
    let key_header = key
        .map(|k| format!("Idempotency-Key: {k}\r\n"))
        .unwrap_or_default();
    let content_headers = if !payload.is_empty() || matches!(method, "POST" | "PUT" | "DELETE") {
        format!(
            "Content-Type: application/json\r\nContent-Length: {}\r\n",
            payload.len()
        )
    } else {
        String::new()
    };
    let request = format!(
        "{method} /api/v1/{path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n{key_header}{content_headers}\r\n{payload}"
    );
    socket.write_all(request.as_bytes()).await.unwrap();
    let mut response = Vec::new();
    tokio::time::timeout(Duration::from_secs(15), socket.read_to_end(&mut response))
        .await
        .unwrap()
        .unwrap();
    let response = String::from_utf8(response).unwrap();
    let (head, body) = response.split_once("\r\n\r\n").expect("HTTP response");
    let status = head.split_whitespace().nth(1).unwrap().parse().unwrap();
    let body = serde_json::from_str(body).unwrap_or_else(|_| json!({ "raw": body }));
    (status, body)
}

async fn http_settled(
    address: SocketAddr,
    method: &str,
    path: &str,
    key: Option<&str>,
    body: Option<Value>,
) -> (u16, Value) {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let (status, value) = http(address, method, path, key, body.clone()).await;
            if status == 409 && value["code"] == "55P03" {
                tokio::time::sleep(Duration::from_millis(10)).await;
                continue;
            }
            return (status, value);
        }
    })
    .await
    .expect("transient 55P03 drain")
}

async fn pg_connect(
    address: SocketAddr,
    user: &str,
    password: &str,
    database: &str,
) -> Result<(tokio_postgres::Client, tokio::task::JoinHandle<()>), tokio_postgres::Error> {
    let (client, connection) = tokio_postgres::Config::new()
        .host("127.0.0.1")
        .port(address.port())
        .user(user)
        .password(password)
        .dbname(database)
        .connect(NoTls)
        .await?;
    let task = tokio::spawn(async move {
        let _ = connection.await;
    });
    Ok((client, task))
}

#[tokio::test]
async fn tenant_isolation_enforces_http_and_pgwire_scoping_and_dynamic_credentials() {
    let dir = TestDirectory::new();
    let secrets = dir.path().join("secrets");
    std::fs::create_dir_all(secrets.join("t001")).unwrap();
    std::fs::create_dir_all(secrets.join("t002")).unwrap();
    std::fs::write(secrets.join("t001/pg.password"), "pw-t001-v1\n").unwrap();
    std::fs::write(secrets.join("t001/crm.dsn"), "host=127.0.0.1\n").unwrap();
    std::fs::write(secrets.join("t002/pg.password"), "pw-t002-v1\n").unwrap();
    std::fs::write(secrets.join("t002/erp.dsn"), "host=127.0.0.1\n").unwrap();

    let engine = FedEngine::start(tenant_config(&dir)).await.unwrap();
    let http_addr = engine.management_address().unwrap();
    let pg_addr = engine.address().unwrap();

    // 1. Cross-namespace secret ref on principal upsert is rejected.
    let (status, _) = http(
        http_addr,
        "PUT",
        "namespaces/t001/principals/t001_user",
        None,
        Some(json!({
            "password_secret_ref": "file:t002/pg.password",
            "actions": ["SELECT"],
            "enabled": true
        })),
    )
    .await;
    assert_eq!(status, 400);

    // 2. Register t001 and t002 principals cleanly.
    let (status, r1) = http(
        http_addr,
        "PUT",
        "namespaces/t001/principals/t001_user",
        None,
        Some(json!({
            "password_secret_ref": "file:t001/pg.password",
            "actions": ["SELECT"],
            "enabled": true
        })),
    )
    .await;
    assert_eq!(status, 200, "{r1}");
    assert_eq!(r1["name"], "t001_user");
    assert_eq!(r1["namespace"], "t001");

    let (status, r2) = http(
        http_addr,
        "PUT",
        "namespaces/t002/principals/t002_user",
        None,
        Some(json!({
            "password_secret_ref": "file:t002/pg.password",
            "actions": ["SELECT"],
            "enabled": true
        })),
    )
    .await;
    assert_eq!(status, 200, "{r2}");

    let (status, t1_principals) =
        http(http_addr, "GET", "namespaces/t001/principals", None, None).await;
    assert_eq!(status, 200);
    assert_eq!(t1_principals.as_array().unwrap().len(), 1);
    assert_eq!(t1_principals[0]["name"], "t001_user");

    // 3. Register tenant sources and verify HTTP namespace fencing.
    let (status, op1) = http(
        http_addr,
        "POST",
        "namespaces/t001/sources",
        Some("reg-t001-crm"),
        Some(json!({
            "id": "t001_crm",
            "kind": "postgres",
            "catalog_alias": "t001_crm",
            "secret_ref": "file:t001/crm.dsn",
            "default_schema": "public",
            "allowed_schemas": ["public"]
        })),
    )
    .await;
    assert_eq!(status, 202, "{op1}");
    let op1_id = op1["id"].as_str().unwrap().to_owned();

    let (status, op2) = http(
        http_addr,
        "POST",
        "namespaces/t002/sources",
        Some("reg-t002-erp"),
        Some(json!({
            "id": "t002_erp",
            "kind": "postgres",
            "catalog_alias": "t002_erp",
            "secret_ref": "file:t002/erp.dsn",
            "default_schema": "public",
            "allowed_schemas": ["public"]
        })),
    )
    .await;
    assert_eq!(status, 202, "{op2}");

    // Mismatched body namespace is rejected.
    let (status, _) = http(
        http_addr,
        "POST",
        "namespaces/t001/sources",
        Some("reg-mismatch"),
        Some(json!({
            "id": "t001_bad",
            "kind": "postgres",
            "catalog_alias": "t001_bad",
            "namespace": "t002",
            "secret_ref": "file:t001/crm.dsn",
            "default_schema": "public",
            "allowed_schemas": ["public"]
        })),
    )
    .await;
    assert_eq!(status, 400);

    let (status, t1_sources) = http(http_addr, "GET", "namespaces/t001/sources", None, None).await;
    assert_eq!(status, 200);
    assert_eq!(t1_sources.as_array().unwrap().len(), 1);
    assert_eq!(t1_sources[0]["id"], "t001_crm");

    // Cross-tenant source and operation reads return 404.
    assert_eq!(
        http(
            http_addr,
            "GET",
            "namespaces/t001/sources/t002_erp",
            None,
            None
        )
        .await
        .0,
        404
    );
    assert_eq!(
        http(
            http_addr,
            "GET",
            &format!("namespaces/t002/operations/{op1_id}"),
            None,
            None
        )
        .await
        .0,
        404
    );
    assert_eq!(
        http(
            http_addr,
            "GET",
            &format!("namespaces/t001/operations/{op1_id}"),
            None,
            None
        )
        .await
        .0,
        200
    );

    // 4. Tenant virtual database constraints:
    // Wrong DB name, cross-tenant owner, cross-tenant source binding, duplicate schema (case-insensitive), system schema.
    assert_eq!(
        http_settled(
            http_addr,
            "POST",
            "namespaces/t001/virtual-databases",
            Some("bad-name"),
            Some(json!({
                "name": "other_name",
                "owner": "t001_user",
                "schemas": []
            }))
        )
        .await
        .0,
        400
    );
    assert_eq!(
        http_settled(
            http_addr,
            "POST",
            "namespaces/t001/virtual-databases",
            Some("bad-owner"),
            Some(json!({
                "name": "t001",
                "owner": "t002_user",
                "schemas": []
            }))
        )
        .await
        .0,
        403
    );
    assert_eq!(
        http_settled(
            http_addr,
            "POST",
            "namespaces/t001/virtual-databases",
            Some("bad-source"),
            Some(json!({
                "name": "t001",
                "owner": "t001_user",
                "schemas": [{ "name": "erp", "source": "t002_erp", "remote_schema": "public" }]
            }))
        )
        .await
        .0,
        403
    );
    assert_eq!(
        http_settled(
            http_addr,
            "POST",
            "namespaces/t001/virtual-databases",
            Some("dup-schema"),
            Some(json!({
                "name": "t001",
                "owner": "t001_user",
                "schemas": [
                    { "name": "sales", "source": "t001_crm", "remote_schema": "public" },
                    { "name": "SALES", "source": "t001_crm", "remote_schema": "public" }
                ]
            }))
        )
        .await
        .0,
        400
    );
    assert_eq!(
        http_settled(
            http_addr,
            "POST",
            "namespaces/t001/virtual-databases",
            Some("sys-schema"),
            Some(json!({
                "name": "t001",
                "owner": "t001_user",
                "schemas": [
                    { "name": "system", "source": "t001_crm", "remote_schema": "public" }
                ]
            }))
        )
        .await
        .0,
        400
    );

    let (status, vdb1) = http_settled(
        http_addr,
        "POST",
        "namespaces/t001/virtual-databases",
        Some("create-t001"),
        Some(json!({
            "name": "t001",
            "owner": "t001_user",
            "schemas": []
        })),
    )
    .await;
    assert_eq!(status, 200, "{vdb1}");
    let (status, vdb2) = http_settled(
        http_addr,
        "POST",
        "namespaces/t002/virtual-databases",
        Some("create-t002"),
        Some(json!({
            "name": "t002",
            "owner": "t002_user",
            "schemas": []
        })),
    )
    .await;
    assert_eq!(status, 200, "{vdb2}");

    assert_eq!(
        http(
            http_addr,
            "GET",
            "namespaces/t001/virtual-databases/t002",
            None,
            None
        )
        .await
        .0,
        404
    );

    // 5. Real PGWire SCRAM-SHA-256 auth + tenant-scoped catalogs and cross-DB rejection.
    let (client, conn_task) = pg_connect(pg_addr, "t001_user", "pw-t001-v1", "t001")
        .await
        .unwrap();

    let dbs: Vec<String> = client
        .query("SELECT datname FROM pg_database ORDER BY datname", &[])
        .await
        .unwrap()
        .into_iter()
        .map(|row| row.get(0))
        .collect();
    assert_eq!(dbs, vec!["t001"]);

    let roles: Vec<String> = client
        .query("SELECT rolname FROM pg_roles ORDER BY rolname", &[])
        .await
        .unwrap()
        .into_iter()
        .map(|row| row.get(0))
        .collect();
    assert_eq!(roles, vec!["fedengine_system", "t001_user"]);

    let cross_err = client
        .query("SELECT * FROM t002.public.orders", &[])
        .await
        .unwrap_err();
    assert_eq!(
        cross_err.code().map(|c| c.code()),
        Some("0A000"),
        "{cross_err:?}"
    );
    drop(client);
    let _ = conn_task.await;

    // Cross-tenant DB connect and direct source alias connect are denied.
    assert!(
        pg_connect(pg_addr, "t001_user", "pw-t001-v1", "t002")
            .await
            .is_err()
    );
    assert!(
        pg_connect(pg_addr, "t002_user", "pw-t002-v1", "t001")
            .await
            .is_err()
    );
    assert!(
        pg_connect(pg_addr, "t001_user", "pw-t001-v1", "t001_crm")
            .await
            .is_err()
    );

    // 6. Password rotation takes effect immediately; disabling principal revokes login.
    std::fs::write(secrets.join("t001/pg.password"), "pw-t001-v2\n").unwrap();
    assert!(
        pg_connect(pg_addr, "t001_user", "pw-t001-v1", "t001")
            .await
            .is_err()
    );
    let (client2, task2) = pg_connect(pg_addr, "t001_user", "pw-t001-v2", "t001")
        .await
        .unwrap();
    assert_eq!(
        client2
            .query_one("SELECT current_database()", &[])
            .await
            .unwrap()
            .get::<_, String>(0),
        "t001"
    );
    drop(client2);
    let _ = task2.await;

    let (status, disabled) = http_settled(
        http_addr,
        "PUT",
        "namespaces/t001/principals/t001_user",
        None,
        Some(json!({
            "password_secret_ref": "file:t001/pg.password",
            "actions": ["SELECT"],
            "enabled": false
        })),
    )
    .await;
    assert_eq!(status, 200, "{disabled}");
    assert!(
        pg_connect(pg_addr, "t001_user", "pw-t001-v2", "t001")
            .await
            .is_err()
    );

    // 7. Principal deletion is blocked while referenced by t001 virtual DB, then succeeds once DB is deleted.
    let (del_status, del_err) = http_settled(
        http_addr,
        "DELETE",
        "namespaces/t001/principals/t001_user",
        None,
        None,
    )
    .await;
    assert_eq!(del_status, 409, "{del_err}");
    assert_eq!(del_err["code"], "40001", "{del_err}");

    let (status, _) = http_settled(
        http_addr,
        "DELETE",
        "namespaces/t001/virtual-databases/t001",
        Some("del-t001"),
        Some(json!({
            "target": {
                "oid": vdb1["oid"],
                "expected_revision": vdb1["revision"]
            }
        })),
    )
    .await;
    assert_eq!(status, 200);

    assert_eq!(
        http_settled(
            http_addr,
            "DELETE",
            "namespaces/t001/principals/t001_user",
            None,
            None
        )
        .await
        .0,
        200
    );

    assert!(matches!(
        engine.shutdown_until_drained().await.unwrap(),
        ShutdownReceipt::GracefullyStopped
    ));
}

#[tokio::test]
async fn static_user_supports_file_password_secret_ref_over_pgwire() {
    let dir = TestDirectory::new();
    let secrets = dir.path().join("secrets");
    std::fs::create_dir_all(&secrets).unwrap();
    std::fs::write(secrets.join("admin.password"), "static-file-secret\n").unwrap();

    let mut config = FedEngineConfig::load("config/application.toml").unwrap();
    config.management.enabled = true;
    config.management.listen = "127.0.0.1:0".into();
    config.management.credentials_directory = secrets.to_string_lossy().into();
    config.pgwire.listen = "127.0.0.1:0".into();
    config.users[0].password_secret_ref = "file:admin.password".into();
    config.virtual_databases = vec![FedEngineDatabaseDefinition {
        name: "fedengine".into(),
        namespace: None,
        owner: "fedengine".into(),
        connect: vec![],
        allow_connections: true,
        schemas: vec![],
    }];
    config.duckdb.database_path = dir.path().join("state.duckdb").to_string_lossy().into();
    config.duckdb.temp_directory = dir.path().join("tmp").to_string_lossy().into();
    config.duckdb.max_workers = 1;
    config.duckdb.threads = 1;
    config.shutdown.grace_period_secs = 1;

    let engine = FedEngine::start(config).await.unwrap();
    let pg_addr = engine.address().unwrap();
    let (client, task) = pg_connect(pg_addr, "fedengine", "static-file-secret", "fedengine")
        .await
        .unwrap();
    assert_eq!(
        client
            .query_one("SELECT current_user", &[])
            .await
            .unwrap()
            .get::<_, String>(0),
        "fedengine"
    );
    drop(client);
    let _ = task.await;
    assert!(matches!(
        engine.shutdown_until_drained().await.unwrap(),
        ShutdownReceipt::GracefullyStopped
    ));
}
