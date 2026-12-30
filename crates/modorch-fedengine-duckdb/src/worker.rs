use crate::{
    codec::{cell, to_duckdb},
    error::engine_error,
    metadata::describe,
};
use duckdb::{Connection, params_from_iter};
use modorch_fedengine_contract::*;
use modorch_fedengine_core::*;
use modorch_fedengine_datasource::DataSourceRegistry;
use std::{
    sync::{Arc, Mutex, atomic::Ordering},
    time::{Duration, Instant},
};
use tokio::sync::{mpsc, oneshot};

pub(super) type FetchMetricsCache = Arc<Mutex<Option<Vec<String>>>>;

const FETCH_METRICS_FUNCTIONS: [&str; 5] = [
    "postgres_fetch_metrics",
    "mysql_fetch_metrics",
    "oracle_fetch_metrics",
    "sqlserver_fetch_metrics",
    "odbc_fetch_metrics",
];

fn probe_fetch_metrics_functions(conn: &Connection, cache: &FetchMetricsCache) -> Vec<String> {
    if let Ok(guard) = cache.lock()
        && let Some(cached) = guard.as_ref()
    {
        return cached.clone();
    }
    let Ok(mut stmt) = conn.prepare(
        "SELECT DISTINCT function_name FROM duckdb_functions() WHERE function_name IN ('postgres_fetch_metrics','mysql_fetch_metrics','oracle_fetch_metrics','sqlserver_fetch_metrics','odbc_fetch_metrics') ORDER BY 1",
    ) else {
        return Vec::new();
    };
    let Ok(rows) = stmt.query_map([], |row| row.get::<_, String>(0)) else {
        return Vec::new();
    };
    let mut found = Vec::new();
    for item in rows {
        let Ok(name) = item else {
            return Vec::new();
        };
        let lower = name.to_ascii_lowercase();
        if FETCH_METRICS_FUNCTIONS.contains(&lower.as_str()) && !found.contains(&lower) {
            found.push(lower);
        }
    }
    if let Ok(mut guard) = cache.lock() {
        *guard = Some(found.clone());
    }
    found
}

fn read_fetch_metrics_totals(conn: &Connection, fns: &[String]) -> Option<(u64, u64)> {
    if fns.is_empty() {
        return None;
    }
    let mut total_rows = 0_u64;
    let mut total_bytes = 0_u64;
    let mut any_ok = false;
    for fn_name in fns {
        if !FETCH_METRICS_FUNCTIONS.contains(&fn_name.as_str()) {
            continue;
        }
        let sql = format!(
            "SELECT COALESCE(SUM(rows_fetched), 0)::BIGINT, COALESCE(SUM(bytes_fetched), 0)::BIGINT FROM {fn_name}()"
        );
        if let Ok((rows, bytes)) = conn.query_row(&sql, [], |row| {
            Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?))
        }) {
            total_rows = total_rows.saturating_add(u64::try_from(rows).unwrap_or(0));
            total_bytes = total_bytes.saturating_add(u64::try_from(bytes).unwrap_or(0));
            any_ok = true;
        }
    }
    any_ok.then_some((total_rows, total_bytes))
}

fn saturating_fetch_metrics_delta(before: (u64, u64), after: (u64, u64)) -> (u64, u64) {
    (
        after.0.saturating_sub(before.0),
        after.1.saturating_sub(before.1),
    )
}

struct FetchMetricsGuard<'a> {
    conn: &'a Connection,
    fns: Vec<String>,
    baseline: Option<(u64, u64)>,
}

impl<'a> FetchMetricsGuard<'a> {
    fn capture(conn: &'a Connection, cache: &FetchMetricsCache) -> Self {
        let fns = probe_fetch_metrics_functions(conn, cache);
        let baseline = read_fetch_metrics_totals(conn, &fns);
        Self {
            conn,
            fns,
            baseline,
        }
    }
}

