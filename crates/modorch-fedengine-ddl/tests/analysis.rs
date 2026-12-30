use modorch_fedengine_contract::PgType;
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
fn real_parser_splits_strings_comments_and_dollar_quotes() {
    assert_eq!(
        Analyzer::split("SELECT ';'; -- ;\n SELECT $$x;y$$;")
            .unwrap()
            .len(),
        2
    );
    assert!(Analyzer::split("SELECT 1; INSERT INTO pg_crm.public.t VALUES (1)").is_err());
    assert!(Analyzer::split("CREATE TABLE pg_crm.public.t(i INT); SELECT 1").is_err());
}

#[test]
fn cross_source_writes_and_dependencies_are_rejected() {
    let a = analyzer();
    for sql in [
        "INSERT INTO pg_crm.public.t SELECT * FROM mysql_erp.erp.t",
        "UPDATE pg_crm.public.t SET i=(SELECT max(i) FROM mysql_erp.erp.t)",
        "DELETE FROM pg_crm.public.t WHERE i IN (SELECT i FROM mysql_erp.erp.t)",
        "CREATE TABLE pg_crm.public.t AS SELECT * FROM mysql_erp.erp.t",
        "CREATE TABLE pg_crm.public.t (i INT REFERENCES mysql_erp.erp.t(i))",
        "CREATE TABLE pg_crm.public.t (i INT, FOREIGN KEY(i) REFERENCES mysql_erp.erp.t(i))",
        "CREATE INDEX mysql_erp.erp.x ON pg_crm.public.t(i)",
    ] {
        assert!(a.analyze(sql).is_err(), "must reject {sql}");
    }
}

