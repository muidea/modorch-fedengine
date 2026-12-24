use modorch_fedengine_core::*;
fn configuration() -> Config {
    let config: Config =
        toml::from_str(include_str!("../../../examples/config/federation.toml")).unwrap();
    config.validate().unwrap();
    config
}
#[test]
fn configuration_rejects_zero_bounds_and_duplicate_aliases() {
    let mut c = configuration();
    c.duckdb.max_workers = 0;
    assert!(c.validate().is_err());
    c.duckdb.max_workers = 2;
    c.datasources[1].catalog_alias = c.datasources[0].catalog_alias.clone();
    assert!(c.validate().is_err());
    c.datasources[1].catalog_alias = "mysql_erp".into();
    c.datasources[0].catalog_alias = "MEMORY".into();
    assert!(c.validate().is_err());
    c.datasources[0].catalog_alias = "pg_crm".into();
    c.datasources[0].allowed_schemas.push("PG_CATALOG".into());
    assert!(c.validate().is_err());
}

#[test]
fn management_requires_persistence_and_limits_credential_references() {
    let mut c = configuration();
    c.management.enabled = true;
    c.duckdb.database_path = ":memory:".into();
    assert!(c.validate().is_err());
    c.duckdb.database_path = "./data/test.duckdb".into();
    c.datasources[0].secret_ref = "file:postgres/connection.dsn".into();
    assert!(c.validate().is_ok());
    for reference in [
        "file:../outside",
        "file:/etc/passwd",
        "file:",
        "password=plaintext",
    ] {
        c.datasources[0].secret_ref = reference.into();
        assert!(c.validate().is_err());
    }
    c.datasources[0].secret_ref = "FEDENGINE_POSTGRES_DSN".into();
    c.management.enabled = false;
    c.duckdb.database_path = ":memory:".into();
    assert!(c.validate().is_ok());
}

#[test]
fn virtual_databases_share_strict_names_principals_and_binding_limits() {
    let mut c = configuration();
    c.management.enabled = true;
    c.duckdb.database_path = "./data/config-test.duckdb".into();
    let definition = VirtualDatabaseConfig {
        name: "account".into(),
        namespace: None,
        owner: c.users[0].name.clone(),
        connect: vec![],
        allow_connections: true,
        schemas: vec![],
    };
    for name in [
        "pg_catalog",
        "information_schema",
        "_fedengine",
        "PG_TEMP_1",
        "memory",
        "main",
        "system",
    ] {
        c.virtual_databases = vec![VirtualDatabaseConfig {
            name: name.into(),
            ..definition.clone()
        }];
        assert!(c.validate().is_err(), "{name}");
    }
    c.virtual_databases = vec![definition.clone()];
    assert!(c.validate().is_ok());
    c.virtual_databases[0].schemas = vec![VirtualSchemaConfig {
        name: "business".into(),
        source: c.datasources[0].id.clone(),
        remote_schema: "public".into(),
    }];
    assert!(c.validate().is_ok());
    let binding = c.virtual_databases[0].schemas[0].clone();
    c.virtual_databases[0].schemas.push(binding);
    assert!(c.validate().is_err());
    c.virtual_databases = vec![VirtualDatabaseConfig {
        connect: vec!["unknown".into()],
        ..definition
    }];
    assert!(c.validate().is_err());
}

#[test]
fn metadata_memory_limits_are_bounded_and_fit_the_shared_budget() {
    let mut c = configuration();
    c.management.enabled = true;
    c.duckdb.database_path = "./data/config-test.duckdb".into();
    for (global, operation, valid) in [
        (32, 32, true),
        (16384, 4096, true),
        (31, 32, false),
        (16385, 256, false),
        (512, 31, false),
        (8192, 4097, false),
        (256, 512, false),
    ] {
        c.management.metadata_memory_budget_mb = global;
        c.management.metadata_operation_memory_mb = operation;
        for enabled in [true, false] {
            c.management.enabled = enabled;
            assert_eq!(
                c.validate().is_ok(),
                valid,
                "enabled={enabled}, global={global}, operation={operation}"
            );
        }
    }
}

#[test]
fn disabled_ingress_skips_only_transport_authentication_and_address_validation() {
    let mut c = configuration();
    c.management.enabled = true;
    c.pgwire.listen = "disabled".into();
    c.pgwire.max_connections = 0;
    c.pgwire.tls_required = true;
    c.pgwire.tls_cert = None;
    c.pgwire.tls_key = None;
    c.users[0].password_secret_ref.clear();
    assert!(c.validate_for_ingress(false, true).is_ok());
    assert!(c.validate().is_err());
    c.management.listen = "disabled".into();
    assert!(c.validate_for_ingress(false, false).is_ok());
    c.duckdb.database_path = ":memory:".into();
    assert!(c.validate_for_ingress(false, false).is_err());
    c.duckdb.database_path = "managed.duckdb".into();
    c.pgwire.query_timeout_ms = 0;
    assert!(c.validate_for_ingress(false, false).is_err());
    c.pgwire.query_timeout_ms = 1000;
    c.users.clear();
    assert!(c.validate_for_ingress(false, false).is_err());
}