impl Drop for FetchMetricsGuard<'_> {
    fn drop(&mut self) {
        let Some(before) = self.baseline else {
            return;
        };
        if let Some(after) = read_fetch_metrics_totals(self.conn, &self.fns) {
            let (rows_fetched, bytes_fetched) = saturating_fetch_metrics_delta(before, after);
            tracing::debug!(rows_fetched, bytes_fetched, "source fetch metrics");
        }
    }
}
pub(super) struct WorkerOutput<'a> {
    pub(super) sender: &'a mpsc::Sender<ResultChunk>,
    pub(super) completion: Option<oneshot::Sender<Completion>>,
    pub(super) metadata: &'a mut Option<oneshot::Sender<Result<Metadata>>>,
}
pub(super) struct Metadata {
    pub(super) columns: Vec<ColumnMeta>,
    pub(super) parameters: Vec<PgType>,
}
pub(super) struct WorkerRuntime<'a> {
    pub(super) metrics: &'a EngineMetrics,
    pub(super) pg_adapter_caps: modorch_fedengine_pg_compat::PgAdapterFunctions,
    pub(super) fetch_metrics_cache: &'a FetchMetricsCache,
}
pub(super) fn run(
    conn: &Connection,
    r: &ExecuteRequest,
    c: &Config,
    registry: &DataSourceRegistry,
    output: WorkerOutput<'_>,
    env: WorkerRuntime<'_>,
) -> Result<()> {
    let metrics = env.metrics;
    let pg_adapter_caps = env.pg_adapter_caps;
    let pg_adapter_loaded = pg_adapter_caps.core;
    let fetch_metrics_cache = env.fetch_metrics_cache;
    if r.cancel.is_cancelled() {
        return Err(EngineError::new(
            "57014",
            "query canceled before preparing execution",
        ));
    }
    if let Some(metadata) = &r.metadata {
        for catalog in &metadata.scope.catalogs {
            let exists: i64 = conn
                .query_row(
                    "SELECT count(*) FROM _fedengine.metadata_projection_state WHERE snapshot_id=?",
                    [&catalog.snapshot_id],
                    |row| row.get(0),
                )
                .map_err(engine_error)?;
            if exists != 1 {
                return Err(EngineError::new(
                    "40001",
                    "metadata snapshot retired before execution; retry the query",
                ));
            }
        }
    }
    let tx = output.sender;
    let metadata = output.metadata;
    let types: Vec<PgType> = r
        .parameter_types
        .iter()
        .map(|p| {
            p.ok_or_else(|| {
                EngineError::new(
                    "42P18",
                    "parameter type cannot be determined; add an explicit SQL cast",
                )
            })
        })
        .collect::<Result<_>>()?;
    if (r.kind != StatementKind::Query || r.guarded_ddl.is_some() || r.guarded_mutation.is_some())
        && !c.write_enabled
    {
        return Err(EngineError::new(
            "25006",
            "write operations are disabled; server is in read-only mode",
        ));
    }
    if let Some(plan) = &r.guarded_ddl
        && crate::guarded_crud::is_native_scanner_catalog(conn, &plan.catalog, plan.kind)
    {
        if r.prepare_only {
            let _ = metadata.take().unwrap().send(Ok(Metadata {
                columns: vec![],
                parameters: types,
            }));
            return Ok(());
        }
        return crate::guarded_ddl::execute(
            conn,
            r,
            plan,
            &types,
            WorkerOutput {
                sender: tx,
                completion: output.completion,
                metadata,
            },
            crate::guarded_ddl::DdlExecEnv {
                config: c,
                registry,
                metrics,
            },
        );
    }
    if let Some(plan) = &r.guarded_mutation
        && crate::guarded_crud::is_native_scanner_catalog(conn, &plan.catalog, plan.kind)
    {
        if !r.prepare_only && types.len() != r.parameters.len() {
            return Err(EngineError::new("08P01", "parameter count mismatch"));
        }
        return crate::guarded_crud::execute(
            conn,
            r,
            plan,
            &types,
            WorkerOutput {
                sender: tx,
                completion: output.completion,
                metadata,
            },
        );
    }
    let overrides = r.metadata.as_ref().map(|m| m.columns.as_slice());
    let typed_sql = if r.kind == StatementKind::Query && r.metadata.is_none() {
        crate::pg_typing::prepare_query_sql(conn, &r.sql, pg_adapter_loaded)?
    } else {
        r.sql.clone()
    };
    let sql = modorch_fedengine_pg_compat::execution_sql_with_pg_adapter_caps(
        &typed_sql,
        pg_adapter_caps,
    )?;
    let mut stmt = conn.prepare(&sql).map_err(engine_error)?;
    if r.cancel.is_cancelled() {
        return Err(EngineError::new(
            "57014",
            "query canceled during preparation",
        ));
    }
    let count = stmt.parameter_count();
    if count != r.parameter_types.len() && r.prepare_only {
        return Err(EngineError::new(
            "42P18",
            "parameter types require explicit OIDs or SQL casts",
        ));
    }
    if r.prepare_only {
        let columns = if r.kind == StatementKind::Query {
            describe(conn, &sql, count, overrides)?
        } else if let Some(ret) = &r.returning {
            vec![ColumnMeta::new(ret.column.clone(), PgType::Int8)]
        } else {
            vec![]
        };
        let _ = metadata.take().unwrap().send(Ok(Metadata {
            columns,
            parameters: types,
        }));
        return Ok(());
    }
    if count != r.parameters.len() {
        return Err(EngineError::new("08P01", "parameter count mismatch"));
    }
    if r.kind != StatementKind::Query {
        if let Some(ret) = &r.returning {
            drop(stmt);
            return crate::guarded_crud::execute_local_returning(
                conn,
                r,
                ret,
                &sql,
                &types,
                WorkerOutput {
                    sender: tx,
                    completion: output.completion,
                    metadata,
                },
            );
        }
        let _ = metadata.take().unwrap().send(Ok(Metadata {
            columns: vec![],
            parameters: types,
        }));
        if r.cancel.is_cancelled() {
            return Err(EngineError::new("57014", "write canceled before execute"));
        }
        let values = r.parameters.iter().map(to_duckdb).collect::<Vec<_>>();
        // MySQL's native UPDATE/DELETE expose the correct Count result while
        // duckdb_rows_changed reports zero. Consume that single result, once.
        let n = if r.kind == StatementKind::Ddl {
            stmt.execute(params_from_iter(values.iter()))
                .map_err(|error| engine_error(error).unknown())? as u64
        } else {
            let count: i64 = stmt
                .query_row(params_from_iter(values.iter()), |row| row.get(0))
                .map_err(|error| engine_error(error).unknown())?;
            u64::try_from(count)
                .map_err(|_| EngineError::new("XX000", "invalid affected row count").unknown())?
        };
        if let Some(source) = &r.ddl_source {
            metrics.ddl_confirmed.fetch_add(1, Ordering::Relaxed);
            if c.management.enabled {
                // Publish invalidation immediately. Refresh is coordinated after this worker
                // releases its source fence and instance read lease; DDL is never replayed.
                registry.invalidate(source, true)?;
            } else {
                registry.invalidate(source, false)?;
                let source = registry.get(source)?;
                if conn
                    .execute_batch(&crate::extensions::clear_cache_sql(
                        source.definition.kind.extension(),
                        &source.definition.catalog_alias,
                    ))
                    .is_err()
                {
                    source.stale.store(true, Ordering::SeqCst);
                    metrics.metadata_stale.fetch_add(1, Ordering::Relaxed);
                }
            }
        }
        tracing::info!(operation=?r.kind,affected_rows=n,"commit confirmed");
        let completion = Completion {
            notices: vec![],
            command: r.command.clone(),
            affected_rows: if r.kind == StatementKind::Ddl {
                None
            } else {
                Some(n)
            },
            outcome: ExecutionOutcome::CommitConfirmed,
        };
        if let Some(deferred) = output.completion {
            // Release connection, source fences and instance lease before refresh.
            // The runtime publishes this completion after the publication barrier.
            let _ = deferred.send(completion);
            return Ok(());
        }
        send_chunk(tx, ResultChunk::Complete(completion), r).ok();
    } else {
        let values = r.parameters.iter().map(to_duckdb).collect::<Vec<_>>();
        let described_columns = describe(conn, &sql, count, overrides)?;
        if r.cancel.is_cancelled() {
            return Err(EngineError::new("57014", "query canceled before streaming"));
        }
        let has_timetz = described_columns
            .iter()
            .any(|col| matches!(col.data_type, PgType::Timetz | PgType::Catalog(1270)));
        let mut exec_stmt = if has_timetz {
            let col_aliases: Vec<String> = (0..described_columns.len())
                .map(|i| format!("__fed_tz_c{i}"))
                .collect();
            let proj: Vec<String> = described_columns
                .iter()
                .enumerate()
                .map(|(i, col)| {
                    let alias = &col_aliases[i];
                    match col.data_type {
                        PgType::Timetz => format!("CAST({alias} AS VARCHAR) AS {alias}"),
                        PgType::Catalog(1270) => format!("CAST({alias} AS VARCHAR[]) AS {alias}"),
                        _ => alias.clone(),
                    }
                })
                .collect();
            let wrapped_sql = format!(
                "SELECT {} FROM ({sql}) AS __fed_tz({})",
                proj.join(", "),
                col_aliases.join(", ")
            );
            drop(stmt);
            conn.prepare(&wrapped_sql).map_err(engine_error)?
        } else {
            stmt
        };
        let columns = described_columns;
        let row_types: Vec<_> = columns.iter().map(|c| c.data_type).collect();
        let regclass_names = if row_types.contains(&PgType::Catalog(2205)) {
            r.metadata
                .as_ref()
                .map(|m| regclass_names(conn, m))
                .transpose()?
                .unwrap_or_default()
        } else {
            Default::default()
        };
        let _fetch_metrics = r
            .metadata
            .is_none()
            .then(|| FetchMetricsGuard::capture(conn, fetch_metrics_cache));
        let mut stream = exec_stmt
            .stream_arrow(params_from_iter(values.iter()))
            .map_err(engine_error)?;
        let _ = metadata.take().unwrap().send(Ok(Metadata {
            columns,
            parameters: types,
        }));
        let mut total = 0;
        for batch in &mut stream {
            let batch = batch.map_err(engine_error)?;
            for start in (0..batch.num_rows()).step_by(c.duckdb.batch_rows) {
                if r.cancel.is_cancelled() {
                    return Err(EngineError::new("57014", "query canceled"));
                }
                let end = (start + c.duckdb.batch_rows).min(batch.num_rows());
                let mut rows = Vec::with_capacity(end - start);
                for row in start..end {
                    rows.push(
                        batch
                            .columns()
                            .iter()
                            .zip(&row_types)
                            .map(|(a, t)| {
                                let value = cell(a.as_ref(), row)
                                    .and_then(|c| crate::codec::coerce(c, *t))?;
                                let value = if *t == PgType::Catalog(2205) {
                                    if let Cell::Oid(oid) = value {
                                        match regclass_names.get(&oid) {
                                            Some(name) => Cell::NamedOid {
                                                oid,
                                                name: name.clone(),
                                            },
                                            None => Cell::Oid(oid),
                                        }
                                    } else {
                                        value
                                    }
                                } else {
                                    value
                                };
                                Ok(apply_explain_redactions(value, r))
                            })
                            .collect::<Result<Vec<_>>>()?,
                    );
                }
                total += rows.len() as u64;
                metrics
                    .rows_streamed
                    .fetch_add(rows.len() as u64, Ordering::Relaxed);
                send_chunk(tx, ResultChunk::Rows(rows), r)
                    .map_err(|_| EngineError::new("57014", "result receiver closed"))?;
            }
        }
        send_chunk(
            tx,
            ResultChunk::Complete(Completion {
                notices: vec![],
                command: r.command.clone(),
                affected_rows: Some(total),
                outcome: ExecutionOutcome::Completed,
            }),
            r,
        )
        .map_err(|_| EngineError::new("57014", "result receiver closed"))?;
    }
    // Source fences, connection and permits survive until the consumer drains/closes the stream.
    while !tx.is_closed() && !r.cancel.is_cancelled() && Instant::now() < r.deadline {
        std::thread::sleep(Duration::from_millis(2));
    }
    Ok(())
}
fn regclass_names(
    conn: &Connection,
    metadata: &MetadataExecution,
) -> Result<std::collections::BTreeMap<u32, String>> {
    use modorch_fedengine_pg_compat::{display_identifier, scoped_catalog};
    let sql = format!(
        "SELECT c.oid,c.relname,n.nspname FROM ({}) c JOIN ({}) n ON n.oid=c.relnamespace",
        scoped_catalog("pg_class", &metadata.scope)?,
        scoped_catalog("pg_namespace", &metadata.scope)?
    );
    let mut statement = conn.prepare(&sql).map_err(engine_error)?;
    let entries = statement
        .query_map([], |row| {
            Ok((
                row.get::<_, u32>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
            ))
        })
        .map_err(engine_error)?
        .collect::<std::result::Result<Vec<_>, _>>()
        .map_err(engine_error)?;
    let mut visible = std::collections::BTreeMap::<&str, (usize, &str)>::new();
    for (_, name, schema) in &entries {
        if let Some(rank) = metadata.search_path.iter().position(|s| s == schema) {
            let first = visible.entry(name).or_insert((rank, schema));
            if rank < first.0 {
                *first = (rank, schema);
            }
        }
    }
    let mut names = entries
        .iter()
        .map(|(oid, name, schema)| {
            let display = if visible
                .get(name.as_str())
                .is_some_and(|(_, s)| *s == schema)
            {
                display_identifier(name)
            } else {
                format!(
                    "{}.{}",
                    display_identifier(schema),
                    display_identifier(name)
                )
            };
            (*oid, display)
        })
        .collect::<std::collections::BTreeMap<_, _>>();
    names.insert(0, "-".into());
    Ok(names)
}
pub(super) fn send_chunk(
    tx: &mpsc::Sender<ResultChunk>,
    mut chunk: ResultChunk,
    r: &ExecuteRequest,
) -> Result<()> {
    loop {
        if r.cancel.is_cancelled() || Instant::now() >= r.deadline {
            return Err(EngineError::new(
                "57014",
                "query canceled while waiting for result capacity",
            ));
        }
        match tx.try_send(chunk) {
            Ok(()) => return Ok(()),
            Err(mpsc::error::TrySendError::Closed(_)) => {
                return Err(EngineError::new("57014", "result receiver closed"));
            }
            Err(mpsc::error::TrySendError::Full(value)) => {
                chunk = value;
                std::thread::sleep(Duration::from_millis(2));
            }
        }
    }
}