#[test]
fn same_source_crud_ddl_and_federated_reads_bind_registered_identities() {
    let a = analyzer();
    for sql in [
        "SELECT * FROM pg_crm.public.t JOIN mysql_erp.erp.t USING(i)",
        "INSERT INTO pg_crm.public.t VALUES(1)",
        "UPDATE pg_crm.public.t SET i=2 WHERE i=1",
        "DELETE FROM mysql_erp.t WHERE i=1",
        "CREATE TABLE pg_crm.public.t(i INT)",
        "CREATE SCHEMA pg_crm.sales",
        "CREATE TABLE pg_crm.public.t AS SELECT * FROM pg_crm.public.s",
        "CREATE TABLE pg_crm.public.t(i INT REFERENCES pg_crm.public.s(i))",
        "CREATE INDEX x ON pg_crm.public.t(i)",
        "ALTER TABLE pg_crm.public.t ADD COLUMN s VARCHAR",
        "DROP TABLE pg_crm.public.t",
    ] {
        a.analyze(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    }
    assert_eq!(
        a.analyze("SELECT * FROM mysql_erp.t")
            .unwrap()
            .objects
            .iter()
            .next()
            .unwrap()
            .source,
        DataSourceId("erp".into())
    );
}

#[test]
fn reject_engine_administration_and_side_effect_functions_at_any_depth() {
    let a = analyzer();
    for sql in [
        "BEGIN",
        "COMMIT",
        "ROLLBACK",
        "ATTACH ':memory:' AS evil",
        "COPY pg_crm.public.t TO '/tmp/leak'",
        "SELECT * FROM read_csv('/etc/passwd')",
        "SELECT postgres_execute('pg_crm','DROP TABLE t')",
        "WITH x AS (SELECT mysql_execute('mysql_erp', 'DROP TABLE t')) SELECT * FROM x",
        "SELECT * FROM pg_catalog.pg_authid",
        "SELECT * FROM unknown.public.t",
        "CREATE DATABASE x",
        "CREATE TEMP TABLE pg_crm.public.t(i INT)",
        "DROP TABLE pg_crm.public.t CASCADE",
        "CREATE TABLE pg_crm.public.t(i INT) LOCATION '/tmp/x'",
    ] {
        assert!(a.analyze(sql).is_err(), "must reject {sql}");
    }
}

#[test]
fn ambiguous_defaults_and_mysql_namespaces_fail_closed() {
    let a = analyzer();
    assert!(a.analyze("SELECT * FROM t").is_err());
    assert!(a.analyze("CREATE SCHEMA mysql_erp.unauthorized").is_err());
    let sql =
        "WITH x AS (SELECT * FROM pg_crm.public.t) SELECT * FROM x JOIN mysql_erp.erp.t USING(i)";
    assert_eq!(a.analyze(sql).unwrap().sources.len(), 2);
}

#[test]
fn index_drop_requires_unique_real_table_ownership() {
    let mut a = analyzer();
    assert!(a.analyze("DROP INDEX pg_crm.public.x").is_err());
    let table = ObjectRef {
        source: DataSourceId("crm".into()),
        catalog: "pg_crm".into(),
        schema: "public".into(),
        name: "t".into(),
    };
    let index = ObjectRef {
        name: "x".into(),
        ..table.clone()
    };
    let owner = IndexOwner {
        index,
        table,
        protected: false,
    };
    a.indexes.push(owner.clone());
    assert!(a.analyze("DROP INDEX pg_crm.public.x").is_ok());
    a.indexes.push(owner);
    assert!(a.analyze("DROP INDEX pg_crm.public.x").is_err());
    a.indexes.pop();
    a.indexes[0].protected = true;
    assert!(a.analyze("DROP INDEX pg_crm.public.x").is_err());
}

#[test]
fn equal_physical_hosts_do_not_merge_datasource_ids() {
    let mut a = analyzer();
    let mut second = a.sources[0].clone();
    second.id = DataSourceId("crm2".into());
    second.catalog_alias = "pg_crm2".into();
    a.sources.push(second);
    assert!(
        a.analyze("CREATE TABLE pg_crm.public.t AS SELECT * FROM pg_crm2.public.t")
            .is_err()
    );
}

#[test]
fn custom_types_nested_writes_and_fake_builtin_tables_are_rejected() {
    let a = analyzer();
    for sql in [
        "CREATE TABLE pg_crm.public.t(i unknown.public.secret)",
        "ALTER TABLE pg_crm.public.t ALTER COLUMN i ADD GENERATED ALWAYS AS IDENTITY",
        "WITH x AS (DELETE FROM pg_crm.public.t) SELECT * FROM x",
        "SELECT * FROM range",
    ] {
        assert!(a.analyze(sql).is_err(), "must reject {sql}");
    }
    assert!(
        a.analyze("CREATE TABLE pg_crm.public.t(i INTEGER PRIMARY KEY)")
            .is_ok()
    );
}

#[test]
fn virtual_schema_bindings_keep_current_database_and_physical_source_distinct() {
    let mut a = analyzer();
    a.namespace = Some(BindingNamespace {
        routes: None,
        catalog: "fedengine".into(),
        allow_cross_database: false,
        search_path: vec!["missing".into(), "b".into(), "a".into()],
        relations: [("a".into(), "t".into()), ("b".into(), "t".into())].into(),
        bindings: [
            ("a".into(), (DataSourceId("crm".into()), "public".into())),
            ("b".into(), (DataSourceId("erp".into()), "erp".into())),
        ]
        .into(),
    });
    let analysis = a
        .analyze("SELECT a.t.i, fedengine.b.t.* FROM a.t JOIN fedengine.b.t USING(i)")
        .unwrap();
    assert_eq!(analysis.sources.len(), 2);
    assert!(analysis.sql.contains("\"pg_crm\".\"public\".\"t\""));
    assert!(analysis.sql.contains("\"mysql_erp\".\"erp\".\"t\""));
    assert_eq!(
        a.analyze("SELECT * FROM t")
            .unwrap()
            .objects
            .iter()
            .next()
            .unwrap()
            .source
            .0,
        "erp"
    );
    assert_eq!(
        a.analyze("SELECT * FROM pg_crm.public.t")
            .unwrap_err()
            .sqlstate,
        "0A000"
    );
    assert!(a.analyze("SELECT * FROM \"A\".t").is_err());
    a.namespace.as_mut().unwrap().allow_cross_database = true;
    assert!(a.analyze("SELECT * FROM pg_crm.public.t").is_ok());
}

#[test]
fn internal_custom_extension_functions_are_denied() {
    let a = analyzer();
    for func in [
        "postgres_crud_metadata",
        "postgres_guarded_mutation",
        "postgres_guarded_insert_returning",
        "postgres_ddl_capabilities",
        "postgres_ddl_describe",
        "postgres_guarded_ddl",
        "pg_clear_cache",
        "postgres_query",
        "postgres_execute",
        "mysql_crud_metadata",
        "mysql_guarded_mutation",
        "mysql_guarded_insert_returning",
        "mysql_ddl_capabilities",
        "mysql_ddl_describe",
        "mysql_guarded_ddl",
        "mysql_clear_cache",
        "mysql_query",
        "mysql_execute",
        "oracle_crud_metadata",
        "oracle_guarded_mutation",
        "oracle_relational_metadata",
        "oracle_clear_cache",
        "oracle_query",
        "oracle_execute",
        "sqlserver_crud_metadata",
        "sqlserver_guarded_mutation",
        "sqlserver_relational_metadata",
        "sqlserver_clear_cache",
        "sqlserver_clear_cache_scoped",
        "sqlserver_query",
        "sqlserver_execute",
        "dameng_crud_metadata",
        "dameng_guarded_mutation",
        "db2_crud_metadata",
        "db2_guarded_mutation",
        "odbc_relational_metadata",
        "odbc_catalog_clear_cache",
        "odbc_catalog_clear_cache_scoped",
        "odbc_query",
        "odbc_execute",
    ] {
        assert!(
            a.analyze(&format!("SELECT {func}('x')")).is_err(),
            "scalar call to {func} must be denied"
        );
        assert!(
            a.analyze(&format!("SELECT * FROM {func}('x')")).is_err(),
            "table function call to {func} must be denied"
        );
        assert!(
            a.analyze(&format!("CALL {func}('x')")).is_err(),
            "CALL to {func} must be denied"
        );
    }
}

#[test]
fn invalid_and_unsupported_casts_are_rejected() {
    let a = analyzer();
    for (sql, state) in [
        ("SELECT '{\"a\":1}'::JSONB", "0A000"),
        ("SELECT '{\"a\":1}'::pg_catalog.jsonb", "0A000"),
        ("SELECT 1::pg_catalog.integer", "42704"),
        ("SELECT 1::pg_catalog.bigint", "42704"),
        ("SELECT 1::pg_catalog.decimal", "42704"),
        ("SELECT 1::custom_schema.custom_type", "42704"),
        ("SELECT 1::money", "0A000"),
        ("SELECT '1.2.3.4'::inet", "0A000"),
        ("SELECT 1::DECIMAL(39,0)", "0A000"),
        ("SELECT 1::DECIMAL(10,11)", "22023"),
        ("SELECT ARRAY[ARRAY[1]]::INTEGER[][]", "0A000"),
    ] {
        let err = a.analyze(sql).expect_err(sql);
        assert_eq!(err.sqlstate, state, "{sql}");
    }
    for ok_sql in [
        "SELECT 1::DECIMAL(38,6)",
        "SELECT 1::pg_catalog.int4",
        "SELECT '1 day'::INTERVAL",
        "SELECT '550e8400-e29b-41d4-a716-446655440000'::UUID",
        "SELECT CAST('0101' AS pg_catalog.bit)",
        "SELECT CAST('0101' AS bit(4))",
        "SELECT CAST('0101' AS varbit(8))",
        "SELECT CAST('0101' AS pg_catalog.varbit)",
    ] {
        let out = a.analyze(ok_sql).unwrap();
        if ok_sql.contains("pg_catalog.bit") {
            assert!(
                out.sql.contains("\"bit\""),
                "expected quoted unconstrained bit: {}",
                out.sql
            );
            assert!(!out.sql.contains("pg_catalog."), "{}", out.sql);
        }
    }
    assert_eq!(
        a.analyze("SELECT CAST('0101' AS pg_catalog.bit(0))")
            .unwrap_err()
            .sqlstate,
        "0A000"
    );
}

#[test]
fn mixed_cast_and_bare_parameter_rewrites_only_bare_occurrences() {
    let (compact, slots) =
        modorch_fedengine_ddl::compact_parameters("SELECT $1::numeric + $3::int + $3, $1").unwrap();
    assert_eq!(slots, vec![0, 2]);
    let rewritten = modorch_fedengine_ddl::cast_parameters(
        &compact,
        &["DECIMAL(7,4)".into(), "INTEGER".into()],
    )
    .unwrap();
    assert!(rewritten.contains("DECIMAL(7,4)"), "{rewritten}");
    assert!(rewritten.contains("CAST($2 AS INTEGER)"), "{rewritten}");
}

#[test]
fn analyzed_virtual_schema_mysql_query_pushes_down_with_remote_schema() {
    let mut a = Analyzer {
        namespace: None,
        sources: vec![DataSourceDefinition {
            id: DataSourceId("mysql_src".into()),
            kind: DataSourceKind::Mariadb,
            catalog_alias: "mdb_crm".into(),
            namespace: None,
            secret_ref: "unused".into(),
            organization: None,
            default_schema: "crm".into(),
            read_only: true,
            ddl_enabled: false,
            allowed_schemas: vec!["crm".into()],
            enabled: true,
        }],
        indexes: vec![],
    };
    let mut bindings = std::collections::BTreeMap::new();
    bindings.insert(
        "sales".into(),
        (DataSourceId("mysql_src".into()), "crm".into()),
    );
    let mut routes = std::collections::BTreeMap::new();
    routes.insert(
        ("sales".into(), "orders".into()),
        (DataSourceId("mysql_src".into()), "crm".into()),
    );
    a.namespace = Some(BindingNamespace {
        catalog: "vdb".into(),
        allow_cross_database: false,
        bindings,
        routes: Some(routes),
        search_path: vec!["sales".into()],
        relations: RelationNames::from([("sales".into(), "orders".into())]),
    });
    let analysis = a.analyze("SELECT o.id, o.id FROM orders o").unwrap();
    let pushed =
        modorch_fedengine_ddl::rewrite_pushdown(&analysis.sql, &analysis.sources, &a.sources)
            .unwrap();
    assert!(pushed.contains("mysql_query('mdb_crm',"), "{pushed}");
    assert!(pushed.contains("`crm`.`orders`"), "{pushed}");
    assert!(pushed.contains("\"__fed_output_0\" AS \"id\""), "{pushed}");
}

#[test]
fn guarded_mutation_and_insert_returning_contracts() {
    let a = analyzer();
    let ok = a
        .analyze("INSERT INTO pg_crm.public.items (id, name) VALUES ($1, $2) RETURNING id")
        .unwrap();
    assert_eq!(ok.kind, Kind::Insert);
    assert_eq!(ok.returning.as_ref().unwrap().column, "id");
    assert_eq!(ok.primary.as_ref().unwrap().name, "items");

    for bad in [
        "INSERT INTO pg_crm.public.items VALUES (1, 'a') RETURNING *",
        "INSERT INTO pg_crm.public.items VALUES (1, 'a') RETURNING id, name",
        "INSERT INTO pg_crm.public.items VALUES (1, 'a') RETURNING id + 1",
    ] {
        assert_eq!(a.analyze(bad).unwrap_err().sqlstate, "0A000", "{bad}");
    }

    let pg_source = &a.sources[0];
    let pg_compact = modorch_fedengine_ddl::compact_parameters(&ok.sql)
        .unwrap()
        .0;
    let pg_plan = modorch_fedengine_ddl::build_guarded_mutation_plan(
        &pg_compact,
        pg_source,
        ok.primary.as_ref().unwrap(),
        ok.returning.as_ref(),
        &[PgType::Int4, PgType::Text],
    )
    .unwrap()
    .unwrap();
    assert!(pg_plan.native_sql.contains("\"public\".\"items\""));
    assert!(pg_plan.native_sql.contains("RETURNING id"));
    assert!(pg_plan.native_sql.contains("$1"));

    let my_ok = a
        .analyze("INSERT INTO mysql_erp.erp.items (id, name) VALUES ($1, $2) RETURNING id")
        .unwrap();
    let my_source = &a.sources[1];
    let my_compact = modorch_fedengine_ddl::compact_parameters(&my_ok.sql)
        .unwrap()
        .0;
    let my_plan = modorch_fedengine_ddl::build_guarded_mutation_plan(
        &my_compact,
        my_source,
        my_ok.primary.as_ref().unwrap(),
        my_ok.returning.as_ref(),
        &[PgType::Int4, PgType::Text],
    )
    .unwrap()
    .unwrap();
    assert!(my_plan.native_sql.contains("`erp`.`items`"));
    assert!(!my_plan.native_sql.contains("RETURNING"));
    assert!(my_plan.native_sql.contains("VALUES (?, ?)"));
    assert_eq!(my_plan.returning.unwrap().column, "id");

    let my_cast = a
        .analyze("INSERT INTO mysql_erp.erp.items (id, name) VALUES ($1::INTEGER, $2::VARCHAR)")
        .unwrap();
    let my_cast_plan = modorch_fedengine_ddl::build_guarded_mutation_plan(
        &my_cast.sql,
        my_source,
        my_cast.primary.as_ref().unwrap(),
        None,
        &[PgType::Int4, PgType::Text],
    )
    .unwrap()
    .unwrap();
    assert!(
        my_cast_plan.native_sql.contains("VALUES (?, ?)"),
        "{}",
        my_cast_plan.native_sql
    );
    assert!(
        !my_cast_plan.native_sql.contains("::"),
        "{}",
        my_cast_plan.native_sql
    );
}

#[test]
fn guarded_ddl_v2_through_v5_intents_and_dialect_bounds() {
    let mut a = analyzer();
    let table = ObjectRef {
        source: DataSourceId("crm".into()),
        catalog: "pg_crm".into(),
        schema: "public".into(),
        name: "items".into(),
    };
    let idx = ObjectRef {
        name: "items_idx".into(),
        ..table.clone()
    };
    a.indexes.push(IndexOwner {
        index: idx,
        table,
        protected: false,
    });

    let rename_tbl = a
        .analyze("ALTER TABLE pg_crm.public.items RENAME TO items2")
        .unwrap();
    assert_eq!(rename_tbl.capability, "ALTER_TABLE_RENAME_TABLE");
    let plan_v3 = rename_tbl
        .ddl_intent
        .unwrap()
        .into_guarded_plan(
            &a.sources[0],
            "crmdb".into(),
            "public".into(),
            String::new(),
        )
        .unwrap()
        .unwrap();
    assert_eq!(plan_v3.contract_version, 3);
    assert_eq!(plan_v3.action, "rename_table");
    assert_eq!(plan_v3.new_name, "items2");

    let rename_idx = a
        .analyze("ALTER INDEX pg_crm.public.items_idx RENAME TO items_idx2")
        .unwrap();
    assert_eq!(rename_idx.capability, "RENAME_INDEX");
    let idx_plan = rename_idx
        .ddl_intent
        .unwrap()
        .into_guarded_plan(
            &a.sources[0],
            "crmdb".into(),
            "public".into(),
            "items".into(),
        )
        .unwrap()
        .unwrap();
    assert_eq!(idx_plan.contract_version, 3);
    assert_eq!(idx_plan.owner, "items");

    let add_dec = a
        .analyze("ALTER TABLE pg_crm.public.items ADD COLUMN amount DECIMAL(18,4)")
        .unwrap();
    let plan_v5 = add_dec
        .ddl_intent
        .unwrap()
        .into_guarded_plan(
            &a.sources[0],
            "crmdb".into(),
            "public".into(),
            String::new(),
        )
        .unwrap()
        .unwrap();
    assert_eq!(plan_v5.contract_version, 5);
    assert_eq!(plan_v5.columns[0].precision, 18);
    assert_eq!(plan_v5.columns[0].scale, 4);

    let add_chk = a
        .analyze("ALTER TABLE pg_crm.public.items ADD CONSTRAINT chk_pos CHECK (amount > 0)")
        .unwrap();
    assert_eq!(add_chk.capability, "ALTER_TABLE_ADD_CONSTRAINT");
    let plan_v4 = add_chk
        .ddl_intent
        .unwrap()
        .into_guarded_plan(
            &a.sources[0],
            "crmdb".into(),
            "public".into(),
            String::new(),
        )
        .unwrap()
        .unwrap();
    assert_eq!(plan_v4.contract_version, 4);
    assert_eq!(plan_v4.constraint.unwrap().kind, "check");

    let my_not_null = a
        .analyze("ALTER TABLE mysql_erp.erp.items ALTER COLUMN name SET NOT NULL")
        .unwrap();
    let my_nn_plan = my_not_null
        .ddl_intent
        .unwrap()
        .into_guarded_plan(&a.sources[1], "erp".into(), "erp".into(), String::new())
        .unwrap()
        .unwrap();
    assert_eq!(my_nn_plan.contract_version, 4);
    assert_eq!(my_nn_plan.action, "set_not_null");
}

#[test]
fn pg_catalog_json_cast_unqualifies_to_json() {
    let a = analyzer();
    let res = a.analyze("SELECT '{\"a\":1}'::pg_catalog.json").unwrap();
    assert!(res.sql.contains("JSON"), "{}", res.sql);
    assert!(!res.sql.contains("pg_catalog.json"), "{}", res.sql);
}

#[test]
fn mariadb_guarded_mutation_and_ddl_reuse_mysql_contract() {
    let source = DataSourceDefinition {
        id: DataSourceId("mdb".into()),
        kind: DataSourceKind::Mariadb,
        catalog_alias: "mdb_erp".into(),
        namespace: None,
        secret_ref: "unused".into(),
        organization: None,
        default_schema: "erp".into(),
        read_only: false,
        ddl_enabled: true,
        allowed_schemas: vec!["erp".into()],
        enabled: true,
    };
    let a = Analyzer {
        namespace: None,
        sources: vec![source.clone()],
        indexes: vec![],
    };
    let ins = a
        .analyze("INSERT INTO mdb_erp.erp.items (id, name) VALUES ($1, $2) RETURNING id")
        .unwrap();
    let mut_plan = modorch_fedengine_ddl::build_guarded_mutation_plan(
        &ins.sql,
        &source,
        ins.primary.as_ref().unwrap(),
        ins.returning.as_ref(),
        &[PgType::Int4, PgType::Text],
    )
    .unwrap()
    .unwrap();
    assert!(
        mut_plan.native_sql.contains("`erp`.`items`"),
        "{}",
        mut_plan.native_sql
    );
    assert!(
        !mut_plan
            .native_sql
            .to_ascii_uppercase()
            .contains("RETURNING"),
        "{}",
        mut_plan.native_sql
    );
    assert_eq!(mut_plan.returning.unwrap().column, "id");

    let ddl = a
        .analyze("CREATE TABLE mdb_erp.erp.notes (id INTEGER, body TEXT)")
        .unwrap();
    let ddl_plan = ddl
        .ddl_intent
        .unwrap()
        .into_guarded_plan(&source, "erp".into(), "erp".into(), String::new())
        .unwrap()
        .unwrap();
    assert_eq!(ddl_plan.contract_version, 5);

    let mdb_not_null = a
        .analyze("ALTER TABLE mdb_erp.erp.items ALTER COLUMN name SET NOT NULL")
        .unwrap();
    let mdb_nn_plan = mdb_not_null
        .ddl_intent
        .unwrap()
        .into_guarded_plan(&source, "erp".into(), "erp".into(), String::new())
        .unwrap()
        .unwrap();
    assert_eq!(mdb_nn_plan.contract_version, 4);
    assert_eq!(mdb_nn_plan.action, "set_not_null");
}

#[test]
fn reindex_v5_ddl_starrocks_gate_and_oracle_mutation_rewrites() {
    let mut a = analyzer();
    let table = ObjectRef {
        source: DataSourceId("crm".into()),
        catalog: "pg_crm".into(),
        schema: "public".into(),
        name: "items".into(),
    };
    let idx = ObjectRef {
        name: "items_idx".into(),
        ..table.clone()
    };
    a.indexes.push(IndexOwner {
        index: idx,
        table,
        protected: false,
    });

    let reindex = a.analyze("REINDEX INDEX pg_crm.public.items_idx").unwrap();
    assert_eq!(reindex.action, "REINDEX");
    assert_eq!(reindex.capability, "REINDEX");
    let reindex_plan = reindex
        .ddl_intent
        .unwrap()
        .into_guarded_plan(
            &a.sources[0],
            "crmdb".into(),
            "public".into(),
            "items".into(),
        )
        .unwrap()
        .unwrap();
    assert_eq!(reindex_plan.contract_version, 4);
    assert_eq!(reindex_plan.action, "reindex");
    assert_eq!(reindex_plan.owner, "items");
    assert!(a.analyze("REINDEX TABLE pg_crm.public.items").is_err());

    let drop_col = a
        .analyze("ALTER TABLE pg_crm.public.items DROP COLUMN note")
        .unwrap()
        .ddl_intent
        .unwrap()
        .into_guarded_plan(
            &a.sources[0],
            "crmdb".into(),
            "public".into(),
            String::new(),
        )
        .unwrap()
        .unwrap();
    assert_eq!(drop_col.contract_version, 5);
    assert_eq!(drop_col.action, "drop_column");
    assert_eq!(drop_col.column_name, "note");

    let alter_col = a
        .analyze("ALTER TABLE mysql_erp.erp.items ALTER COLUMN amount TYPE DECIMAL(18, 4)")
        .unwrap()
        .ddl_intent
        .unwrap()
        .into_guarded_plan(&a.sources[1], "erp".into(), "erp".into(), String::new())
        .unwrap()
        .unwrap();
    assert_eq!(alter_col.contract_version, 5);
    assert_eq!(alter_col.action, "alter_column_type");
    assert_eq!(alter_col.column_name, "amount");
    assert_eq!(alter_col.columns[0].precision, 18);

    let create_schema = a
        .analyze("CREATE SCHEMA pg_crm.sales")
        .unwrap()
        .ddl_intent
        .unwrap()
        .into_guarded_plan(&a.sources[0], "crmdb".into(), "sales".into(), String::new())
        .unwrap()
        .unwrap();
    assert_eq!(create_schema.contract_version, 5);
    assert_eq!(create_schema.action, "create_schema");
    assert_eq!(create_schema.table_name, "sales");

    let oracle_source = DataSourceDefinition {
        id: DataSourceId("ora".into()),
        kind: DataSourceKind::Oracle,
        catalog_alias: "ora_db".into(),
        namespace: None,
        secret_ref: "unused".into(),
        organization: None,
        default_schema: "HR".into(),
        read_only: false,
        ddl_enabled: true,
        allowed_schemas: vec!["HR".into()],
        enabled: true,
    };
    let hana_source = DataSourceDefinition {
        id: DataSourceId("hana".into()),
        kind: DataSourceKind::Hana,
        catalog_alias: "hana_db".into(),
        namespace: None,
        secret_ref: "unused".into(),
        organization: None,
        default_schema: "APP".into(),
        read_only: false,
        ddl_enabled: true,
        allowed_schemas: vec!["APP".into()],
        enabled: true,
    };
    let sr_source = DataSourceDefinition {
        id: DataSourceId("sr".into()),
        kind: DataSourceKind::Starrocks,
        catalog_alias: "sr_db".into(),
        namespace: None,
        secret_ref: "unused".into(),
        organization: None,
        default_schema: "analytics".into(),
        read_only: false,
        ddl_enabled: true,
        allowed_schemas: vec!["analytics".into()],
        enabled: true,
    };
    let ext_analyzer = Analyzer {
        namespace: None,
        sources: vec![
            oracle_source.clone(),
            hana_source.clone(),
            sr_source.clone(),
        ],
        indexes: vec![],
    };

    let ora_ins = ext_analyzer
        .analyze("INSERT INTO ora_db.\"HR\".events (id, created_at) VALUES ($1, $2), ($3, $4)")
        .unwrap();
    let ora_plan = modorch_fedengine_ddl::build_guarded_mutation_plan(
        &modorch_fedengine_ddl::compact_parameters(&ora_ins.sql)
            .unwrap()
            .0,
        &oracle_source,
        ora_ins.primary.as_ref().unwrap(),
        None,
        &[
            PgType::Int8,
            PgType::Timestamp,
            PgType::Int8,
            PgType::Timestamp,
        ],
    )
    .unwrap()
    .unwrap();
    assert!(
        ora_plan.native_sql.starts_with("INSERT ALL "),
        "{}",
        ora_plan.native_sql
    );
    assert!(
        ora_plan
            .native_sql
            .contains("TO_TIMESTAMP(?, 'YYYY-MM-DD HH24:MI:SS.FF6')"),
        "{}",
        ora_plan.native_sql
    );
    assert!(
        ora_plan.native_sql.ends_with("SELECT 1 FROM DUAL"),
        "{}",
        ora_plan.native_sql
    );

    let hana_ins = ext_analyzer
        .analyze("INSERT INTO hana_db.\"APP\".items (id) VALUES ($1)")
        .unwrap();
    let hana_plan = modorch_fedengine_ddl::build_guarded_mutation_plan(
        &modorch_fedengine_ddl::compact_parameters(&hana_ins.sql)
            .unwrap()
            .0,
        &hana_source,
        hana_ins.primary.as_ref().unwrap(),
        None,
        &[PgType::Int8],
    )
    .unwrap()
    .unwrap();
    assert!(hana_plan.native_sql.contains("\"APP\".\"items\""));

    let sr_ins = ext_analyzer
        .analyze("INSERT INTO sr_db.analytics.items (id) VALUES ($1)")
        .unwrap();
    assert!(
        modorch_fedengine_ddl::build_guarded_mutation_plan(
            &modorch_fedengine_ddl::compact_parameters(&sr_ins.sql)
                .unwrap()
                .0,
            &sr_source,
            sr_ins.primary.as_ref().unwrap(),
            None,
            &[PgType::Int8],
        )
        .is_err()
    );
}

fn test_source(id: &str, kind: DataSourceKind, alias: &str, schema: &str) -> DataSourceDefinition {
    DataSourceDefinition {
        id: DataSourceId(id.into()),
        kind,
        catalog_alias: alias.into(),
        namespace: None,
        secret_ref: "unused".into(),
        organization: None,
        default_schema: schema.into(),
        read_only: false,
        ddl_enabled: true,
        allowed_schemas: vec![schema.into()],
        enabled: true,
    }
}

#[test]
fn ddl_v6_constraints_conditional_and_ctas_across_dialects() {
    let pg = test_source("pg", DataSourceKind::Postgres, "pg_s", "public");
    let my = test_source("my", DataSourceKind::Mysql, "my_s", "app");
    let mdb = test_source("mdb", DataSourceKind::Mariadb, "mdb_s", "app");
    let ora = test_source("ora", DataSourceKind::Oracle, "ora_s", "HR");
    let mssql = test_source("ms", DataSourceKind::Sqlserver, "ms_s", "dbo");
    let dm = test_source("dm", DataSourceKind::Dameng, "dm_s", "DM");
    let db2 = test_source("db2", DataSourceKind::Db2, "db2_s", "DB2INST1");
    let hana = test_source("hana", DataSourceKind::Hana, "hana_s", "APP");

    let sources = vec![
        pg.clone(),
        my.clone(),
        mdb.clone(),
        ora.clone(),
        mssql.clone(),
        dm.clone(),
        db2.clone(),
        hana.clone(),
    ];
    let mut a = Analyzer {
        namespace: None,
        sources,
        indexes: vec![],
    };

    // v6 CREATE TABLE with inline column options + table constraints
    let ct = a
        .analyze(
            "CREATE TABLE IF NOT EXISTS pg_s.public.orders (\
             id BIGINT PRIMARY KEY, \
             code VARCHAR(32) NOT NULL UNIQUE DEFAULT 'new', \
             parent_id BIGINT, \
             qty INTEGER NOT NULL DEFAULT 1, \
             FOREIGN KEY (parent_id) REFERENCES pg_s.public.parents(id), \
             CHECK (qty > 0))",
        )
        .unwrap();
    let ct_plan = ct
        .ddl_intent
        .unwrap()
        .into_guarded_plan(&pg, "db".into(), "public".into(), String::new())
        .unwrap()
        .unwrap();
    assert_eq!(ct_plan.contract_version, 6);
    assert!(ct_plan.conditional);
    assert_eq!(ct_plan.columns.len(), 4);
    assert!(ct_plan.columns[0].primary_key);
    assert!(ct_plan.columns[1].not_null);
    assert!(ct_plan.columns[1].unique);
    assert_eq!(ct_plan.columns[1].default_kind.as_deref(), Some("string"));
    assert_eq!(ct_plan.columns[1].default_value.as_deref(), Some("new"));
    assert!(ct_plan.columns[3].not_null);
    assert_eq!(ct_plan.columns[3].default_kind.as_deref(), Some("integer"));
    assert_eq!(ct_plan.columns[3].default_value.as_deref(), Some("1"));
    assert_eq!(ct_plan.constraints.len(), 2);
    assert_eq!(ct_plan.constraints[0].kind, "foreign_key");
    assert_eq!(ct_plan.constraints[1].kind, "check");

    // v6 ADD COLUMN with inline modifiers
    let add_col = a
        .analyze(
            "ALTER TABLE my_s.app.orders ADD COLUMN IF NOT EXISTS note VARCHAR(64) NOT NULL DEFAULT 'ok'",
        )
        .unwrap();
    let add_plan = add_col
        .ddl_intent
        .unwrap()
        .into_guarded_plan(&my, "app".into(), "app".into(), String::new())
        .unwrap()
        .unwrap();
    assert_eq!(add_plan.contract_version, 6);
    assert!(add_plan.conditional);
    assert_eq!(add_plan.columns.len(), 1);
    assert!(add_plan.columns[0].not_null);
    assert_eq!(add_plan.columns[0].default_kind.as_deref(), Some("string"));

    // Conditional DDL actions + DROP NOT NULL + DROP INDEX IF EXISTS
    for (src, db, schema, sql) in [
        (&my, "app", "app", "DROP TABLE IF EXISTS my_s.app.orders"),
        (&my, "app", "app", "CREATE SCHEMA IF NOT EXISTS my_s.app"),
        (&my, "app", "app", "DROP SCHEMA IF EXISTS my_s.app"),
        (
            &my,
            "app",
            "app",
            "ALTER TABLE my_s.app.orders DROP COLUMN IF EXISTS note",
        ),
        (
            &my,
            "app",
            "app",
            "CREATE INDEX IF NOT EXISTS idx_o ON my_s.app.orders (code)",
        ),
        (
            &my,
            "app",
            "app",
            "ALTER TABLE my_s.app.orders ALTER COLUMN qty DROP NOT NULL",
        ),
    ] {
        let p = a
            .analyze(sql)
            .unwrap()
            .ddl_intent
            .unwrap()
            .into_guarded_plan(src, db.into(), schema.into(), String::new())
            .unwrap()
            .unwrap();
        if sql.contains("IF ") {
            assert!(p.conditional, "{sql}");
        } else {
            assert_eq!(p.action, "drop_not_null");
        }
    }
    let drop_missing_ok = a
        .analyze("DROP INDEX IF EXISTS pg_s.public.missing_idx")
        .unwrap();
    let drop_missing_plan = drop_missing_ok
        .ddl_intent
        .unwrap()
        .into_guarded_plan(&pg, "db".into(), "public".into(), String::new())
        .unwrap()
        .unwrap();
    assert!(drop_missing_plan.conditional);
    assert_eq!(
        a.analyze("DROP INDEX pg_s.public.missing_idx")
            .unwrap_err()
            .sqlstate,
        "42704"
    );
    a.indexes.push(IndexOwner {
        index: ObjectRef {
            source: pg.id.clone(),
            catalog: "pg_s".into(),
            schema: "public".into(),
            name: "existing_idx".into(),
        },
        table: ObjectRef {
            source: pg.id.clone(),
            catalog: "pg_s".into(),
            schema: "public".into(),
            name: "orders".into(),
        },
        protected: false,
    });
    assert!(
        a.analyze("DROP INDEX IF EXISTS pg_s.public.existing_idx")
            .is_ok()
    );

    // Expanded column types per dialect & rejections
    for (src, db, schema, col_def) in [
        (
            &my,
            "app",
            "app",
            "flag BOOLEAN, at_t TIME, ts TIMESTAMPTZ, raw_b BYTEA",
        ),
        (
            &mdb,
            "app",
            "app",
            "flag BOOLEAN, at_t TIME, ts TIMESTAMPTZ, raw_b BYTEA",
        ),
        (&ora, "ORCL", "HR", "raw_b BYTEA, ts TIMESTAMPTZ"),
        (&mssql, "master", "dbo", "ts TIMESTAMPTZ, uid UUID"),
        (
            &dm,
            "DAMENG",
            "DM",
            "flag BOOLEAN, at_t TIME, ts TIMESTAMPTZ, raw_b BYTEA",
        ),
        (
            &db2,
            "TESTDB",
            "DB2INST1",
            "flag BOOLEAN, at_t TIME, raw_b BYTEA",
        ),
        (&hana, "HDB", "APP", "flag BOOLEAN, at_t TIME, raw_b BYTEA"),
    ] {
        let stmt = format!(
            "CREATE TABLE {}.\"{schema}\".t ({col_def})",
            src.catalog_alias
        );
        let plan = a
            .analyze(&stmt)
            .unwrap()
            .ddl_intent
            .unwrap()
            .into_guarded_plan(src, db.into(), schema.into(), String::new())
            .unwrap()
            .unwrap();
        assert_eq!(plan.contract_version, 5, "{stmt}");
    }
    for (src, db, schema, col_def) in [
        (&my, "app", "app", "uid UUID"),
        (&mdb, "app", "app", "uid UUID"),
        (&ora, "ORCL", "HR", "flag BOOLEAN"),
        (&ora, "ORCL", "HR", "uid UUID"),
        (&ora, "ORCL", "HR", "at_t TIME"),
        (&dm, "DAMENG", "DM", "uid UUID"),
        (&db2, "TESTDB", "DB2INST1", "uid UUID"),
        (&db2, "TESTDB", "DB2INST1", "ts TIMESTAMPTZ"),
        (&db2, "TESTDB", "DB2INST1", "at_t TIME(3)"),
        (&hana, "HDB", "APP", "uid UUID"),
        (&hana, "HDB", "APP", "ts TIMESTAMPTZ"),
        (&hana, "HDB", "APP", "at_t TIME(6)"),
    ] {
        let stmt = format!(
            "CREATE TABLE {}.\"{schema}\".t ({col_def})",
            src.catalog_alias
        );
        let parsed = a.analyze(&stmt).unwrap();
        assert!(
            parsed
                .ddl_intent
                .unwrap()
                .into_guarded_plan(src, db.into(), schema.into(), String::new())
                .is_err(),
            "expected error for {stmt}"
        );
    }

    // ODBC 5-source CTAS -> v6 create_table_as with rewritten query_sql; PG/MySQL -> Ok(None)
    for (src, db, schema) in [
        (&ora, "ORCL", "HR"),
        (&mssql, "master", "dbo"),
        (&dm, "DAMENG", "DM"),
        (&db2, "TESTDB", "DB2INST1"),
        (&hana, "HDB", "APP"),
    ] {
        let sql = format!(
            "CREATE TABLE {0}.\"{1}\".copy_t AS SELECT id, name FROM {0}.\"{1}\".src_t WHERE id > 0",
            src.catalog_alias, schema
        );
        let analyzed = a.analyze(&sql).unwrap();
        let plan = analyzed
            .ddl_intent
            .unwrap()
            .into_guarded_plan(src, db.into(), schema.into(), String::new())
            .unwrap()
            .unwrap();
        assert_eq!(plan.contract_version, 6);
        assert_eq!(plan.action, "create_table_as");
        let q = plan.query_sql.unwrap();
        assert!(!q.contains(&src.catalog_alias), "{q}");
        assert!(q.contains("src_t"), "{q}");
    }
    let pg_ctas = a
        .analyze("CREATE TABLE pg_s.public.copy_t AS SELECT id FROM pg_s.public.src_t")
        .unwrap();
    assert!(
        pg_ctas
            .ddl_intent
            .unwrap()
            .into_guarded_plan(&pg, "db".into(), "public".into(), String::new())
            .unwrap()
            .is_none()
    );
    let ms_cte = a
        .analyze(
            "CREATE TABLE ms_s.dbo.copy_t AS WITH c AS (SELECT id FROM ms_s.dbo.src_t) SELECT id FROM c",
        )
        .unwrap();
    assert!(
        ms_cte
            .ddl_intent
            .unwrap()
            .into_guarded_plan(&mssql, "master".into(), "dbo".into(), String::new())
            .is_err()
    );
    let ora_param_ctas = a.analyze(
        "CREATE TABLE ora_s.\"HR\".copy_t AS SELECT id FROM ora_s.\"HR\".src_t WHERE id = $1",
    );
    if let Ok(parsed) = ora_param_ctas {
        assert!(
            parsed
                .ddl_intent
                .unwrap()
                .into_guarded_plan(&ora, "ORCL".into(), "HR".into(), String::new())
                .is_err()
        );
    }
}

#[test]
fn guarded_mutation_param_reuse_reorder_and_all_dialect_returning() {
    let pg = test_source("pg", DataSourceKind::Postgres, "pg_s", "public");
    let gp = test_source("gp", DataSourceKind::Greenplum, "gp_s", "public");
    let kb = test_source("kb", DataSourceKind::Kingbasees, "kb_s", "public");
    let my = test_source("my", DataSourceKind::Mysql, "my_s", "app");
    let mdb = test_source("mdb", DataSourceKind::Mariadb, "mdb_s", "app");
    let ora = test_source("ora", DataSourceKind::Oracle, "ora_s", "HR");
    let mssql = test_source("ms", DataSourceKind::Sqlserver, "ms_s", "dbo");
    let dm = test_source("dm", DataSourceKind::Dameng, "dm_s", "DM");
    let db2 = test_source("db2", DataSourceKind::Db2, "db2_s", "DB2INST1");
    let hana = test_source("hana", DataSourceKind::Hana, "hana_s", "APP");

    let a = Analyzer {
        namespace: None,
        sources: vec![
            pg.clone(),
            gp.clone(),
            kb.clone(),
            my.clone(),
            mdb.clone(),
            ora.clone(),
            mssql.clone(),
            dm.clone(),
            db2.clone(),
            hana.clone(),
        ],
        indexes: vec![],
    };

    // Out-of-order ($2 ... $1) and reuse ($1 ... $1) on ?-placeholder dialect
    let upd_reorder = a
        .analyze("UPDATE my_s.app.items SET name = $2, note = $1 WHERE id = $1")
        .unwrap();
    let (sql, _) = modorch_fedengine_ddl::compact_parameters(&upd_reorder.sql).unwrap();
    let plan = modorch_fedengine_ddl::build_guarded_mutation_plan(
        &sql,
        &my,
        upd_reorder.primary.as_ref().unwrap(),
        None,
        &[PgType::Int8, PgType::Text],
    )
    .unwrap()
    .unwrap();
    assert_eq!(plan.param_map, vec![1, 0, 0]);
    assert!(
        plan.native_sql.contains("name = ?, note = ? WHERE id = ?"),
        "{}",
        plan.native_sql
    );

    // INSERT ... RETURNING allowed across all 10 guarded dialects
    for src in [&pg, &gp, &kb, &my, &mdb, &ora, &mssql, &dm, &db2, &hana] {
        let sql = format!(
            "INSERT INTO {}.\"{}\".items (id, name) VALUES ($1, $2) RETURNING id",
            src.catalog_alias, src.default_schema
        );
        let ins = a.analyze(&sql).unwrap();
        let (compact, _) = modorch_fedengine_ddl::compact_parameters(&ins.sql).unwrap();
        let mp = modorch_fedengine_ddl::build_guarded_mutation_plan(
            &compact,
            src,
            ins.primary.as_ref().unwrap(),
            ins.returning.as_ref(),
            &[PgType::Int8, PgType::Text],
        )
        .unwrap()
        .unwrap();
        match src.kind {
            DataSourceKind::Sqlserver => {
                assert!(
                    mp.native_sql.contains("OUTPUT INSERTED.[id]"),
                    "{}",
                    mp.native_sql
                )
            }
            DataSourceKind::Db2 => assert!(
                mp.native_sql
                    .starts_with("SELECT \"id\" FROM FINAL TABLE ("),
                "{}",
                mp.native_sql
            ),
            DataSourceKind::Oracle | DataSourceKind::Dameng => {
                assert!(
                    mp.native_sql.ends_with(" RETURNING \"id\" INTO ?"),
                    "{}",
                    mp.native_sql
                );
            }
            DataSourceKind::Mysql | DataSourceKind::Mariadb | DataSourceKind::Hana => {
                assert!(
                    !mp.native_sql.to_ascii_uppercase().contains("RETURNING"),
                    "{}",
                    mp.native_sql
                );
            }
            _ => assert!(mp.native_sql.contains("RETURNING id"), "{}", mp.native_sql),
        }
    }

    // Oracle/Dameng multi-row INSERT RETURNING -> 0A000
    for src in [&ora, &dm] {
        let sql = format!(
            "INSERT INTO {}.\"{}\".items (id, name) VALUES ($1, $2), ($3, $4) RETURNING id",
            src.catalog_alias, src.default_schema
        );
        let ins = a.analyze(&sql).unwrap();
        let (compact, _) = modorch_fedengine_ddl::compact_parameters(&ins.sql).unwrap();
        let err = modorch_fedengine_ddl::build_guarded_mutation_plan(
            &compact,
            src,
            ins.primary.as_ref().unwrap(),
            ins.returning.as_ref(),
            &[PgType::Int8, PgType::Text, PgType::Int8, PgType::Text],
        )
        .unwrap_err();
        assert_eq!(err.sqlstate, "0A000");
    }

    // UPDATE ... RETURNING
    for src in [&pg, &gp, &kb, &ora, &mssql, &dm, &db2] {
        let sql = format!(
            "UPDATE {}.\"{}\".items SET name = $1 WHERE id = $2 RETURNING id",
            src.catalog_alias, src.default_schema
        );
        let upd = a.analyze(&sql).unwrap();
        let (compact, _) = modorch_fedengine_ddl::compact_parameters(&upd.sql).unwrap();
        let mp = modorch_fedengine_ddl::build_guarded_mutation_plan(
            &compact,
            src,
            upd.primary.as_ref().unwrap(),
            upd.returning.as_ref(),
            &[PgType::Text, PgType::Int8],
        )
        .unwrap()
        .unwrap();
        match src.kind {
            DataSourceKind::Sqlserver => {
                assert!(
                    mp.native_sql.contains("OUTPUT INSERTED.[id]"),
                    "{}",
                    mp.native_sql
                )
            }
            DataSourceKind::Db2 => assert!(
                mp.native_sql
                    .starts_with("SELECT \"id\" FROM FINAL TABLE ("),
                "{}",
                mp.native_sql
            ),
            DataSourceKind::Oracle | DataSourceKind::Dameng => {
                assert!(
                    mp.native_sql.ends_with(" RETURNING \"id\" INTO ?"),
                    "{}",
                    mp.native_sql
                );
            }
            _ => assert!(mp.native_sql.contains("RETURNING id"), "{}", mp.native_sql),
        }
    }
    for src in [&my, &mdb, &hana] {
        let sql = format!(
            "UPDATE {}.\"{}\".items SET name = $1 WHERE id = $2 RETURNING id",
            src.catalog_alias, src.default_schema
        );
        let upd = a.analyze(&sql).unwrap();
        let err = modorch_fedengine_ddl::build_guarded_mutation_plan(
            &upd.sql,
            src,
            upd.primary.as_ref().unwrap(),
            upd.returning.as_ref(),
            &[PgType::Text, PgType::Int8],
        )
        .unwrap_err();
        assert_eq!(err.sqlstate, "0A000");
    }

    // DELETE ... RETURNING
    for src in [&pg, &gp, &kb, &mdb, &ora, &mssql, &dm, &db2] {
        let sql = format!(
            "DELETE FROM {}.\"{}\".items WHERE id = $1 RETURNING id",
            src.catalog_alias, src.default_schema
        );
        let del = a.analyze(&sql).unwrap();
        let mp = modorch_fedengine_ddl::build_guarded_mutation_plan(
            &del.sql,
            src,
            del.primary.as_ref().unwrap(),
            del.returning.as_ref(),
            &[PgType::Int8],
        )
        .unwrap()
        .unwrap();
        match src.kind {
            DataSourceKind::Sqlserver => {
                assert!(
                    mp.native_sql.contains("OUTPUT DELETED.[id]"),
                    "{}",
                    mp.native_sql
                )
            }
            DataSourceKind::Db2 => assert!(
                mp.native_sql.starts_with("SELECT \"id\" FROM OLD TABLE ("),
                "{}",
                mp.native_sql
            ),
            DataSourceKind::Oracle | DataSourceKind::Dameng => {
                assert!(
                    mp.native_sql.ends_with(" RETURNING \"id\" INTO ?"),
                    "{}",
                    mp.native_sql
                );
            }
            _ => assert!(mp.native_sql.contains("RETURNING id"), "{}", mp.native_sql),
        }
    }
    for src in [&my, &hana] {
        let sql = format!(
            "DELETE FROM {}.\"{}\".items WHERE id = $1 RETURNING id",
            src.catalog_alias, src.default_schema
        );
        let del = a.analyze(&sql).unwrap();
        let err = modorch_fedengine_ddl::build_guarded_mutation_plan(
            &del.sql,
            src,
            del.primary.as_ref().unwrap(),
            del.returning.as_ref(),
            &[PgType::Int8],
        )
        .unwrap_err();
        assert_eq!(err.sqlstate, "0A000");
    }
}

#[test]
fn fqe_9_00_ddl_precision_gates_widening_and_dml_casts() {
    let pg = test_source("pg", DataSourceKind::Postgres, "pg_s", "public");
    let gp = test_source("gp", DataSourceKind::Greenplum, "gp_s", "public");
    let kb = test_source("kb", DataSourceKind::Kingbasees, "kb_s", "public");
    let my = test_source("my", DataSourceKind::Mysql, "my_s", "app");
    let mdb = test_source("mdb", DataSourceKind::Mariadb, "mdb_s", "app");
    let ora = test_source("ora", DataSourceKind::Oracle, "ora_s", "HR");
    let mssql = test_source("ms", DataSourceKind::Sqlserver, "ms_s", "dbo");
    let dm = test_source("dm", DataSourceKind::Dameng, "dm_s", "DM");
    let db2 = test_source("db2", DataSourceKind::Db2, "db2_s", "DB2INST1");
    let hana = test_source("hana", DataSourceKind::Hana, "hana_s", "APP");

    let a = Analyzer {
        namespace: None,
        sources: vec![
            pg.clone(),
            gp.clone(),
            kb.clone(),
            my.clone(),
            mdb.clone(),
            ora.clone(),
            mssql.clone(),
            dm.clone(),
            db2.clone(),
            hana.clone(),
        ],
        indexes: vec![],
    };

    // Omitted temporal precision defaults to 6 for TIME, TIMESTAMP, TIMESTAMPTZ
    let temporal = a
        .analyze("CREATE TABLE pg_s.public.t (a TIME, b TIMESTAMP, c TIMESTAMPTZ, d TIME(0))")
        .unwrap();
    let plan = temporal
        .ddl_intent
        .unwrap()
        .into_guarded_plan(&pg, "db".into(), "public".into(), String::new())
        .unwrap()
        .unwrap();
    assert_eq!(plan.columns[0].precision, 6);
    assert_eq!(plan.columns[1].precision, 6);
    assert_eq!(plan.columns[2].precision, 6);
    assert_eq!(plan.columns[3].precision, 0);

    // Invalid VARCHAR(0) and temporal precision > 6 rejected early
    assert!(
        a.analyze("CREATE TABLE pg_s.public.t (s VARCHAR(0))")
            .is_err()
    );
    assert!(
        a.analyze("CREATE TABLE pg_s.public.t (t TIMESTAMP(7))")
            .is_err()
    );

    // NULL / NOT NULL / PRIMARY KEY / DEFAULT NULL contradictions rejected
    for bad_ddl in [
        "CREATE TABLE pg_s.public.t (id BIGINT NOT NULL DEFAULT NULL)",
        "CREATE TABLE pg_s.public.t (id BIGINT PRIMARY KEY DEFAULT NULL)",
        "CREATE TABLE pg_s.public.t (id BIGINT NULL PRIMARY KEY)",
        "CREATE TABLE pg_s.public.t (id BIGINT DEFAULT NULL, PRIMARY KEY (id))",
        "ALTER TABLE pg_s.public.t ADD COLUMN id BIGINT NOT NULL DEFAULT NULL",
    ] {
        assert!(a.analyze(bad_ddl).is_err(), "expected error: {bad_ddl}");
    }

    // Greenplum foreign key rejected; DB2 column ops & Oracle/Dameng/DB2/HANA TRUNCATE RESTART rejected
    for (src, db, schema, sql) in [
        (
            &gp,
            "db",
            "public",
            "ALTER TABLE gp_s.public.orders ADD CONSTRAINT fk_p FOREIGN KEY (parent_id) REFERENCES gp_s.public.parents(id)",
        ),
        (
            &db2,
            "TESTDB",
            "DB2INST1",
            "ALTER TABLE db2_s.\"DB2INST1\".orders DROP COLUMN note",
        ),
        (
            &db2,
            "TESTDB",
            "DB2INST1",
            "ALTER TABLE db2_s.\"DB2INST1\".orders ALTER COLUMN qty SET NOT NULL",
        ),
        (
            &db2,
            "TESTDB",
            "DB2INST1",
            "ALTER TABLE db2_s.\"DB2INST1\".orders ALTER COLUMN qty DROP NOT NULL",
        ),
        (
            &ora,
            "ORCL",
            "HR",
            "CREATE TABLE ora_s.\"HR\".bad (s VARCHAR(10) DEFAULT '')",
        ),
        (
            &ora,
            "ORCL",
            "HR",
            "CREATE TABLE ora_s.\"HR\".bad (b INTEGER DEFAULT true)",
        ),
        (
            &ora,
            "ORCL",
            "HR",
            "ALTER TABLE ora_s.\"HR\".bad ALTER COLUMN s SET DEFAULT ''",
        ),
        (
            &ora,
            "ORCL",
            "HR",
            "ALTER TABLE ora_s.\"HR\".bad ALTER COLUMN b SET DEFAULT false",
        ),
        (
            &ora,
            "ORCL",
            "HR",
            "TRUNCATE TABLE ora_s.\"HR\".orders RESTART IDENTITY",
        ),
        (
            &dm,
            "DAMENG",
            "DM",
            "TRUNCATE TABLE dm_s.\"DM\".orders RESTART IDENTITY",
        ),
        (
            &db2,
            "TESTDB",
            "DB2INST1",
            "TRUNCATE TABLE db2_s.\"DB2INST1\".orders RESTART IDENTITY",
        ),
        (
            &hana,
            "HDB",
            "APP",
            "TRUNCATE TABLE hana_s.\"APP\".orders RESTART IDENTITY",
        ),
    ] {
        let analyzed = a.analyze(sql).unwrap_or_else(|e| panic!("{sql}: {e:?}"));
        let err = analyzed
            .ddl_intent
            .unwrap()
            .into_guarded_plan(src, db.into(), schema.into(), String::new())
            .unwrap_err();
        assert_eq!(err.sqlstate, "0A000", "{sql}");
    }

    // REINDEX allowed on Oracle, SQL Server, Dameng per ddl-capability-matrix.md
    let mut reindex_analyzer = a.clone();
    for (src, schema, tbl, idx) in [
        (&ora, "HR", "orders", "ora_orders_idx"),
        (&mssql, "dbo", "orders", "ms_orders_idx"),
        (&dm, "DM", "orders", "dm_orders_idx"),
    ] {
        reindex_analyzer.indexes.push(IndexOwner {
            index: ObjectRef {
                source: src.id.clone(),
                catalog: src.catalog_alias.clone(),
                schema: schema.into(),
                name: idx.into(),
            },
            table: ObjectRef {
                source: src.id.clone(),
                catalog: src.catalog_alias.clone(),
                schema: schema.into(),
                name: tbl.into(),
            },
            protected: false,
        });
    }
    for (src, db, schema, sql) in [
        (
            &ora,
            "ORCL",
            "HR",
            "REINDEX INDEX ora_s.\"HR\".ora_orders_idx",
        ),
        (
            &mssql,
            "master",
            "dbo",
            "REINDEX INDEX ms_s.dbo.ms_orders_idx",
        ),
        (
            &dm,
            "DAMENG",
            "DM",
            "REINDEX INDEX dm_s.\"DM\".dm_orders_idx",
        ),
    ] {
        let analyzed = reindex_analyzer
            .analyze(sql)
            .unwrap_or_else(|e| panic!("{sql}: {e:?}"));
        let plan = analyzed
            .ddl_intent
            .unwrap()
            .into_guarded_plan(src, db.into(), schema.into(), "orders".into())
            .unwrap()
            .unwrap();
        assert_eq!(plan.action, "reindex");
    }

    // Lossless ALTER COLUMN TYPE widening rules
    let col = |ty: &str, length: i32, precision: i32, scale: i32| {
        modorch_fedengine_contract::DdlColumnSpec {
            name: "c".into(),
            type_name: ty.into(),
            length,
            precision,
            scale,
            not_null: false,
            primary_key: false,
            unique: false,
            identity: false,
            precision_omitted: false,
            default_kind: None,
            default_value: None,
        }
    };
    assert!(is_lossless_type_widening(
        DataSourceKind::Postgres,
        &col("smallint", 0, 0, 0),
        &col("integer", 0, 0, 0)
    ));
    assert!(is_lossless_type_widening(
        DataSourceKind::Postgres,
        &col("varchar", 16, 0, 0),
        &col("text", 0, 0, 0)
    ));
    assert!(!is_lossless_type_widening(
        DataSourceKind::Mysql,
        &col("varchar", 16, 0, 0),
        &col("text", 0, 0, 0)
    ));
    assert!(!is_lossless_type_widening(
        DataSourceKind::Postgres,
        &col("integer", 0, 0, 0),
        &col("smallint", 0, 0, 0)
    ));
    assert!(is_lossless_type_widening(
        DataSourceKind::Db2,
        &col("varchar", 16, 0, 0),
        &col("varchar", 64, 0, 0)
    ));
    assert!(!is_lossless_type_widening(
        DataSourceKind::Db2,
        &col("integer", 0, 0, 0),
        &col("bigint", 0, 0, 0)
    ));
    assert!(!is_lossless_type_widening(
        DataSourceKind::Hana,
        &col("timestamp", 0, 0, 0),
        &col("timestamp", 0, 6, 0)
    ));
    assert!(is_lossless_type_widening(
        DataSourceKind::Postgres,
        &col("timestamp", 0, 0, 0),
        &col("timestamp", 0, 6, 0)
    ));
    // Target widening gate in into_guarded_plan
    assert!(
        a.analyze("ALTER TABLE db2_s.\"DB2INST1\".t ALTER COLUMN c TYPE BIGINT")
            .unwrap()
            .ddl_intent
            .unwrap()
            .into_guarded_plan(&db2, "TESTDB".into(), "DB2INST1".into(), String::new())
            .is_err()
    );
    assert!(
        a.analyze("ALTER TABLE hana_s.\"APP\".t ALTER COLUMN c TYPE TIMESTAMP(6)")
            .unwrap()
            .ddl_intent
            .unwrap()
            .into_guarded_plan(&hana, "HDB".into(), "APP".into(), String::new())
            .is_err()
    );

    // Oracle DML scalar cast translation keeping TO_DATE/TO_TIMESTAMP/TO_TIMESTAMP_TZ
    let ora_ins = a
        .analyze(
            "INSERT INTO ora_s.\"HR\".events (id, cnt, f4, f8, dt, ts, tstz, lit) \
             VALUES ($1, $2, $3, $4, $5, $6, $7, 42::INTEGER)",
        )
        .unwrap();
    let (compact_ora, _) = compact_parameters(&ora_ins.sql).unwrap();
    let ora_mp = build_guarded_mutation_plan(
        &compact_ora,
        &ora,
        ora_ins.primary.as_ref().unwrap(),
        None,
        &[
            PgType::Int8,
            PgType::Int4,
            PgType::Float4,
            PgType::Float8,
            PgType::Date,
            PgType::Timestamp,
            PgType::Timestamptz,
        ],
    )
    .unwrap()
    .unwrap();
    assert!(
        ora_mp.native_sql.contains("CAST(? AS NUMBER(19,0))"),
        "{}",
        ora_mp.native_sql
    );
    assert!(
        ora_mp.native_sql.contains("CAST(? AS NUMBER(10,0))"),
        "{}",
        ora_mp.native_sql
    );
    assert!(
        ora_mp.native_sql.contains("CAST(? AS BINARY_FLOAT)"),
        "{}",
        ora_mp.native_sql
    );
    assert!(
        ora_mp.native_sql.contains("CAST(? AS BINARY_DOUBLE)"),
        "{}",
        ora_mp.native_sql
    );
    assert!(
        ora_mp.native_sql.contains("TO_DATE(?, 'YYYY-MM-DD')"),
        "{}",
        ora_mp.native_sql
    );
    assert!(
        ora_mp
            .native_sql
            .contains("TO_TIMESTAMP(?, 'YYYY-MM-DD HH24:MI:SS.FF6')"),
        "{}",
        ora_mp.native_sql
    );
    assert!(
        ora_mp
            .native_sql
            .contains("TO_TIMESTAMP_TZ(?, 'YYYY-MM-DD HH24:MI:SS.FF6TZH:TZM')"),
        "{}",
        ora_mp.native_sql
    );
    assert!(
        ora_mp.native_sql.contains("CAST(42 AS NUMBER(10,0))"),
        "{}",
        ora_mp.native_sql
    );

    // MySQL TIME parameter wrapper
    let my_time = a
        .analyze("INSERT INTO my_s.app.events (at_t) VALUES ($1)")
        .unwrap();
    let my_mp = build_guarded_mutation_plan(
        &compact_parameters(&my_time.sql).unwrap().0,
        &my,
        my_time.primary.as_ref().unwrap(),
        None,
        &[PgType::Time],
    )
    .unwrap()
    .unwrap();
    assert!(
        my_mp
            .native_sql
            .contains("CAST(CAST(? AS CHAR) AS TIME(6))"),
        "{}",
        my_mp.native_sql
    );

    // KingbaseES pg_catalog.date casts and empty/non-ASCII text literal collection
    let kb_ins = a
        .analyze(
            "INSERT INTO kb_s.public.events (dt, note, raw_dt) VALUES ($1, '', '2026-01-01'::DATE)",
        )
        .unwrap();
    let kb_mp = build_guarded_mutation_plan(
        &compact_parameters(&kb_ins.sql).unwrap().0,
        &kb,
        kb_ins.primary.as_ref().unwrap(),
        None,
        &[PgType::Date],
    )
    .unwrap()
    .unwrap();
    assert!(
        kb_mp.native_sql.contains("CAST($1 AS pg_catalog.date)"),
        "{}",
        kb_mp.native_sql
    );
    assert!(
        kb_mp.native_sql.contains("pg_catalog.date"),
        "{}",
        kb_mp.native_sql
    );
    assert!(kb_mp.text_literals.contains(&String::new()));
    assert!(validate_kingbase_text_literals("INSERT INTO t VALUES ('ok')", true, true).is_ok());
    assert!(validate_kingbase_text_literals("INSERT INTO t VALUES ('')", false, true).is_err());
    assert!(validate_kingbase_text_literals("INSERT INTO t VALUES ('中文')", true, false).is_err());
}

#[test]
fn at_time_zone_and_timezone_fn_and_timetz_casts_rewrite_cleanly() {
    let a = analyzer();
    let res1 = a
        .analyze("SELECT '2026-06-15 00:00:00+00'::TIMESTAMPTZ AT TIME ZONE '+08:00'")
        .unwrap();
    assert!(
        res1.sql.contains("AT TIME ZONE 'Etc/GMT-8'"),
        "{}",
        res1.sql
    );

    let res2 = a
        .analyze("SELECT pg_catalog.timezone('UTC+8', '2026-06-15 00:00:00+00'::TIMESTAMPTZ)")
        .unwrap();
    assert!(res2.sql.contains("timezone('Etc/GMT+8'"), "{}", res2.sql);
    assert!(!res2.sql.contains("pg_catalog.timezone"), "{}", res2.sql);

    let res3 = a
        .analyze("SELECT '2026-06-15 00:00:00+00'::TIMESTAMPTZ AT TIME ZONE INTERVAL '+08:00'")
        .unwrap();
    assert!(
        res3.sql.contains("AT TIME ZONE 'Etc/GMT-8'"),
        "{}",
        res3.sql
    );

    let res4 = a
        .analyze("SELECT '12:34:56+08:00'::TIMETZ, '12:34:56+08:00'::pg_catalog.timetz")
        .unwrap();
    assert!(res4.sql.contains("TIMETZ"), "{}", res4.sql);
    assert!(!res4.sql.contains("pg_catalog.timetz"), "{}", res4.sql);

    assert_eq!(
        a.analyze("SELECT '2026-06-15 00:00:00+00'::TIMESTAMPTZ AT TIME ZONE '+05:30'")
            .unwrap_err()
            .sqlstate,
        "0A000"
    );
    assert_eq!(
        a.analyze("SELECT timezone(INTERVAL '1 day', '2026-06-15 00:00:00+00'::TIMESTAMPTZ)")
            .unwrap_err()
            .sqlstate,
        "22023"
    );
}

#[test]
fn absorbs_char_identity_desc_index_extended_check_fk_actions_and_decimal_defaults() {
    let make_src =
        |id: &str, kind: DataSourceKind, alias: &str, schema: &str| DataSourceDefinition {
            id: DataSourceId(id.into()),
            kind,
            catalog_alias: alias.into(),
            namespace: None,
            secret_ref: "unused".into(),
            organization: None,
            default_schema: schema.into(),
            read_only: false,
            ddl_enabled: true,
            allowed_schemas: vec![schema.into()],
            enabled: true,
        };
    let pg_src = make_src("pg_src", DataSourceKind::Postgres, "pg_src", "public");
    let gp_src = make_src("gp_src", DataSourceKind::Greenplum, "gp_src", "public");
    let my_src = make_src("my_s", DataSourceKind::Mysql, "my_s", "app");
    let ora_src = make_src("ora_s", DataSourceKind::Oracle, "ora_s", "app");
    let sql_src = make_src("sql_s", DataSourceKind::Sqlserver, "sql_s", "dbo");
    let db2_src = make_src("db2_s", DataSourceKind::Db2, "db2_s", "app");
    let hana_src = make_src("hana_s", DataSourceKind::Hana, "hana_s", "app");
    let a = Analyzer {
        namespace: None,
        sources: vec![
            pg_src.clone(),
            gp_src.clone(),
            my_src.clone(),
            ora_src.clone(),
            sql_src.clone(),
            db2_src.clone(),
            hana_src.clone(),
        ],
        indexes: vec![],
    };
    let pg_src = &pg_src;
    let gp_src = &gp_src;
    let my_src = &my_src;
    let ora_src = &ora_src;
    let sql_src = &sql_src;
    let db2_src = &db2_src;

    // 1. CHAR(n), IDENTITY, decimal default, extended CHECK tree, and FK actions
    let ct = a
        .analyze(
            "CREATE TABLE pg_src.public.orders (
                id BIGINT GENERATED BY DEFAULT AS IDENTITY PRIMARY KEY,
                code CHAR(8) NOT NULL DEFAULT 'A',
                rate NUMERIC(10,2) DEFAULT -12.34,
                user_id BIGINT REFERENCES pg_src.public.users(id) ON DELETE CASCADE ON UPDATE NO ACTION,
                CONSTRAINT chk_mix CHECK ((id BETWEEN 1 AND 100 OR id IN (1000, 1001.5)) AND code <> '')
            )",
        )
        .unwrap();
    let pg_plan = ct
        .ddl_intent
        .unwrap()
        .into_guarded_plan(pg_src, "db".into(), "public".into(), "owner".into())
        .unwrap()
        .unwrap();
    assert_eq!(pg_plan.contract_version, 6);
    assert!(pg_plan.columns[0].identity);
    assert_eq!(pg_plan.columns[1].type_name, "char");
    assert_eq!(pg_plan.columns[1].length, 8);
    assert_eq!(pg_plan.columns[2].default_kind.as_deref(), Some("decimal"));
    assert_eq!(pg_plan.columns[2].default_value.as_deref(), Some("-12.34"));
    assert_eq!(pg_plan.constraints[0].on_delete, "cascade");
    assert_eq!(pg_plan.constraints[0].on_update, "");
    assert!(!pg_plan.constraints[1].check_nodes.is_empty());
    assert_eq!(pg_plan.constraints[1].check_nodes[0].kind, "and");

    // 2. DESC index -> v6 with key_orders
    let idx = a
        .analyze("CREATE INDEX idx_orders_rate_desc ON pg_src.public.orders (rate DESC, id ASC)")
        .unwrap();
    let idx_plan = idx
        .ddl_intent
        .unwrap()
        .into_guarded_plan(pg_src, "db".into(), "public".into(), "owner".into())
        .unwrap()
        .unwrap();
    assert_eq!(idx_plan.contract_version, 6);
    assert_eq!(idx_plan.key_orders, vec!["desc", "asc"]);

    // 3. Dialect guards: HANA NUMERIC(38), HANA bare TIME -> 0, DB2 FK UPDATE CASCADE rejected, SQL Server RESTRICT rejected, Oracle empty string CHECK rejected, GP disjoint PK/UNIQUE rejected, MySQL IDENTITY non-sole PK rejected
    let hana_ct = a
        .analyze("CREATE TABLE hana_s.app.metrics (v NUMERIC(38,2), t TIME)")
        .unwrap();
    let hana_plan = hana_ct
        .ddl_intent
        .unwrap()
        .into_guarded_plan(&hana_src, "db".into(), "app".into(), "owner".into())
        .unwrap()
        .unwrap();
    assert_eq!(hana_plan.columns[0].precision, 38);
    assert_eq!(hana_plan.columns[1].precision, 0);

    let fk_upd = a
        .analyze("ALTER TABLE db2_s.app.orders ADD CONSTRAINT fk_u FOREIGN KEY (uid) REFERENCES db2_s.app.users(id) ON UPDATE CASCADE")
        .unwrap();
    assert!(
        fk_upd
            .ddl_intent
            .unwrap()
            .into_guarded_plan(db2_src, "db".into(), "app".into(), "o".into())
            .is_err()
    );

    let fk_res = a
        .analyze("ALTER TABLE sql_s.dbo.orders ADD CONSTRAINT fk_r FOREIGN KEY (uid) REFERENCES sql_s.dbo.users(id) ON DELETE RESTRICT")
        .unwrap();
    assert!(
        fk_res
            .ddl_intent
            .unwrap()
            .into_guarded_plan(sql_src, "db".into(), "dbo".into(), "o".into())
            .is_err()
    );

    let ora_chk = a
        .analyze("CREATE TABLE ora_s.app.t (c VARCHAR(10), CHECK (c <> ''))")
        .unwrap();
    assert!(
        ora_chk
            .ddl_intent
            .unwrap()
            .into_guarded_plan(ora_src, "db".into(), "app".into(), "o".into())
            .is_err()
    );

    let gp_disjoint = a
        .analyze("CREATE TABLE gp_src.public.t (a INT PRIMARY KEY, b INT UNIQUE)")
        .unwrap();
    assert!(
        gp_disjoint
            .ddl_intent
            .unwrap()
            .into_guarded_plan(gp_src, "db".into(), "public".into(), "o".into())
            .is_err()
    );

    let my_id_bad = a
        .analyze("CREATE TABLE my_s.app.t (a INT GENERATED BY DEFAULT AS IDENTITY, b INT, PRIMARY KEY (a, b))")
        .unwrap();
    assert!(
        my_id_bad
            .ddl_intent
            .unwrap()
            .into_guarded_plan(my_src, "db".into(), "app".into(), "o".into())
            .is_err()
    );

    // 4. pg_catalog.date_trunc unqualifies to date_trunc, blocks MySQL pushdown & pg_catalog.money returns 0A000
    let trunc = a
        .analyze("SELECT pg_catalog.date_trunc('day', my_s.app.events.ts) FROM my_s.app.events")
        .unwrap();
    assert!(!trunc.sql.contains("mysql_query("), "{}", trunc.sql);
    assert!(
        !trunc.sql.contains("pg_catalog.date_trunc"),
        "{}",
        trunc.sql
    );
    assert!(trunc.sql.contains("date_trunc("), "{}", trunc.sql);
    assert_eq!(
        a.analyze("SELECT 1::pg_catalog.money")
            .unwrap_err()
            .sqlstate,
        "0A000"
    );

    // 5. 5-clause chained AND flattens to depth 2; genuine depth-5 nested CHECK fails; GP CREATE TABLE FK fails early
    let chk_5and = a
        .analyze(
            "CREATE TABLE pg_src.public.t_5and (
                a INT, b INT, c INT, d INT, e INT,
                CONSTRAINT chk_5 PRIMARY KEY (a),
                CONSTRAINT chk_chain CHECK (a = 1 AND b = 2 AND c = 3 AND d = 4 AND e = 5)
            )",
        )
        .unwrap()
        .ddl_intent
        .unwrap()
        .into_guarded_plan(pg_src, "db".into(), "public".into(), "o".into())
        .unwrap()
        .unwrap();
    let chain = chk_5and
        .constraints
        .iter()
        .find(|c| c.name == "chk_chain")
        .unwrap();
    assert_eq!(chain.check_nodes[0].kind, "and");
    assert_eq!(chain.check_nodes[0].children, vec![1, 2, 3, 4, 5]);

    let chk_deep = a.analyze(
        "CREATE TABLE pg_src.public.t_deep (
                a INT,
                CHECK ((((a = 1 AND a = 2) OR a = 3) AND a = 4) OR a = 5)
            )",
    );
    assert!(chk_deep.is_err());

    let gp_fk = a
        .analyze(
            "CREATE TABLE gp_src.public.t_fk (
                id INT PRIMARY KEY,
                pid INT REFERENCES gp_src.public.p(id)
            )",
        )
        .unwrap();
    assert_eq!(
        gp_fk
            .ddl_intent
            .unwrap()
            .into_guarded_plan(gp_src, "db".into(), "public".into(), "o".into())
            .unwrap_err()
            .sqlstate,
        "0A000"
    );
}

