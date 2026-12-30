use crate::{
    error::engine_error,
    guarded_crud::{decode_source_error, normalized_mutation_source_state},
    worker::{Metadata, WorkerOutput, send_chunk},
};
use duckdb::{Connection, params, params_from_iter};
use modorch_fedengine_contract::*;
use modorch_fedengine_core::*;
use modorch_fedengine_datasource::DataSourceRegistry;
use std::sync::atomic::Ordering;

pub(super) fn ddl_product(kind: DataSourceKind) -> Option<&'static str> {
    match kind {
        DataSourceKind::Postgres => Some("postgres"),
        DataSourceKind::Greenplum => Some("greenplum"),
        DataSourceKind::Kingbasees => Some("kingbasees"),
        DataSourceKind::Mysql | DataSourceKind::Mariadb => Some("mysql"),
        DataSourceKind::Oracle => Some("oracle"),
        DataSourceKind::Sqlserver => Some("sqlserver"),
        DataSourceKind::Dameng => Some("dameng"),
        DataSourceKind::Db2 => Some("db2"),
        DataSourceKind::Hana => Some("hana"),
        DataSourceKind::Starrocks => None,
    }
}

pub(super) fn resolve_remote_database(conn: &Connection, plan: &GuardedDdlPlan) -> String {
    let query = match plan.kind {
        DataSourceKind::Postgres | DataSourceKind::Greenplum | DataSourceKind::Kingbasees => {
            Some(format!(
                "SELECT current_database FROM postgres_query({}, 'SELECT current_database() AS current_database')",
                quote_literal(&plan.catalog)
            ))
        }
        DataSourceKind::Mysql | DataSourceKind::Mariadb => Some(format!(
            "SELECT db FROM mysql_query({}, 'SELECT DATABASE() AS db')",
            quote_literal(&plan.catalog)
        )),
        DataSourceKind::Sqlserver => Some(format!(
            "SELECT db FROM sqlserver_query({}, 'SELECT DB_NAME() AS db')",
            quote_literal(&plan.catalog)
        )),
        DataSourceKind::Oracle => Some(format!(
            "SELECT db FROM oracle_query({}, 'SELECT SYS_CONTEXT(''USERENV'',''DB_NAME'') AS db FROM DUAL')",
            quote_literal(&plan.catalog)
        )),
        DataSourceKind::Db2 => Some(format!(
            "SELECT db FROM odbc_query({}, 'SELECT CURRENT SERVER AS db FROM SYSIBM.SYSDUMMY1')",
            quote_literal(&plan.catalog)
        )),
        DataSourceKind::Dameng => Some(format!(
            "SELECT db FROM odbc_query({}, 'SELECT NAME AS db FROM V$DATABASE')",
            quote_literal(&plan.catalog)
        )),
        DataSourceKind::Hana => Some(format!(
            "SELECT db FROM odbc_query({}, 'SELECT DATABASE_NAME AS db FROM M_DATABASE')",
            quote_literal(&plan.catalog)
        )),
        _ => None,
    };
    if let Some(q) = query
        && let Ok(db) = conn.query_row(&q, [], |row| row.get::<_, String>(0))
    {
        let trimmed = db.trim();
        if !trimmed.is_empty() {
            return trimmed.to_string();
        }
    }
    if !plan.database.is_empty() {
        plan.database.clone()
    } else if plan.kind.is_mysql_family() {
        plan.schema.clone()
    } else {
        String::new()
    }
}

