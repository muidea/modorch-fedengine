use modorch_fedengine_core::*;
use modorch_fedengine_ddl::*;
fn configuration() -> Config {
    let config: Config =
        toml::from_str(include_str!("../../../examples/config/federation.toml")).unwrap();
    config.validate().unwrap();
    config
}
fn analyzer() -> Analyzer {
    Analyzer {
        namespace: None,
        sources: configuration().datasources,
        indexes: vec![],
    }
}
#[test]
fn default_deny_readonly_and_granular_ddl_capabilities() {
    use modorch_fedengine_policy::{Authorize, authorize};
    let mut c = configuration();
    let request = Authorize {
        principal: "fedengine".into(),
        analysis: analyzer().analyze("SELECT * FROM pg_crm.public.t").unwrap(),
    };
    assert!(authorize(&c, &request).is_ok());
    c.grants.clear();
    assert!(authorize(&c, &request).is_err());
    let mut c = configuration();
    c.datasources[0].read_only = true;
    let request = Authorize {
        principal: "fedengine".into(),
        analysis: analyzer()
            .analyze("INSERT INTO pg_crm.public.t VALUES(1)")
            .unwrap(),
    };
    assert_eq!(authorize(&c, &request).unwrap_err().sqlstate, "25006");
    c.write_enabled = false;
    assert_eq!(authorize(&c, &request).unwrap_err().sqlstate, "25006");
    c.write_enabled = true;
    c.datasources[0].read_only = false;
    let request = Authorize {
        principal: "fedengine".into(),
        analysis: analyzer()
            .analyze("ALTER TABLE pg_crm.public.t ADD COLUMN i INTEGER")
            .unwrap(),
    };
    assert!(authorize(&c, &request).is_err());
    c.capabilities.push(CapabilityRecord {
        source: DataSourceId("crm".into()),
        duckdb_version: "v2.0.0".into(),
        extension_version: "tested".into(),
        remote_version: "tested".into(),
        evidence: "unit policy decision only".into(),
        operations: ["ALTER_TABLE".into()].into(),
        index_adapter: false,
    });
    assert!(authorize(&c, &request).is_err());
    c.capabilities[0]
        .operations
        .insert("ALTER_TABLE_ADD_COLUMN".into());
    assert!(authorize(&c, &request).is_ok());
}

#[test]
fn starrocks_blocks_insert_and_ddl_with_0a000_even_when_writable() {
    use modorch_fedengine_policy::{Authorize, authorize};

    let mut c = configuration();
    c.datasources[0].kind = DataSourceKind::Starrocks;
    c.datasources[0].read_only = false;
    c.capabilities.push(CapabilityRecord {
        source: DataSourceId("crm".into()),
        duckdb_version: "v2.0.0".into(),
        extension_version: "tested".into(),
        remote_version: "tested".into(),
        evidence: "unit policy decision only".into(),
        operations: [
            "INSERT".into(),
            "CREATE_TABLE".into(),
            "ALTER_TABLE".into(),
            "ALTER_TABLE_ADD_COLUMN".into(),
        ]
        .into(),
        index_adapter: false,
    });
    let analyzer = Analyzer {
        namespace: None,
        sources: c.datasources.clone(),
        indexes: vec![],
    };

    for sql in [
        "INSERT INTO pg_crm.public.t VALUES(1)",
        "CREATE TABLE pg_crm.public.t2 (id INTEGER)",
        "ALTER TABLE pg_crm.public.t ADD COLUMN i INTEGER",
    ] {
        let request = Authorize {
            principal: "fedengine".into(),
            analysis: analyzer.analyze(sql).unwrap(),
        };
        let err = authorize(&c, &request).expect_err(sql);
        assert_eq!(err.sqlstate, "0A000", "{err:?}");
    }
}