fn apply_explain_redactions(value: Cell, r: &ExecuteRequest) -> Cell {
    if r.command == "EXPLAIN"
        && !r.explain_redactions.is_empty()
        && let Cell::Text(mut text) = value
    {
        for (from, to) in &r.explain_redactions {
            if !from.is_empty() {
                text = text.replace(from, to);
            }
        }
        return Cell::Text(text);
    }
    value
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fetch_metrics_probe_cache_and_saturating_delta() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE MACRO postgres_fetch_metrics() AS TABLE SELECT 12::BIGINT AS rows_fetched, 4096::BIGINT AS bytes_fetched;
             CREATE MACRO custom_ignored_fetch_metrics() AS TABLE SELECT 99::BIGINT AS rows_fetched, 9999::BIGINT AS bytes_fetched;",
        )
        .unwrap();
        let cache: FetchMetricsCache = Arc::new(Mutex::new(None));
        let fns = probe_fetch_metrics_functions(&conn, &cache);
        assert_eq!(fns, vec!["postgres_fetch_metrics".to_string()]);
        assert_eq!(
            *cache.lock().unwrap(),
            Some(vec!["postgres_fetch_metrics".to_string()])
        );
        assert_eq!(read_fetch_metrics_totals(&conn, &fns), Some((12, 4096)));
        assert_eq!(
            saturating_fetch_metrics_delta((10, 1000), (22, 5096)),
            (12, 4096)
        );
        assert_eq!(saturating_fetch_metrics_delta((22, 5096), (5, 100)), (0, 0));
    }
}