pub(super) fn build_guarded_ddl_sql(
    plan: &GuardedDdlPlan,
    diagnostics: bool,
) -> (String, Vec<duckdb::types::Value>) {
    let product = ddl_product(plan.kind).unwrap_or("postgres");
    let mut args: Vec<duckdb::types::Value> = vec![
        duckdb::types::Value::Text(plan.catalog.clone()),
        duckdb::types::Value::Text(plan.database.clone()),
        duckdb::types::Value::Text(plan.schema.clone()),
        duckdb::types::Value::Text(uuid::Uuid::new_v4().to_string()),
        duckdb::types::Value::Text(plan.action.clone()),
        duckdb::types::Value::Text(plan.table_name.clone()),
        duckdb::types::Value::Text(plan.index_name.clone()),
        duckdb::types::Value::Text(plan.owner.clone()),
    ];
    let mut extra = String::new();
    let v = plan.contract_version;
    if v >= 3 {
        args.push(duckdb::types::Value::Text(plan.new_name.clone()));
        args.push(duckdb::types::Value::Text(plan.column_name.clone()));
        extra.push_str("new_name := CAST(? AS VARCHAR), column_name := CAST(? AS VARCHAR), ");
    }
    let mut push_param = |val: duckdb::types::Value, ty: &str| -> String {
        args.push(val);
        format!("CAST(? AS {ty})")
    };
    if v == 4 {
        let c = plan.constraint.as_ref();
        let fields: [(&str, String); 10] = [
            ("default_kind", plan.default_kind.clone()),
            ("default_value", plan.default_value.clone()),
            (
                "constraint_name",
                c.map(|v| v.name.clone())
                    .unwrap_or_else(|| plan.constraint_name.clone()),
            ),
            (
                "constraint_kind",
                c.map(|v| v.kind.clone()).unwrap_or_default(),
            ),
            (
                "check_column",
                c.map(|v| v.check_column.clone()).unwrap_or_default(),
            ),
            (
                "check_operator",
                c.map(|v| v.check_operator.clone()).unwrap_or_default(),
            ),
            (
                "check_value",
                c.map(|v| v.check_value.clone()).unwrap_or_default(),
            ),
            (
                "reference_schema",
                c.map(|v| v.reference_schema.clone()).unwrap_or_default(),
            ),
            (
                "reference_table",
                c.map(|v| v.reference_table.clone()).unwrap_or_default(),
            ),
            ("identity_mode", plan.identity_mode.clone()),
        ];
        for (name, val) in fields {
            let expr = push_param(duckdb::types::Value::Text(val), "VARCHAR");
            extra.push_str(&format!("{name} := {expr}, "));
        }
        let ckeys = c.map(|v| v.columns.as_slice()).unwrap_or(&[]);
        let rkeys = c.map(|v| v.reference_columns.as_slice()).unwrap_or(&[]);
        for (name, list) in [("constraint_keys", ckeys), ("reference_keys", rkeys)] {
            let items = list
                .iter()
                .map(|s| push_param(duckdb::types::Value::Text(s.clone()), "VARCHAR"))
                .collect::<Vec<_>>()
                .join(", ");
            extra.push_str(&format!("{name} := CAST([{items}] AS VARCHAR[]), "));
        }
    }
    if v == 6 {
        let q = push_param(
            duckdb::types::Value::Text(plan.query_sql.clone().unwrap_or_default()),
            "VARCHAR",
        );
        extra.push_str(&format!("query_sql := {q}, "));
        let effective_constraints: Vec<&DdlConstraintSpec> = if !plan.constraints.is_empty() {
            plan.constraints.iter().collect()
        } else {
            plan.constraint.iter().collect()
        };
        let check_node_ty = "STRUCT(kind VARCHAR, column_name VARCHAR, op VARCHAR, value_kind VARCHAR, \"values\" VARCHAR[], children INTEGER[])";
        let constraints = effective_constraints
            .iter()
            .map(|c| {
                let name = push_param(duckdb::types::Value::Text(c.name.clone()), "VARCHAR");
                let kind = push_param(duckdb::types::Value::Text(c.kind.clone()), "VARCHAR");
                let cols = c
                    .columns
                    .iter()
                    .map(|col| push_param(duckdb::types::Value::Text(col.clone()), "VARCHAR"))
                    .collect::<Vec<_>>()
                    .join(", ");
                let rs = push_param(
                    duckdb::types::Value::Text(c.reference_schema.clone()),
                    "VARCHAR",
                );
                let rt = push_param(
                    duckdb::types::Value::Text(c.reference_table.clone()),
                    "VARCHAR",
                );
                let rcols = c
                    .reference_columns
                    .iter()
                    .map(|col| push_param(duckdb::types::Value::Text(col.clone()), "VARCHAR"))
                    .collect::<Vec<_>>()
                    .join(", ");
                let cc = push_param(
                    duckdb::types::Value::Text(c.check_column.clone()),
                    "VARCHAR",
                );
                let co = push_param(
                    duckdb::types::Value::Text(c.check_operator.clone()),
                    "VARCHAR",
                );
                let cv = push_param(
                    duckdb::types::Value::Text(c.check_value.clone()),
                    "VARCHAR",
                );
                let od = push_param(
                    duckdb::types::Value::Text(c.on_delete.clone()),
                    "VARCHAR",
                );
                let ou = push_param(
                    duckdb::types::Value::Text(c.on_update.clone()),
                    "VARCHAR",
                );
                let cnodes = c
                    .check_nodes
                    .iter()
                    .map(|node| {
                        let nk = push_param(duckdb::types::Value::Text(node.kind.clone()), "VARCHAR");
                        let ncn = push_param(
                            duckdb::types::Value::Text(node.column_name.clone()),
                            "VARCHAR",
                        );
                        let nop = push_param(duckdb::types::Value::Text(node.op.clone()), "VARCHAR");
                        let nvk = push_param(
                            duckdb::types::Value::Text(node.value_kind.clone()),
                            "VARCHAR",
                        );
                        let nvals = node
                            .values
                            .iter()
                            .map(|val| push_param(duckdb::types::Value::Text(val.clone()), "VARCHAR"))
                            .collect::<Vec<_>>()
                            .join(", ");
                        let nch = node
                            .children
                            .iter()
                            .map(|idx| push_param(duckdb::types::Value::Int(*idx), "INTEGER"))
                            .collect::<Vec<_>>()
                            .join(", ");
                        format!(
                            "struct_pack(kind := {nk}, column_name := {ncn}, op := {nop}, value_kind := {nvk}, \"values\" := CAST([{nvals}] AS VARCHAR[]), children := CAST([{nch}] AS INTEGER[]))"
                        )
                    })
                    .collect::<Vec<_>>()
                    .join(", ");
                format!(
                    "struct_pack(name := {name}, kind := {kind}, columns := CAST([{cols}] AS VARCHAR[]), reference_schema := {rs}, reference_table := {rt}, reference_columns := CAST([{rcols}] AS VARCHAR[]), check_column := {cc}, check_operator := {co}, check_value := {cv}, on_delete := {od}, on_update := {ou}, check_nodes := CAST([{cnodes}] AS {check_node_ty}[]))"
                )
            })
            .collect::<Vec<_>>()
            .join(", ");
        extra.push_str(&format!(
            "constraints := CAST([{constraints}] AS STRUCT(name VARCHAR, kind VARCHAR, columns VARCHAR[], reference_schema VARCHAR, reference_table VARCHAR, reference_columns VARCHAR[], check_column VARCHAR, check_operator VARCHAR, check_value VARCHAR, on_delete VARCHAR, on_update VARCHAR, check_nodes {check_node_ty}[])[]), "
        ));
    }
    let columns = plan
        .columns
        .iter()
        .map(|col| {
            let n = push_param(duckdb::types::Value::Text(col.name.clone()), "VARCHAR");
            let t = push_param(duckdb::types::Value::Text(col.type_name.clone()), "VARCHAR");
            let l = push_param(duckdb::types::Value::Int(col.length), "INTEGER");
            if v == 6 {
                let p = push_param(duckdb::types::Value::Int(col.precision), "INTEGER");
                let s = push_param(duckdb::types::Value::Int(col.scale), "INTEGER");
                let nn = push_param(duckdb::types::Value::Boolean(col.not_null), "BOOLEAN");
                let dk = push_param(
                    duckdb::types::Value::Text(col.default_kind.clone().unwrap_or_default()),
                    "VARCHAR",
                );
                let dv = push_param(
                    duckdb::types::Value::Text(col.default_value.clone().unwrap_or_default()),
                    "VARCHAR",
                );
                let pk = push_param(duckdb::types::Value::Boolean(col.primary_key), "BOOLEAN");
                let uq = push_param(duckdb::types::Value::Boolean(col.unique), "BOOLEAN");
                let id = push_param(duckdb::types::Value::Boolean(col.identity), "BOOLEAN");
                format!(
                    "struct_pack(name := {n}, type := {t}, length := {l}, \"precision\" := {p}, scale := {s}, not_null := {nn}, default_kind := {dk}, default_value := {dv}, primary_key := {pk}, \"unique\" := {uq}, identity := {id})"
                )
            } else if v == 5 {
                let p = push_param(duckdb::types::Value::Int(col.precision), "INTEGER");
                let s = push_param(duckdb::types::Value::Int(col.scale), "INTEGER");
                format!(
                    "struct_pack(name := {n}, type := {t}, length := {l}, \"precision\" := {p}, scale := {s})"
                )
            } else {
                format!("struct_pack(name := {n}, type := {t}, length := {l})")
            }
        })
        .collect::<Vec<_>>()
        .join(", ");
    let keys = plan
        .keys
        .iter()
        .map(|k| push_param(duckdb::types::Value::Text(k.clone()), "VARCHAR"))
        .collect::<Vec<_>>()
        .join(", ");
    let tail_extra = if v == 6 {
        let orders = plan
            .key_orders
            .iter()
            .map(|o| push_param(duckdb::types::Value::Text(o.clone()), "VARCHAR"))
            .collect::<Vec<_>>()
            .join(", ");
        format!(", key_orders := CAST([{orders}] AS VARCHAR[])")
    } else {
        String::new()
    };
    let col_ty = if v == 6 {
        "STRUCT(name VARCHAR, type VARCHAR, length INTEGER, \"precision\" INTEGER, scale INTEGER, not_null BOOLEAN, default_kind VARCHAR, default_value VARCHAR, primary_key BOOLEAN, \"unique\" BOOLEAN, identity BOOLEAN)[]"
    } else if v == 5 {
        "STRUCT(name VARCHAR, type VARCHAR, length INTEGER, \"precision\" INTEGER, scale INTEGER)[]"
    } else {
        "STRUCT(name VARCHAR, type VARCHAR, length INTEGER)[]"
    };
    let diag_arg = if diagnostics {
        ", source_diagnostics := true"
    } else {
        ""
    };
    let cond_arg = if plan.conditional {
        ", conditional := true"
    } else {
        ""
    };
    let sql = format!(
        "SELECT * FROM system.main.{product}_guarded_ddl(CAST(? AS VARCHAR), CAST(? AS VARCHAR), CAST(? AS VARCHAR), CAST(? AS VARCHAR), struct_pack(\
         contract_version := CAST({v} AS INTEGER), target_contract := 'EXECUTION_NAME', \
         action := CAST(? AS VARCHAR), name := CAST(? AS VARCHAR), index_name := CAST(? AS VARCHAR), owner := CAST(? AS VARCHAR), \
         {extra}columns := CAST([{columns}] AS {col_ty}), keys := CAST([{keys}] AS VARCHAR[]){tail_extra}){diag_arg}{cond_arg})"
    );
    (sql, args)
}