#[test]
fn explain_select_only_accepts_queries_and_rejects_dml_ddl_describe() {
    let a = analyzer();
    for sql in [
        "EXPLAIN SELECT * FROM pg_crm.public.t",
        "EXPLAIN (ANALYZE, FORMAT JSON) SELECT * FROM pg_crm.public.t",
        "EXPLAIN ANALYZE SELECT i FROM pg_crm.public.t WHERE i > 1",
    ] {
        let out = a.analyze(sql).expect(sql);
        assert_eq!(out.kind, Kind::Query, "{sql}");
        assert_eq!(out.command, "EXPLAIN", "{sql}");
        assert!(!out.sql.is_empty(), "{sql}");
    }
    for bad in [
        "EXPLAIN INSERT INTO pg_crm.public.t VALUES (1)",
        "EXPLAIN UPDATE pg_crm.public.t SET i = 2",
        "EXPLAIN DELETE FROM pg_crm.public.t",
        "EXPLAIN CREATE TABLE pg_crm.public.x (i INT)",
        "DESCRIBE pg_crm.public.t",
        "DESC pg_crm.public.t",
        "EXPLAIN (COSTS) SELECT 1",
    ] {
        assert!(a.analyze(bad).is_err(), "must reject {bad}");
    }
}

#[test]
fn context_sensitive_parameter_inference_resolves_tables_ctes_and_rejects_conflicts() {
    use std::collections::BTreeMap;

    let users = vec![
        ("id".into(), PgType::Int4),
        ("amount".into(), PgType::Numeric),
        ("name".into(), PgType::Text),
        ("active".into(), PgType::Bool),
        ("created_at".into(), PgType::Timestamp),
    ];

    let mut tables = BTreeMap::new();
    tables.insert(r#""pg_crm"."public"."users""#.into(), users);

    let sql = r#"
        WITH recent AS (SELECT u.id, u.amount FROM "pg_crm"."public"."users" u WHERE u.active IS TRUE)
        SELECT r.id, COALESCE(r.amount, $1)
        FROM recent r
        JOIN "pg_crm"."public"."users" u2 ON u2.id = r.id
        WHERE r.id = $2
          AND u2.name LIKE $3
          AND r.id BETWEEN $4 AND $5
          AND r.id IN ($6, 10)
          AND u2.active = ANY(ARRAY[$7])
        LIMIT $8 OFFSET $9
    "#;
    let existing = vec![None; 9];
    let out = infer_parameter_types(sql, &existing, &tables).unwrap();
    assert_eq!(
        out,
        vec![
            Some(PgType::Numeric),
            Some(PgType::Int4),
            Some(PgType::Text),
            Some(PgType::Int4),
            Some(PgType::Int4),
            Some(PgType::Int4),
            Some(PgType::Bool),
            Some(PgType::Int8),
            Some(PgType::Int8),
        ]
    );

    let conflict_sql = r#"SELECT id FROM "pg_crm"."public"."users" WHERE id = $1 AND name = $1"#;
    let err = infer_parameter_types(conflict_sql, &[None], &tables).unwrap_err();
    assert_eq!(err.sqlstate, "42P18");

    let indeterminate_sql = "SELECT $1";
    let unknown = infer_parameter_types(indeterminate_sql, &[None], &tables).unwrap();
    assert_eq!(unknown, vec![None]);
}

#[test]
fn review_regression_pushdown_generate_series_explain_and_param_edge_cases() {
    use modorch_fedengine_ddl::parameter_hints;
    use std::collections::BTreeMap;

    let a = analyzer();
    let cfg = configuration();

    // Critical #1 & High #8: MySQL pushdown backslash escaping & unsupported clauses stay local.
    for local_sql in [
        r#"SELECT name FROM mysql_erp.erp.t WHERE name = 'a\' OR 1=1--'"#,
        "SELECT name FROM mysql_erp.erp.t WHERE name LIKE 'a%'",
        "SELECT name FROM mysql_erp.erp.t WHERE name SIMILAR TO 'a%'",
        "SELECT substring(name from 1 for 2) FROM mysql_erp.erp.t",
        "SELECT trim(name) FROM mysql_erp.erp.t",
        "SELECT overlay(name placing 'x' from 1 for 1) FROM mysql_erp.erp.t",
        "SELECT i FROM mysql_erp.erp.t FETCH FIRST 5 ROWS ONLY",
        "SELECT i FROM mysql_erp.erp.t OFFSET 2",
        "SELECT i FROM mysql_erp.erp.t GROUP BY ALL",
    ] {
        let analyzed = a.analyze(local_sql).unwrap();
        let rewritten =
            rewrite_pushdown(&analyzed.sql, &analyzed.sources, &cfg.datasources).unwrap();
        assert!(
            !rewritten.contains("mysql_query"),
            "expected local fallback for {local_sql}, got {rewritten}"
        );
    }

    // FQE 9.00.00.00 temporal pushdown pushes EXTRACT(YEAR FROM ts) to MySQL.
    let extract_analyzed = a
        .analyze("SELECT extract(year from ts) FROM mysql_erp.erp.t")
        .unwrap();
    let extract_rewritten = rewrite_pushdown(
        &extract_analyzed.sql,
        &extract_analyzed.sources,
        &cfg.datasources,
    )
    .unwrap();
    assert!(
        extract_rewritten.contains("mysql_query")
            && extract_rewritten.contains("EXTRACT(YEAR FROM `ts`)"),
        "{extract_rewritten}"
    );

    // High #7: scalar generate_series bounded at 10_000, while FROM range(...) remains allowed.
    let too_many = a.analyze("SELECT generate_series(1, 20000)").unwrap_err();
    assert_eq!(too_many.sqlstate, "54000");
    assert!(a.analyze("SELECT * FROM range(1000000)").is_ok());

    // Explain PG fallback formats work.
    assert!(a.analyze("EXPLAIN (FORMAT YAML) SELECT 1").is_ok());

    // Medium #15: parameter_hints rejects conflicting explicit casts (42P18), allows bare + concrete numeric.
    let hint_conflict = parameter_hints("SELECT $1::int, $1::text").unwrap_err();
    assert_eq!(hint_conflict.sqlstate, "42P18");
    let hint_narrow = parameter_hints("SELECT $1::numeric, $1::numeric(10,2)").unwrap();
    assert_eq!(hint_narrow[0].as_deref(), Some("NUMERIC(10,2)"));

    // Medium #15: edge cases in infer_parameter_types.
    let mut tables = BTreeMap::new();
    tables.insert(
        r#""pg_crm"."public"."users""#.into(),
        vec![
            ("id".into(), PgType::Int4),
            ("name".into(), PgType::Text),
            ("score".into(), PgType::Float4),
            ("big".into(), PgType::Int8),
        ],
    );
    let out = infer_parameter_types(
        r#"
        SELECT u.*, COALESCE(u.id, $1) AS c
        FROM "pg_crm"."public"."users" u
        WHERE u.id = ANY(SELECT $2)
          AND (SELECT $3 FROM "pg_crm"."public"."users" LIMIT 1) IS NOT NULL
        ORDER BY c + $4
        LIMIT $5
        "#,
        &[None, None, None, None, None],
        &tables,
    )
    .unwrap();
    assert_eq!(out[0], Some(PgType::Int4));
    assert_eq!(out[1], Some(PgType::Int4));
    assert_eq!(out[3], Some(PgType::Int4));
    assert_eq!(out[4], Some(PgType::Int8));

    // LIMIT with numeric/float conflict rejects with 42P18.
    let limit_conflict = infer_parameter_types(
        r#"SELECT id FROM "pg_crm"."public"."users" WHERE score = $1 LIMIT $1"#,
        &[None],
        &tables,
    )
    .unwrap_err();
    assert_eq!(limit_conflict.sqlstate, "42P18");

    // UNION downward propagation + DISTINCT ON + FILTER.
    let union_out = infer_parameter_types(
        r#"SELECT DISTINCT ON ($1) id FROM "pg_crm"."public"."users" WHERE count(*) FILTER (WHERE name = $2) >= 0 UNION SELECT $3"#,
        &[Some(PgType::Int4), None, None],
        &tables,
    )
    .unwrap();
    assert_eq!(
        union_out,
        vec![Some(PgType::Int4), Some(PgType::Text), Some(PgType::Int4)]
    );
}

#[test]
fn mysql_family_pushdown_keeps_casts_arithmetic_regex_order_window_local() {
    let a = analyzer();
    let cfg = configuration();
    for local_sql in [
        "SELECT CAST(i AS BIGINT) FROM mysql_erp.erp.t",
        "SELECT i + 1 FROM mysql_erp.erp.t",
        "SELECT i FROM mysql_erp.erp.t ORDER BY i NULLS FIRST",
        "SELECT name FROM mysql_erp.erp.t WHERE name ~ '^a'",
        "SELECT name FROM mysql_erp.erp.t WHERE name ILIKE 'a%'",
        "SELECT i, row_number() OVER () FROM mysql_erp.erp.t",
        "SELECT i FROM mysql_erp.erp.t WHERE i IN (SELECT j FROM mysql_erp.erp.u)",
    ] {
        let analyzed = a.analyze(local_sql).unwrap();
        let rewritten =
            rewrite_pushdown(&analyzed.sql, &analyzed.sources, &cfg.datasources).unwrap();
        assert!(
            !rewritten.contains("mysql_query"),
            "expected local fallback for {local_sql}, got {rewritten}"
        );
    }

    // FQE 9.00.00.00 temporal pushdown pushes EXTRACT(YEAR FROM ts) to MySQL.
    let extract_analyzed = a
        .analyze("SELECT extract(year from ts) FROM mysql_erp.erp.t")
        .unwrap();
    let extract_rewritten = rewrite_pushdown(
        &extract_analyzed.sql,
        &extract_analyzed.sources,
        &cfg.datasources,
    )
    .unwrap();
    assert!(
        extract_rewritten.contains("mysql_query")
            && extract_rewritten.contains("EXTRACT(YEAR FROM `ts`)"),
        "{extract_rewritten}"
    );

    let pushable_sql =
        "SELECT i FROM mysql_erp.erp.t WHERE i = 1 AND EXISTS (SELECT 1 FROM mysql_erp.erp.u)";
    let analyzed = a.analyze(pushable_sql).unwrap();
    let rewritten = rewrite_pushdown(&analyzed.sql, &analyzed.sources, &cfg.datasources).unwrap();
    assert!(
        rewritten.contains("mysql_query"),
        "expected pushdown for {pushable_sql}, got {rewritten}"
    );
}

#[test]
fn case_insensitive_index_ownership_and_cast_capabilities() {
    let mut cfg = configuration();
    cfg.datasources.push(DataSourceDefinition {
        id: DataSourceId("ora_src".into()),
        kind: DataSourceKind::Oracle,
        catalog_alias: "ora_src".into(),
        namespace: None,
        secret_ref: "ENV".into(),
        organization: None,
        default_schema: "HR".into(),
        read_only: false,
        ddl_enabled: true,
        allowed_schemas: vec!["HR".into()],
        enabled: true,
    });
    let mut analyzer = Analyzer {
        namespace: None,
        sources: cfg.datasources.clone(),
        indexes: vec![
            IndexOwner {
                index: ObjectRef {
                    source: DataSourceId("pg_crm".into()),
                    catalog: "pg_crm".into(),
                    schema: "public".into(),
                    name: "Idx_Mixed".into(),
                },
                table: ObjectRef {
                    source: DataSourceId("pg_crm".into()),
                    catalog: "pg_crm".into(),
                    schema: "public".into(),
                    name: "orders".into(),
                },
                protected: false,
            },
            IndexOwner {
                index: ObjectRef {
                    source: DataSourceId("ora_src".into()),
                    catalog: "ora_src".into(),
                    schema: "HR".into(),
                    name: "IDX_EMP".into(),
                },
                table: ObjectRef {
                    source: DataSourceId("ora_src".into()),
                    catalog: "ora_src".into(),
                    schema: "HR".into(),
                    name: "EMPLOYEES".into(),
                },
                protected: false,
            },
        ],
    };
    // Oracle allows case-insensitive DROP INDEX / ALTER INDEX / REINDEX.
    assert!(analyzer.analyze("DROP INDEX ora_src.hr.idx_emp").is_ok());
    assert!(
        analyzer
            .analyze("ALTER INDEX ora_src.hr.idx_emp RENAME TO idx_emp_new")
            .is_ok()
    );
    assert!(analyzer.analyze("REINDEX INDEX ora_src.hr.idx_emp").is_ok());
    // PostgreSQL remains case-sensitive for mixed-case index names.
    assert!(
        analyzer
            .analyze("DROP INDEX pg_crm.public.idx_mixed")
            .is_err()
    );

    // Local PG cast capabilities reject pg_catalog.numeric(40,2) & unqualified oid/regclass with 0A000.
    analyzer.indexes.clear();
    assert_eq!(
        analyzer
            .analyze("SELECT CAST(1 AS pg_catalog.numeric(40, 2))")
            .unwrap_err()
            .sqlstate,
        "0A000"
    );
    assert_eq!(
        analyzer
            .analyze("SELECT CAST(1 AS pg_catalog.int4(5))")
            .unwrap_err()
            .sqlstate,
        "0A000"
    );
    assert_eq!(
        analyzer.analyze("SELECT 1::oid").unwrap_err().sqlstate,
        "0A000"
    );
    assert!(
        analyzer
            .analyze("SELECT CAST('abc' AS pg_catalog.varchar(10))")
            .is_ok()
    );
}