#[test]
fn tenant_isolation_and_namespace_secret_validation() {
    let mut c = configuration();
    c.management.enabled = false;
    c.management.tenant_isolation = true;
    c.duckdb.database_path = "./data/tenant-test.duckdb".into();
    assert!(c.validate().is_err());

    c.management.enabled = true;
    c.pgwire.allow_cross_database = true;
    assert!(c.validate().is_err());

    c.pgwire.allow_cross_database = false;
    c.users.clear();
    // Existing standalone sources without namespace must be rejected under tenant_isolation.
    assert!(c.validate().is_err());

    c.datasources.clear();
    c.grants.clear();
    c.capabilities.clear();
    assert!(c.validate().is_ok());

    assert!(valid_tenant_namespace("t001"));
    assert!(valid_tenant_namespace("tenant-01_a"));
    for bad in [
        "",
        "-t001",
        "pg_catalog",
        "PG_TEMP_1",
        "information_schema",
        "_fedengine",
        "public",
        "system",
        "t001/sub",
    ] {
        assert!(!valid_tenant_namespace(bad), "namespace {bad} should fail");
    }

    assert!(valid_namespace_secret_ref("t001", "file:t001/pg.dsn"));
    assert!(valid_namespace_secret_ref(
        "t001",
        "file:t001/nested/cred.json"
    ));
    for bad in [
        "ENV_VAR_NAME",
        "file:pg.dsn",
        "file:t002/pg.dsn",
        "file:t001/",
        "file:t001/../t002/pg.dsn",
        "file:/t001/pg.dsn",
    ] {
        assert!(
            !valid_namespace_secret_ref("t001", bad),
            "secret ref {bad} should fail"
        );
    }

    let db = VirtualDatabaseConfig {
        name: "t001".into(),
        namespace: Some("t001".into()),
        owner: "tenant_user".into(),
        connect: vec![],
        allow_connections: true,
        schemas: vec![
            VirtualSchemaConfig {
                name: "crm".into(),
                source: DataSourceId("src_crm".into()),
                remote_schema: "public".into(),
            },
            VirtualSchemaConfig {
                name: "CRM".into(),
                source: DataSourceId("src_erp".into()),
                remote_schema: "public".into(),
            },
        ],
    };
    let users = ["tenant_user".to_string()].into_iter().collect();
    assert!(db.validate(&users).is_err());

    let system_schema_db = VirtualDatabaseConfig {
        schemas: vec![VirtualSchemaConfig {
            name: "SYSTEM".into(),
            source: DataSourceId("src_crm".into()),
            remote_schema: "public".into(),
        }],
        ..db
    };
    assert!(system_schema_db.validate(&users).is_err());

    let p = TenantPrincipal {
        name: "t001_admin".into(),
        namespace: "t001".into(),
        password_secret_ref: "file:t001/pgwire.password".into(),
        actions: ["SELECT".into(), "INSERT".into()].into_iter().collect(),
        enabled: true,
    };
    assert!(p.validate().is_ok());

    let bad_p = TenantPrincipal {
        actions: ["DROP".into()].into_iter().collect(),
        ..p
    };
    assert!(bad_p.validate().is_err());

    // Static user password_secret_ref accepts file: references.
    let mut static_file = configuration();
    static_file.users[0].password_secret_ref = "file:admin.password".into();
    assert!(static_file.validate().is_ok());
}

#[cfg(unix)]
#[test]
fn resolve_secret_enforces_namespace_directory_and_rejects_symlink_escape() {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let root = std::env::temp_dir().join(format!(
        "fedengine-ns-secret-{}-{}",
        std::process::id(),
        nanos
    ));
    let _ = std::fs::create_dir_all(root.join("secrets/t001"));
    let _ = std::fs::create_dir_all(root.join("secrets/t002"));
    struct Cleanup(std::path::PathBuf);
    impl Drop for Cleanup {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    let _cleanup = Cleanup(root.clone());

    let secrets_dir = root.join("secrets");
    std::fs::write(secrets_dir.join("t001/pw"), "secret-one\n").unwrap();
    std::fs::write(secrets_dir.join("t002/pw"), "secret-two\n").unwrap();
    std::os::unix::fs::symlink(secrets_dir.join("t002/pw"), secrets_dir.join("t001/escape"))
        .unwrap();

    let dir = secrets_dir.to_str().unwrap();
    assert_eq!(
        resolve_secret("file:t001/pw", dir, Some("t001")).unwrap(),
        "secret-one"
    );
    assert!(resolve_secret("file:t002/pw", dir, Some("t001")).is_err());
    assert!(resolve_secret("file:t001/escape", dir, Some("t001")).is_err());
    assert!(resolve_secret("ENV_VAR", dir, Some("t001")).is_err());
}

#[test]
fn write_enabled_defaults_off_and_validates_env_overrides() {
    let default_cfg = Config::load("../../config/application.toml").unwrap();
    assert!(!default_cfg.write_enabled);

    let mut cfg = configuration();
    assert!(cfg.write_enabled);
    cfg.apply_write_enabled_value(Some("false")).unwrap();
    assert!(!cfg.write_enabled);
    cfg.apply_write_enabled_value(Some("ON")).unwrap();
    assert!(cfg.write_enabled);
    cfg.apply_write_enabled_value(None).unwrap();
    assert!(cfg.write_enabled);
    assert!(cfg.apply_write_enabled_value(Some("invalid_bool")).is_err());
}