fn record_ddl_start(conn: &Connection, operation_id: &str, plan: &GuardedDdlPlan) -> Result<()> {
    let now = chrono::Utc::now().to_rfc3339();
    let target = format!("{}.{}", plan.schema, plan.table_name);
    conn.execute(
        "INSERT INTO _fedengine.ddl_operations(operation_id, source_id, action, target, status, sqlstate, stage, warning_count, source_error, created_at, updated_at) VALUES (?, ?, ?, ?, 'PENDING', '', 'queued', 0, NULL, ?, ?)",
        params![operation_id, plan.source.0, plan.action, target, now, now],
    )
    .map_err(engine_error)?;
    Ok(())
}

fn record_ddl_finish(
    conn: &Connection,
    operation_id: &str,
    status: &str,
    sqlstate: &str,
    stage: &str,
    warning_count: i64,
    source_error: &str,
) {
    let now = chrono::Utc::now().to_rfc3339();
    let _ = conn.execute(
        "UPDATE _fedengine.ddl_operations SET status=?, sqlstate=?, stage=?, warning_count=?, source_error=?, updated_at=? WHERE operation_id=?",
        params![
            status,
            sqlstate,
            stage,
            warning_count,
            (!source_error.is_empty()).then_some(source_error),
            now,
            operation_id
        ],
    );
}

fn has_source_diagnostics(conn: &Connection, fn_name: &str) -> bool {
    conn.query_row(
        "SELECT count(*) > 0 FROM duckdb_functions() WHERE function_name = ? AND list_contains(parameters, 'source_diagnostics')",
        [fn_name],
        |row| row.get::<_, bool>(0),
    )
    .unwrap_or(false)
}