#[test]
fn tenant_principal_isolates_metadata_scope_and_data_authorization() {
    use modorch_fedengine_contract::{CatalogHeader, CatalogHeads, SessionContext};
    use modorch_fedengine_policy::{Authorize, authorize_with_principals, session_metadata_scope};

    let mut c = configuration();
    c.management.enabled = true;
    c.management.tenant_isolation = true;
    c.pgwire.allow_cross_database = false;
    c.users.clear();
    c.grants.clear();
    c.capabilities.clear();
    c.datasources = vec![
        DataSourceDefinition {
            id: DataSourceId("t001_crm".into()),
            kind: DataSourceKind::Postgres,
            catalog_alias: "t001_crm".into(),
            namespace: Some("t001".into()),
            secret_ref: "file:t001/crm.dsn".into(),
            organization: None,
            default_schema: "public".into(),
            read_only: false,
            ddl_enabled: false,
            allowed_schemas: vec!["public".into()],
            enabled: true,
        },
        DataSourceDefinition {
            id: DataSourceId("t002_erp".into()),
            kind: DataSourceKind::Postgres,
            catalog_alias: "t002_erp".into(),
            namespace: Some("t002".into()),
            secret_ref: "file:t002/erp.dsn".into(),
            organization: None,
            default_schema: "public".into(),
            read_only: false,
            ddl_enabled: false,
            allowed_schemas: vec!["public".into()],
            enabled: true,
        },
    ];

    let p1 = TenantPrincipal {
        name: "t001_user".into(),
        namespace: "t001".into(),
        password_secret_ref: "file:t001/pw".into(),
        actions: ["SELECT".into(), "INSERT".into()].into_iter().collect(),
        enabled: true,
    };
    let p1_disabled = TenantPrincipal {
        name: "t001_disabled".into(),
        namespace: "t001".into(),
        password_secret_ref: "file:t001/pw2".into(),
        actions: ["SELECT".into()].into_iter().collect(),
        enabled: false,
    };
    let p2 = TenantPrincipal {
        name: "t002_user".into(),
        namespace: "t002".into(),
        password_secret_ref: "file:t002/pw".into(),
        actions: ["SELECT".into()].into_iter().collect(),
        enabled: true,
    };
    let principals = vec![p1.clone(), p1_disabled.clone(), p2.clone()];

    let make_header = |src: &DataSourceDefinition, snap_id: &str| CatalogHeader {
        source: ManagedSource {
            id: src.id.clone(),
            incarnation: format!("inc-{}", src.id.0),
            kind: src.kind,
            catalog_alias: src.catalog_alias.clone(),
            namespace: src.namespace.clone(),
            desired_revision: 1,
            applied_revision: Some(1),
            desired_enabled: true,
            status: SourceStatus::Active,
            generation: 1,
            deleted: false,
            current_operation: None,
            last_error: None,
            catalog_snapshot: Some(snap_id.into()),
        },
        applied: None,
        snapshot: Some(CatalogSnapshot {
            database_oid: 100,
            schema_oids: Default::default(),
            id: snap_id.into(),
            incarnation: format!("inc-{}", src.id.0),
            revision: 1,
            generation: 1,
            refreshed_at: "now".into(),
            complete: true,
            stale: false,
            structure_digest: "d".into(),
            schemas: vec!["public".into()],
            objects: vec![],
        }),
    };

    let db1 = VirtualDatabase {
        config: VirtualDatabaseConfig {
            name: "t001".into(),
            namespace: Some("t001".into()),
            owner: "t001_user".into(),
            connect: vec![],
            allow_connections: true,
            schemas: vec![VirtualSchemaConfig {
                name: "crm".into(),
                source: DataSourceId("t001_crm".into()),
                remote_schema: "public".into(),
            }],
        },
        managed: false,
        oid: 201,
        revision: 1,
        public_oid: 202,
        schemas: vec![VirtualSchema {
            object_epoch: "e1".into(),
            config: VirtualSchemaConfig {
                name: "crm".into(),
                source: DataSourceId("t001_crm".into()),
                remote_schema: "public".into(),
            },
            oid: 203,
            snapshot_id: Some("vsnap-t001".into()),
        }],
    };
    let db2 = VirtualDatabase {
        config: VirtualDatabaseConfig {
            name: "t002".into(),
            namespace: Some("t002".into()),
            owner: "t002_user".into(),
            connect: vec![],
            allow_connections: true,
            schemas: vec![],
        },
        managed: false,
        oid: 301,
        revision: 1,
        public_oid: 302,
        schemas: vec![],
    };

    let heads = CatalogHeads {
        sources: vec![
            make_header(&c.datasources[0], "snap-1"),
            make_header(&c.datasources[1], "snap-2"),
        ],
        databases: vec![db1, db2],
        principals: principals.clone(),
    };

    let scope = session_metadata_scope(
        &c,
        "t001_user",
        &SessionContext {
            database: "t001".into(),
            ..Default::default()
        },
        heads.clone(),
        &c.datasources,
    )
    .unwrap();
    assert_eq!(
        scope
            .databases
            .iter()
            .map(|d| d.config.name.as_str())
            .collect::<Vec<_>>(),
        vec!["t001"]
    );
    assert_eq!(
        scope.visible_roles.unwrap(),
        vec![
            "fedengine_system".to_string(),
            "t001_user".to_string(),
            "t001_disabled".to_string()
        ]
    );

    // Connecting to another tenant's database or internal source alias must fail with 3D000.
    for blocked in ["t002", "t001_crm", "t002_erp"] {
        let err = session_metadata_scope(
            &c,
            "t001_user",
            &SessionContext {
                database: blocked.into(),
                ..Default::default()
            },
            heads.clone(),
            &c.datasources,
        )
        .unwrap_err();
        assert_eq!(err.sqlstate, "3D000", "{blocked}: {err:?}");
    }

    // Disabled principal is denied on session scope and data auth.
    assert_eq!(
        session_metadata_scope(
            &c,
            "t001_disabled",
            &SessionContext {
                database: "t001".into(),
                ..Default::default()
            },
            heads,
            &c.datasources,
        )
        .unwrap_err()
        .sqlstate,
        "42501"
    );

    let a = Analyzer {
        namespace: None,
        sources: c.datasources.clone(),
        indexes: vec![],
    };
    let ok_select = Authorize {
        principal: "t001_user".into(),
        analysis: a.analyze("SELECT * FROM t001_crm.public.orders").unwrap(),
    };
    assert!(authorize_with_principals(&c, &principals, &ok_select).is_ok());

    let denied_delete = Authorize {
        principal: "t001_user".into(),
        analysis: a
            .analyze("DELETE FROM t001_crm.public.orders WHERE id = 1")
            .unwrap(),
    };
    assert_eq!(
        authorize_with_principals(&c, &principals, &denied_delete)
            .unwrap_err()
            .sqlstate,
        "42501"
    );

    let cross_ns = Authorize {
        principal: "t001_user".into(),
        analysis: a.analyze("SELECT * FROM t002_erp.public.invoices").unwrap(),
    };
    assert_eq!(
        authorize_with_principals(&c, &principals, &cross_ns)
            .unwrap_err()
            .sqlstate,
        "42501"
    );
}