fn validate_capabilities_document(
    kind: DataSourceKind,
    expected_db: &str,
    state: &str,
    stage: &str,
    document: &str,
) -> Result<()> {
    if !state.is_empty() || document.is_empty() {
        if state == "0A000" && stage == "source_capability" {
            return Err(EngineError::new(
                "0A000",
                "source database does not support native DDL capabilities",
            ));
        }
        let code = crate::error::map_sqlstate(if state.is_empty() { "0A000" } else { state });
        return Err(EngineError::new(
            code,
            format!("DDL capabilities check failed at stage {stage}"),
        ));
    }
    let doc: serde_json::Value = match serde_json::from_str::<serde_json::Value>(document) {
        Ok(v) if v.is_object() => v,
        Ok(_) => {
            tracing::warn!(?kind, %stage, "DDL capabilities document is not a JSON object");
            return Err(EngineError::unsupported(
                "invalid DDL capabilities document",
            ));
        }
        Err(err) => {
            tracing::warn!(?kind, %stage, %err, "failed to decode DDL capabilities document");
            return Err(EngineError::unsupported(
                "invalid DDL capabilities document",
            ));
        }
    };
    let get_str = |key: &str| doc.get(key).and_then(|v| v.as_str()).unwrap_or("");
    if doc.get("contract_version").and_then(|v| v.as_i64()) != Some(1) {
        tracing::warn!(?kind, %stage, "unexpected DDL capability contract_version");
        return Err(EngineError::unsupported(
            "incompatible DDL capabilities contract version",
        ));
    }
    if get_str("source_version").is_empty() {
        tracing::warn!(?kind, %stage, "DDL capabilities document missing source_version");
        return Err(EngineError::unsupported(
            "DDL capabilities document missing source_version",
        ));
    }
    let observed_db = get_str("database");
    if observed_db.is_empty() {
        tracing::warn!(?kind, %stage, "DDL capabilities document missing database identity");
        return Err(EngineError::unsupported(
            "DDL capabilities document missing database identity",
        ));
    }
    if !expected_db.is_empty() && !matches!(kind, DataSourceKind::Dameng | DataSourceKind::Hana) {
        let matches_db = if matches!(
            kind,
            DataSourceKind::Oracle
                | DataSourceKind::Db2
                | DataSourceKind::Kingbasees
                | DataSourceKind::Sqlserver
                | DataSourceKind::Mysql
                | DataSourceKind::Mariadb
        ) {
            observed_db.eq_ignore_ascii_case(expected_db)
        } else {
            observed_db == expected_db
        };
        if !matches_db {
            tracing::warn!(
                ?kind,
                expected_db,
                observed_db,
                "DDL capabilities document database mismatch"
            );
            return Err(EngineError::unsupported(
                "DDL capabilities document database identity mismatch",
            ));
        }
    }
    let db_ident = get_str("database_identity");
    let srv_ident = get_str("server_identity");
    let ident_ok = if kind.is_postgres_family() {
        !db_ident.is_empty()
    } else if kind.is_mysql_family() {
        !srv_ident.is_empty()
    } else {
        !db_ident.is_empty() && !srv_ident.is_empty()
    };
    if !ident_ok {
        tracing::warn!(?kind, %stage, "DDL capabilities document missing instance identity");
        return Err(EngineError::unsupported(
            "DDL capabilities document missing instance identity",
        ));
    }
    if let Some(ns_present) = doc.get("namespace_present").and_then(|v| v.as_bool()) {
        let ns_ident = get_str("namespace_identity");
        let ns_ok = if kind.is_mysql_family() {
            ns_ident.is_empty()
        } else {
            ns_present != ns_ident.is_empty()
        };
        if !ns_ok {
            tracing::warn!(?kind, %stage, "DDL capabilities document has inconsistent namespace identity");
            return Err(EngineError::unsupported(
                "DDL capabilities document namespace identity mismatch",
            ));
        }
    }
    if doc.get("source_read_only").and_then(|v| v.as_bool()) == Some(true) {
        return Err(EngineError::new("25006", "data source is read-only"));
    }
    if !kind.is_postgres_family()
        && !kind.is_mysql_family()
        && doc.get("executor_available").and_then(|b| b.as_bool()) == Some(false)
    {
        return Err(EngineError::unsupported(
            "DDL executor is not available for this database version",
        ));
    }
    Ok(())
}

fn check_ddl_capabilities(conn: &Connection, plan: &GuardedDdlPlan) -> Result<()> {
    let product = ddl_product(plan.kind).ok_or_else(|| {
        EngineError::unsupported("guarded DDL is not enabled for this data source kind")
    })?;
    let cap_fn = format!("{product}_ddl_capabilities");
    let present: bool = conn
        .query_row(
            "SELECT count(*) > 0 FROM duckdb_functions() WHERE function_name = ?",
            [&cap_fn],
            |row| row.get(0),
        )
        .unwrap_or(false);
    if !present {
        return Ok(());
    }
    let cap_schema = if plan.kind.is_mysql_family()
        && matches!(plan.action.as_str(), "create_schema" | "drop_schema")
        && !plan.database.is_empty()
    {
        plan.database.as_str()
    } else {
        plan.schema.as_str()
    };
    let cap_sql = format!("SELECT sqlstate, stage, document FROM system.main.{cap_fn}(?, ?)");
    let (state, stage, document): (String, String, String) = conn
        .query_row(&cap_sql, [plan.catalog.as_str(), cap_schema], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?))
        })
        .map_err(engine_error)?;
    validate_capabilities_document(plan.kind, &plan.database, &state, &stage, &document)
}

fn map_ddl_status_failure(
    op_id: &str,
    status: &str,
    state: &str,
    stage: &str,
    source_err: &str,
) -> EngineError {
    let unknown = !matches!(status, "CONFIRMED_NOT_EXECUTED" | "CONFIRMED_ROLLED_BACK");
    let parsed = decode_source_error(source_err).ok().flatten();
    let explicit_state = (!state.is_empty()).then(|| crate::error::map_sqlstate(state));
    let sqlstate = if let Some(explicit) = explicit_state.filter(|s| *s != "XX000")
        && status != "COMMITTED"
    {
        let source_mapped = normalized_mutation_source_state(parsed.as_ref(), explicit);
        if matches!(explicit, "0A000" | "25006" | "42501")
            || (unknown && explicit == "08006")
            || source_mapped == "XX000"
        {
            explicit
        } else {
            source_mapped
        }
    } else {
        normalized_mutation_source_state(
            parsed.as_ref(),
            if state.is_empty() { "XX000" } else { state },
        )
    };
    let default_msg = if status == "CONFIRMED_NOT_EXECUTED" {
        match sqlstate {
            "0A000" => "DDL operation is not supported by this data source",
            "25006" => "write operations are disabled or data source is read-only",
            "42501" => "source denied the requested DDL operation",
            _ => "guarded DDL did not execute",
        }
    } else {
        "guarded DDL did not confirm commit"
    };
    let detail_msg = parsed
        .as_ref()
        .map(|s| s.message.as_str())
        .filter(|m| !m.is_empty())
        .unwrap_or(default_msg);
    let msg = if stage.is_empty() {
        detail_msg.to_string()
    } else {
        format!("{detail_msg} (stage: {stage})")
    };
    let (diag_code, diag_kind) = if unknown {
        ("DDL_OUTCOME_UNKNOWN", "outcome_unknown")
    } else {
        modorch_fedengine_pg_compat::protocol_diagnostic_for_sqlstate(sqlstate)
    };
    let mut parts = vec![
        format!("code={diag_code}"),
        format!("stage={}", if stage.is_empty() { "ddl" } else { stage }),
        "origin=fedengine".to_string(),
        format!("error_kind={diag_kind}"),
    ];
    if !op_id.is_empty() {
        parts.push(format!("operation_id={op_id}"));
    }
    if !status.is_empty() {
        parts.push(format!("execution_status={status}"));
    }
    if let Some(src_state) = parsed
        .as_ref()
        .map(|s| s.state.as_str())
        .filter(|s| !s.is_empty())
    {
        parts.push(format!("source_sqlstate={src_state}"));
    }
    let err = EngineError::new(sqlstate, msg).with_detail(parts.join("; "));
    if unknown { err.unknown() } else { err }
}

pub(super) struct DdlExecEnv<'a> {
    pub(super) config: &'a Config,
    pub(super) registry: &'a DataSourceRegistry,
    pub(super) metrics: &'a EngineMetrics,
}

pub(super) fn execute(
    conn: &Connection,
    r: &ExecuteRequest,
    plan: &GuardedDdlPlan,
    param_types: &[PgType],
    output: WorkerOutput<'_>,
    env: DdlExecEnv<'_>,
) -> Result<()> {
    let c = env.config;
    let registry = env.registry;
    let metrics = env.metrics;
    if !c.write_enabled {
        return Err(EngineError::new(
            "25006",
            "write operations are disabled; server is in read-only mode",
        ));
    }
    let _ = output.metadata.take().unwrap().send(Ok(Metadata {
        columns: vec![],
        parameters: param_types.to_vec(),
    }));
    if r.cancel.is_cancelled() {
        return Err(EngineError::new("57014", "write canceled before execute"));
    }

    let mut effective = plan.clone();
    effective.database = resolve_remote_database(conn, &effective);
    check_ddl_capabilities(conn, &effective)?;

    let product = ddl_product(effective.kind).ok_or_else(|| {
        EngineError::unsupported("guarded DDL is not enabled for this data source kind")
    })?;
    let fn_name = format!("{product}_guarded_ddl");
    let diag = has_source_diagnostics(conn, &fn_name);
    let (sql, mut args) = build_guarded_ddl_sql(&effective, diag);
    let op_id = match &args[3] {
        duckdb::types::Value::Text(s) => s.clone(),
        _ => uuid::Uuid::new_v4().to_string(),
    };
    args[3] = duckdb::types::Value::Text(op_id.clone());
    record_ddl_start(conn, &op_id, &effective)?;

    let mut stmt = conn.prepare(&sql).map_err(|e| {
        record_ddl_finish(
            conn,
            &op_id,
            "CONFIRMED_NOT_EXECUTED",
            "0A000",
            "prepare",
            0,
            "",
        );
        engine_error(e)
    })?;

    let row_res: std::result::Result<(String, String, String, String, i64, String), duckdb::Error> =
        stmt.query_row(params_from_iter(args.iter()), |row| {
            Ok((
                row.get(0)?,
                row.get(1)?,
                row.get(2)?,
                row.get(3)?,
                row.get(4)?,
                if diag { row.get(5)? } else { String::new() },
            ))
        });

    let (_ret_op, status, state, stage, warnings, source_err) = match row_res {
        Ok(tuple) => tuple,
        Err(err) => {
            let mapped = engine_error(err);
            record_ddl_finish(
                conn,
                &op_id,
                "COMMIT_STATUS_UNKNOWN",
                mapped.sqlstate,
                "source_execute",
                0,
                "",
            );
            return Err(mapped.unknown());
        }
    };

    record_ddl_finish(conn, &op_id, &status, &state, &stage, warnings, &source_err);

    if status != "COMMITTED" {
        return Err(map_ddl_status_failure(
            &op_id,
            &status,
            &state,
            &stage,
            &source_err,
        ));
    }

    if let Some(source) = &r.ddl_source {
        metrics.ddl_confirmed.fetch_add(1, Ordering::Relaxed);
        if c.management.enabled {
            registry.invalidate(source, true)?;
        } else {
            registry.invalidate(source, false)?;
            let src = registry.get(source)?;
            if conn
                .execute_batch(&crate::extensions::clear_cache_sql(
                    src.definition.kind.extension(),
                    &src.definition.catalog_alias,
                ))
                .is_err()
            {
                src.stale.store(true, Ordering::SeqCst);
                metrics.metadata_stale.fetch_add(1, Ordering::Relaxed);
            }
        }
    }

    let completion = Completion {
        notices: vec![],
        command: r.command.clone(),
        affected_rows: None,
        outcome: ExecutionOutcome::CommitConfirmed,
    };
    if let Some(deferred) = output.completion {
        let _ = deferred.send(completion);
        return Ok(());
    }
    send_chunk(output.sender, ResultChunk::Complete(completion), r)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_plan(version: i32, action: &str, kind: DataSourceKind) -> GuardedDdlPlan {
        GuardedDdlPlan {
            source: DataSourceId("crm".into()),
            kind,
            catalog: "pg_crm".into(),
            database: "crmdb".into(),
            schema: "public".into(),
            action: action.into(),
            table_name: "items".into(),
            index_name: String::new(),
            owner: String::new(),
            new_name: if version == 3 {
                "items2".into()
            } else {
                String::new()
            },
            column_name: if action == "drop_default" {
                "note".into()
            } else {
                String::new()
            },
            default_kind: String::new(),
            default_value: String::new(),
            constraint_name: String::new(),
            constraint: None,
            identity_mode: String::new(),
            columns: if version >= 5 {
                vec![DdlColumnSpec {
                    name: "amount".into(),
                    type_name: "numeric".into(),
                    length: 0,
                    precision: 18,
                    scale: 4,
                    not_null: false,
                    default_kind: None,
                    default_value: None,
                    primary_key: false,
                    unique: false,
                    identity: false,
                    precision_omitted: false,
                }]
            } else {
                vec![]
            },
            constraints: vec![],
            keys: vec![],
            key_orders: vec![],
            conditional: false,
            query_sql: None,
            contract_version: version,
        }
    }

    #[test]
    fn builds_guarded_ddl_v3_v4_v5_struct_contracts() {
        let (sql_v3, args_v3) = build_guarded_ddl_sql(
            &sample_plan(3, "rename_table", DataSourceKind::Postgres),
            true,
        );
        assert!(sql_v3.contains("postgres_guarded_ddl("), "{sql_v3}");
        assert!(sql_v3.contains("contract_version := CAST(3 AS INTEGER)"));
        assert!(sql_v3.contains("new_name := CAST(? AS VARCHAR)"));
        assert!(sql_v3.contains("source_diagnostics := true"));
        assert_eq!(args_v3.len(), 10);

        let (sql_v4, args_v4) = build_guarded_ddl_sql(
            &sample_plan(4, "drop_default", DataSourceKind::Mysql),
            false,
        );
        assert!(sql_v4.contains("mysql_guarded_ddl("), "{sql_v4}");
        assert!(sql_v4.contains("default_kind := CAST(? AS VARCHAR)"));
        assert!(sql_v4.contains("constraint_keys := CAST([] AS VARCHAR[])"));
        assert_eq!(args_v4.len(), 20);

        let (sql_v5, args_v5) = build_guarded_ddl_sql(
            &sample_plan(5, "create_table", DataSourceKind::Postgres),
            true,
        );
        assert!(sql_v5.contains("\"precision\" := CAST(? AS INTEGER)"));
        assert!(sql_v5.contains("STRUCT(name VARCHAR, type VARCHAR, length INTEGER, \"precision\" INTEGER, scale INTEGER)[]"));
        assert_eq!(args_v5.len(), 15);

        for (kind, expected_prefix) in [
            (DataSourceKind::Postgres, "postgres_guarded_ddl("),
            (DataSourceKind::Greenplum, "greenplum_guarded_ddl("),
            (DataSourceKind::Kingbasees, "kingbasees_guarded_ddl("),
            (DataSourceKind::Mysql, "mysql_guarded_ddl("),
            (DataSourceKind::Mariadb, "mysql_guarded_ddl("),
            (DataSourceKind::Oracle, "oracle_guarded_ddl("),
            (DataSourceKind::Sqlserver, "sqlserver_guarded_ddl("),
            (DataSourceKind::Dameng, "dameng_guarded_ddl("),
            (DataSourceKind::Db2, "db2_guarded_ddl("),
            (DataSourceKind::Hana, "hana_guarded_ddl("),
        ] {
            for action in [
                "drop_column",
                "alter_column_type",
                "create_schema",
                "drop_schema",
            ] {
                let mut p = sample_plan(5, action, kind);
                if action != "alter_column_type" {
                    p.columns.clear();
                } else {
                    p.column_name = "amount".into();
                }
                let (sql, _) = build_guarded_ddl_sql(&p, false);
                assert!(sql.contains(expected_prefix), "{sql}");
                assert!(sql.contains("contract_version := CAST(5 AS INTEGER)"));
            }
        }
        assert_eq!(ddl_product(DataSourceKind::Starrocks), None);

        // v6 CREATE TABLE + conditional := true
        let mut p6 = sample_plan(6, "create_table", DataSourceKind::Postgres);
        p6.conditional = true;
        p6.columns = vec![DdlColumnSpec {
            name: "id".into(),
            type_name: "bigint".into(),
            length: 0,
            precision: 0,
            scale: 0,
            not_null: true,
            default_kind: Some("int".into()),
            default_value: Some("0".into()),
            primary_key: true,
            unique: true,
            identity: true,
            precision_omitted: false,
        }];
        p6.constraints = vec![DdlConstraintSpec {
            name: "chk_id".into(),
            kind: "check".into(),
            columns: vec![],
            reference_schema: String::new(),
            reference_table: String::new(),
            reference_columns: vec![],
            check_column: "id".into(),
            check_operator: ">=".into(),
            check_value: "0".into(),
            on_delete: String::new(),
            on_update: String::new(),
            check_nodes: vec![],
        }];
        let (sql_v6, _) = build_guarded_ddl_sql(&p6, false);
        assert!(
            sql_v6.contains("contract_version := CAST(6 AS INTEGER)"),
            "{sql_v6}"
        );
        assert!(
            sql_v6.contains("query_sql := CAST(? AS VARCHAR)"),
            "{sql_v6}"
        );
        assert!(
            sql_v6.contains("not_null := CAST(? AS BOOLEAN)"),
            "{sql_v6}"
        );
        assert!(
            sql_v6.contains("\"unique\" := CAST(? AS BOOLEAN)"),
            "{sql_v6}"
        );
        assert!(
            sql_v6.contains("identity := CAST(? AS BOOLEAN)"),
            "{sql_v6}"
        );
        assert!(
            sql_v6.contains("on_delete := CAST(? AS VARCHAR)"),
            "{sql_v6}"
        );
        assert!(
            sql_v6.contains("key_orders := CAST([] AS VARCHAR[])"),
            "{sql_v6}"
        );
        assert!(sql_v6.contains(", conditional := true)"), "{sql_v6}");

        // validate_capabilities_document rejects Sqlserver executor_available:false while allowing PG/MySQL legacy JSON
        let full_exec_false = r#"{"contract_version":1,"source_version":"1.0","database":"db1","database_identity":"id1","server_identity":"srv1","executor_available":false}"#;
        assert!(
            validate_capabilities_document(
                DataSourceKind::Sqlserver,
                "db1",
                "",
                "",
                full_exec_false
            )
            .is_err()
        );
        assert!(
            validate_capabilities_document(
                DataSourceKind::Postgres,
                "db1",
                "",
                "",
                full_exec_false
            )
            .is_ok()
        );
        assert!(
            validate_capabilities_document(DataSourceKind::Mysql, "db1", "", "", full_exec_false)
                .is_ok()
        );
        let gp_err = validate_capabilities_document(
            DataSourceKind::Greenplum,
            "db1",
            "0A000",
            "source_capability",
            "",
        )
        .unwrap_err();
        assert_eq!(gp_err.sqlstate, "0A000");
        assert!(gp_err.to_string().contains("native DDL capabilities"));

        // v6 add_constraint CHECK via single plan.constraint fallback with check_nodes
        let mut p6_add = sample_plan(6, "add_constraint", DataSourceKind::Oracle);
        p6_add.columns.clear();
        p6_add.constraint = Some(DdlConstraintSpec {
            name: "chk_status_amount".into(),
            kind: "check".into(),
            columns: vec![],
            reference_schema: String::new(),
            reference_table: String::new(),
            reference_columns: vec![],
            check_column: String::new(),
            check_operator: String::new(),
            check_value: String::new(),
            on_delete: String::new(),
            on_update: String::new(),
            check_nodes: vec![modorch_fedengine_contract::DdlCheckNodeSpec {
                kind: "comparison".into(),
                column_name: "amount".into(),
                op: ">".into(),
                value_kind: "decimal".into(),
                values: vec!["0.5".into()],
                children: vec![],
            }],
        });
        let (sql_add, params_add) = build_guarded_ddl_sql(&p6_add, false);
        assert!(sql_add.contains("oracle_guarded_ddl("), "{sql_add}");
        assert!(
            sql_add.contains("key_orders := CAST([] AS VARCHAR[])"),
            "{sql_add}"
        );
        assert!(sql_add.contains("STRUCT(kind VARCHAR, column_name VARCHAR, op VARCHAR, value_kind VARCHAR, \"values\" VARCHAR[], children INTEGER[])"), "{sql_add}");
        assert!(
            params_add
                .iter()
                .any(|v| matches!(v, duckdb::types::Value::Text(s) if s == "comparison"))
        );
        assert!(
            params_add
                .iter()
                .any(|v| matches!(v, duckdb::types::Value::Text(s) if s == "0.5"))
        );

        // v6 add_constraint FOREIGN KEY with canonical lowercase referential actions
        let mut p6_fk = sample_plan(6, "add_constraint", DataSourceKind::Postgres);
        p6_fk.columns.clear();
        p6_fk.constraint = Some(DdlConstraintSpec {
            name: "fk_user".into(),
            kind: "foreign_key".into(),
            columns: vec!["user_id".into()],
            reference_schema: "public".into(),
            reference_table: "users".into(),
            reference_columns: vec!["id".into()],
            check_column: String::new(),
            check_operator: String::new(),
            check_value: String::new(),
            on_delete: "cascade".into(),
            on_update: "restrict".into(),
            check_nodes: vec![],
        });
        let (sql_fk, params_fk) = build_guarded_ddl_sql(&p6_fk, false);
        assert!(sql_fk.contains("postgres_guarded_ddl("), "{sql_fk}");
        assert!(
            params_fk
                .iter()
                .any(|v| matches!(v, duckdb::types::Value::Text(s) if s == "cascade"))
        );
        assert!(
            params_fk
                .iter()
                .any(|v| matches!(v, duckdb::types::Value::Text(s) if s == "restrict"))
        );

        // v6 create_index with canonical lowercase key_orders
        let mut p6_idx = sample_plan(6, "create_index", DataSourceKind::Postgres);
        p6_idx.columns.clear();
        p6_idx.index_name = "idx_rate_desc".into();
        p6_idx.keys = vec!["rate".into(), "id".into()];
        p6_idx.key_orders = vec!["desc".into(), "asc".into()];
        let (sql_idx, params_idx) = build_guarded_ddl_sql(&p6_idx, false);
        assert!(
            sql_idx.contains(
                "key_orders := CAST([CAST(? AS VARCHAR), CAST(? AS VARCHAR)] AS VARCHAR[])"
            ),
            "{sql_idx}"
        );
        assert!(
            params_idx
                .iter()
                .any(|v| matches!(v, duckdb::types::Value::Text(s) if s == "desc"))
        );
    }

    #[test]
    fn records_ddl_operation_ledger_inside_fedengine() {
        let conn = Connection::open_in_memory().unwrap();
        let mut cfg = Config::load("../../config/application.toml").unwrap();
        cfg.datasources.clear();
        crate::storage::initialize(&conn, &cfg).unwrap();
        let plan = sample_plan(2, "drop_table", DataSourceKind::Postgres);
        record_ddl_start(&conn, "11111111-1111-1111-1111-111111111111", &plan).unwrap();
        record_ddl_finish(
            &conn,
            "11111111-1111-1111-1111-111111111111",
            "COMMITTED",
            "",
            "",
            0,
            "",
        );
        let (status, target): (String, String) = conn
            .query_row(
                "SELECT status, target FROM _fedengine.ddl_operations WHERE operation_id=?",
                ["11111111-1111-1111-1111-111111111111"],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(status, "COMMITTED");
        assert_eq!(target, "public.items");

        let unsupported = map_ddl_status_failure(
            "op-1",
            "CONFIRMED_NOT_EXECUTED",
            "0A000",
            "source_capability",
            r#"{"product":"mysql","state":"HY000","code":"","message":""}"#,
        );
        assert_eq!(unsupported.sqlstate, "0A000");
        assert!(!unsupported.outcome_unknown);
        assert!(unsupported.message.contains("not supported"));
        assert!(
            unsupported
                .detail
                .as_deref()
                .unwrap()
                .contains("operation_id=op-1")
        );

        let ro = map_ddl_status_failure(
            "op-2",
            "CONFIRMED_NOT_EXECUTED",
            "25006",
            "source_preflight",
            "",
        );
        assert_eq!(ro.sqlstate, "25006");
        assert!(ro.message.contains("read-only"));

        let unknown = map_ddl_status_failure(
            "op-3",
            "COMMIT_STATUS_UNKNOWN",
            "08006",
            "source_execute",
            r#"{"product":"postgres","state":"57014","code":"","message":"timeout"}"#,
        );
        assert_eq!(unknown.sqlstate, "08006");
        assert!(unknown.outcome_unknown);
        let unknown_detail = unknown.detail.as_deref().unwrap();
        assert!(unknown_detail.contains("code=DDL_OUTCOME_UNKNOWN"));
        assert!(unknown_detail.contains("error_kind=outcome_unknown"));
        assert!(unknown_detail.contains("execution_status=COMMIT_STATUS_UNKNOWN"));
        assert!(unknown_detail.contains("operation_id=op-3"));
        assert!(unknown_detail.contains("source_sqlstate=57014"));

        // Capability identity & read-only checks.
        let cap_base = serde_json::json!({
            "contract_version": 1,
            "source_version": "16.1",
            "database": "CRMDB",
            "database_identity": "db-1",
            "server_identity": "srv-1",
            "namespace_present": true,
            "namespace_identity": "ns-1",
            "source_read_only": false,
            "executor_available": true
        });
        validate_capabilities_document(
            DataSourceKind::Oracle,
            "crmdb",
            "",
            "source_capability",
            &cap_base.to_string(),
        )
        .unwrap();
        validate_capabilities_document(
            DataSourceKind::Db2,
            "crmdb",
            "",
            "source_capability",
            &cap_base.to_string(),
        )
        .unwrap();
        validate_capabilities_document(
            DataSourceKind::Kingbasees,
            "crmdb",
            "",
            "source_capability",
            &cap_base.to_string(),
        )
        .unwrap();
        validate_capabilities_document(
            DataSourceKind::Dameng,
            "other_label",
            "",
            "source_capability",
            &cap_base.to_string(),
        )
        .unwrap();
        assert!(
            validate_capabilities_document(
                DataSourceKind::Postgres,
                "crmdb",
                "",
                "source_capability",
                &cap_base.to_string(),
            )
            .is_err()
        );
        let mut ro_cap = cap_base.clone();
        ro_cap["source_read_only"] = serde_json::Value::Bool(true);
        assert_eq!(
            validate_capabilities_document(
                DataSourceKind::Oracle,
                "crmdb",
                "",
                "source_capability",
                &ro_cap.to_string(),
            )
            .unwrap_err()
            .sqlstate,
            "25006"
        );
        for kind in [
            DataSourceKind::Sqlserver,
            DataSourceKind::Mysql,
            DataSourceKind::Mariadb,
        ] {
            let mut cap = cap_base.clone();
            if kind.is_mysql_family() {
                cap["namespace_present"] = serde_json::Value::Bool(false);
                cap["namespace_identity"] = serde_json::Value::String(String::new());
            }
            validate_capabilities_document(
                kind,
                "crmdb",
                "",
                "source_capability",
                &cap.to_string(),
            )
            .unwrap();
        }
        let mysql_exists = map_ddl_status_failure(
            "op-4",
            "CONFIRMED_NOT_EXECUTED",
            "HY000",
            "source_execute",
            r#"{"product":"mysql","state":"42S01","code":"1050","message":"Table 't' already exists"}"#,
        );
        assert_eq!(mysql_exists.sqlstate, "42P07");
    }
}
