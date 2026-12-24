//! Bounded, read-only consumers of the normal query coordinator.
use modorch::{prelude::*, *};
use modorch_fedengine_contract::*;
use modorch_fedengine_core::*;
use serde::Serialize;
use sqlparser::ast::{Query, Select, Statement, Visit, Visitor};
use std::{
    ops::ControlFlow,
    time::{Duration, Instant},
};
use tokio_util::sync::CancellationToken;

pub(crate) const ROW_LIMIT: usize = 1000;
pub(crate) const BYTE_LIMIT: usize = 2 * 1024 * 1024;
#[derive(Clone, Debug, Default, Serialize)]
pub(crate) struct QueryResult {
    pub columns: Vec<ResultColumn>,
    pub rows: Vec<Vec<Option<String>>>,
    pub notices: Vec<String>,
    pub truncated: bool,
    pub elapsed_ms: u64,
}
#[derive(Clone, Debug, Serialize)]
pub(crate) struct ResultColumn {
    name: String,
    type_name: String,
    type_oid: u32,
    type_modifier: i32,
}
struct ReadOnly;
fn show_variable_name(s: &Statement) -> Option<String> {
    let Statement::ShowVariable { variable } = s else {
        return None;
    };
    let name = variable
        .iter()
        .map(|i| i.value.to_ascii_lowercase())
        .collect::<Vec<_>>()
        .join(".");
    match name.as_str() {
        "" => None,
        "time.zone" => Some("timezone".into()),
        _ => Some(name),
    }
}

fn resolve_show_setting(
    name: &str,
    timezone: &modorch_fedengine_pg_compat::SessionTimeZone,
) -> Result<(&'static str, String)> {
    match name {
        "timezone" => Ok(("TimeZone", timezone.display.clone())),
        "transaction_read_only" => Ok(("transaction_read_only", "on".into())),
        "default_transaction_read_only" => Ok(("default_transaction_read_only", "on".into())),
        "transaction_isolation" => Ok(("transaction_isolation", "read committed".into())),
        "default_transaction_isolation" => {
            Ok(("default_transaction_isolation", "read committed".into()))
        }
        "server_version" => Ok((
            "server_version",
            modorch_fedengine_pg_compat::SERVER_VERSION.into(),
        )),
        "server_version_num" => Ok(("server_version_num", "160000".into())),
        "server_encoding" => Ok(("server_encoding", "UTF8".into())),
        "client_encoding" => Ok(("client_encoding", "UTF8".into())),
        "standard_conforming_strings" => Ok(("standard_conforming_strings", "on".into())),
        "datestyle" => Ok(("datestyle", "ISO, MDY".into())),
        "integer_datetimes" => Ok(("integer_datetimes", "on".into())),
        "search_path" => Ok(("search_path", "public".into())),
        _ => Err(EngineError::new(
            "42704",
            format!("unrecognized configuration parameter \"{name}\""),
        )),
    }
}

fn handle_show_statement(
    s: &Statement,
    timezone: &modorch_fedengine_pg_compat::SessionTimeZone,
    started: Instant,
) -> Option<Result<QueryResult>> {
    let name = show_variable_name(s)?;
    Some(match resolve_show_setting(&name, timezone) {
        Ok((col_name, value)) => Ok(QueryResult {
            columns: vec![ResultColumn {
                name: col_name.into(),
                type_name: "Text".into(),
                type_oid: 25,
                type_modifier: -1,
            }],
            rows: vec![vec![Some(value)]],
            notices: vec![],
            truncated: false,
            elapsed_ms: started.elapsed().as_millis() as u64,
        }),
        Err(err) => Err(err),
    })
}
impl Visitor for ReadOnly {
    type Break = EngineError;
    fn pre_visit_statement(&mut self, s: &Statement) -> ControlFlow<Self::Break> {
        if !matches!(s, Statement::Query(_))
            && show_variable_name(s).is_none()
            && !matches!(
                s,
                Statement::Explain {
                    describe_alias: sqlparser::ast::DescribeAlias::Explain,
                    statement,
                    ..
                } if matches!(statement.as_ref(), Statement::Query(_))
            )
        {
            return ControlFlow::Break(EngineError::unsupported(
                "SQL debugger accepts one read-only query",
            ));
        }
        ControlFlow::Continue(())
    }
    fn pre_visit_query(&mut self, q: &Query) -> ControlFlow<Self::Break> {
        if !q.locks.is_empty() {
            return ControlFlow::Break(EngineError::unsupported("locking queries are disabled"));
        }
        ControlFlow::Continue(())
    }
    fn pre_visit_select(&mut self, s: &Select) -> ControlFlow<Self::Break> {
        if s.into.is_some() {
            return ControlFlow::Break(EngineError::unsupported("SELECT INTO is disabled"));
        }
        ControlFlow::Continue(())
    }
}
pub(crate) fn read_only(sql: &str) -> Result<()> {
    let statements = modorch_fedengine_ddl::Analyzer::parse(sql)?;
    if statements.len() != 1 {
        return Err(EngineError::unsupported(
            "exactly one read-only query is required",
        ));
    }
    if let ControlFlow::Break(error) = statements.visit(&mut ReadOnly) {
        return Err(error);
    }
    Ok(())
}
// Cancellation on every exit, including dropped HTTP futures and admission timeouts.
struct CancelOnDrop(CancellationToken);
impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        self.0.cancel();
    }
}

pub(crate) async fn execute(
    hub: &ExternalEventHub,
    database: &VirtualDatabase,
    sql: String,
    timeout: Duration,
    cancel: CancellationToken,
    row_limit: usize,
    timezone: modorch_fedengine_pg_compat::SessionTimeZone,
) -> Result<QueryResult> {
    read_only(&sql)?;
    let started = Instant::now();
    if let Ok(statements) = modorch_fedengine_ddl::Analyzer::parse(&sql)
        && statements.len() == 1
        && let Some(show_result) = handle_show_statement(&statements[0], &timezone, started)
    {
        return show_result;
    }
    let _guard = CancelOnDrop(cancel.clone());
    let deadline = started + timeout;
    let mut settings = std::collections::BTreeMap::new();
    if !timezone.is_utc {
        settings.insert("timezone".into(), timezone.display.clone());
    }
    let session = SessionContext {
        database: database.config.name.clone(),
        database_oid: Some(database.oid),
        settings,
        ..Default::default()
    };
    let mut request = QueryRequest {
        session,
        principal: database.config.owner.clone(),
        session_id: 0,
        sql,
        mode: QueryMode::Prepare {
            parameter_types: vec![],
        },
        deadline,
        cancel: cancel.clone(),
    };
    let prepared = send(hub, request.clone()).await?;
    let descriptor = match prepared.as_ref() {
        Ok(QueryReply::Prepared(d))
            if d.kind == StatementKind::Query && d.parameters.is_empty() =>
        {
            d.clone()
        }
        Ok(_) => {
            return Err(EngineError::unsupported(
                "only parameter-free read-only queries are supported",
            ));
        }
        Err(e) => return Err(e.clone()),
    };
    let expected = DatabaseVersion {
        oid: database.oid,
        revision: database.revision,
    };
    if descriptor.database_version != Some(expected) {
        return Err(EngineError::new(
            "40001",
            "database definition changed; reload the workspace",
        ));
    }
    request.mode = QueryMode::Execute {
        parameters: vec![],
        parameter_types: vec![],
        expected: descriptor.generations,
        expected_database: Some(expected),
    };
    let reply = send(hub, request).await?;
    let accepted = match reply.as_ref() {
        Ok(QueryReply::Accepted(a)) => a,
        Err(e) => return Err(e.clone()),
        _ => return Err(EngineError::new("XX000", "unexpected query reply")),
    };
    let mut stream = accepted.take_stream()?;
    let mut result = QueryResult {
        columns: accepted
            .columns
            .iter()
            .map(|c| ResultColumn {
                name: c.name.clone(),
                type_name: format!("{:?}", c.data_type),
                type_oid: c.data_type.oid(),
                type_modifier: c.type_modifier,
            })
            .collect(),
        notices: accepted.notices.iter().map(|(_, n)| n.clone()).collect(),
        ..Default::default()
    };
    let mut bytes = serde_json::to_vec(&result)
        .map_err(|_| EngineError::new("XX000", "result encoding failed"))?
        .len();
    loop {
        let chunk = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(EngineError::new("57014", "query canceled")),
            _ = tokio::time::sleep_until(deadline.into()) => return Err(EngineError::new("57014", "query timeout")),
            chunk = stream.receiver.recv() => chunk,
        };
        match chunk {
            Some(ResultChunk::Rows(rows)) => {
                for row in rows {
                    if result.rows.len() >= row_limit {
                        result.truncated = true;
                        break;
                    }
                    let size: usize = row.iter().map(cell_size).sum();
                    // Reserve JSON escaping and bytea expansion before allocating text values.
                    if size.saturating_mul(6).saturating_add(bytes) > BYTE_LIMIT {
                        result.truncated = true;
                        break;
                    }
                    let row = row
                        .iter()
                        .zip(&accepted.columns)
                        .map(|(cell, col)| {
                            modorch_fedengine_pg_compat::text_value_in_timezone(
                                cell,
                                col.data_type,
                                &timezone,
                            )
                        })
                        .collect::<Result<Vec<_>>>()?;
                    bytes += serde_json::to_vec(&row)
                        .map_err(|_| EngineError::new("XX000", "result encoding failed"))?
                        .len();
                    result.rows.push(row);
                }
            }
            Some(ResultChunk::Complete(c)) => {
                result.notices.extend(c.notices.into_iter().map(|(_, n)| n));
                break;
            }
            Some(ResultChunk::Error(e)) => return Err(e),
            None => {
                return Err(EngineError::new(
                    "58000",
                    "query stream closed without completion",
                ));
            }
        }
        if result.truncated {
            break;
        }
    }
    result.elapsed_ms = started.elapsed().as_millis() as u64;
    Ok(result)
}
fn cell_size(cell: &Cell) -> usize {
    match cell {
        Cell::Text(s) | Cell::Numeric(s) | Cell::NamedOid { name: s, .. } => s.len(),
        Cell::Bytes(b) => b.len().saturating_mul(2),
        Cell::Array { values, .. } => values
            .iter()
            .map(cell_size)
            .sum::<usize>()
            .saturating_add(values.len() * 4),
        _ => 64,
    }
}
async fn send(
    hub: &ExternalEventHub,
    r: QueryRequest,
) -> Result<std::sync::Arc<Result<QueryReply>>> {
    let timeout = r.deadline.saturating_duration_since(Instant::now());
    let cancel = r.cancel.clone();
    let hub_payload = r;
    let hub_options = modorch::MessageOptions {
        payload_bytes: Some(modorch_fedengine_core::HubPayloadBytes::hub_payload_bytes(
            &hub_payload,
        )),
        ..Default::default()
    };
    let ticket = hub
        .request::<_, Result<QueryReply>>(
            QUERY_TOPIC,
            Destination::Component(ComponentRef::module("query-coordinator")),
            hub_payload,
            hub_options,
        )
        .map_err(|_| EngineError::new("53300", "query admission unavailable"))?;
    tokio::select! {
        _ = cancel.cancelled() => Err(EngineError::new("57014", "query canceled")),
        reply = ticket.wait(timeout) => reply.map_err(|_| EngineError::new("57014", "query admission timeout")),
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn validates_ast_recursively() {
        for sql in [
            "SELECT 1",
            "WITH x AS (SELECT 1) SELECT * FROM x",
            "SELECT 'DELETE'",
            "VALUES (1)",
            "SHOW TIME ZONE",
            "SHOW timezone",
            "SHOW transaction_read_only",
            "SHOW server_version",
        ] {
            read_only(sql).unwrap();
        }
        for sql in [
            "DELETE FROM t",
            "SELECT 1; SELECT 2",
            "SET x=1",
            "SELECT * INTO t FROM s",
            "SELECT * FROM t FOR UPDATE",
            "WITH x AS (DELETE FROM t RETURNING *) SELECT * FROM x",
        ] {
            assert!(read_only(sql).is_err(), "{sql}");
        }
    }

    #[test]
    fn show_settings_cover_pg_browser_probes_and_reject_unknown() {
        let tz = modorch_fedengine_pg_compat::parse_session_timezone("Asia/Shanghai").unwrap();
        let eval = |sql: &str| {
            let stmt = modorch_fedengine_ddl::Analyzer::parse(sql)
                .unwrap()
                .remove(0);
            handle_show_statement(&stmt, &tz, Instant::now()).unwrap()
        };

        let tz_res = eval("SHOW TIME ZONE").unwrap();
        assert_eq!(tz_res.columns[0].name, "TimeZone");
        assert_eq!(tz_res.rows, vec![vec![Some("Asia/Shanghai".into())]]);

        assert_eq!(
            eval("SHOW transaction_read_only").unwrap().rows,
            vec![vec![Some("on".into())]]
        );
        assert_eq!(
            eval("SHOW default_transaction_read_only").unwrap().rows,
            vec![vec![Some("on".into())]]
        );
        assert_eq!(
            eval("SHOW transaction_isolation").unwrap().rows,
            vec![vec![Some("read committed".into())]]
        );
        assert_eq!(
            eval("SHOW server_version").unwrap().rows,
            vec![vec![Some(
                modorch_fedengine_pg_compat::SERVER_VERSION.into()
            )]]
        );
        assert_eq!(
            eval("SHOW client_encoding").unwrap().rows,
            vec![vec![Some("UTF8".into())]]
        );
        assert_eq!(
            eval("SHOW standard_conforming_strings").unwrap().rows,
            vec![vec![Some("on".into())]]
        );
        assert_eq!(
            eval("SHOW datestyle").unwrap().rows,
            vec![vec![Some("ISO, MDY".into())]]
        );
        assert_eq!(
            eval("SHOW integer_datetimes").unwrap().rows,
            vec![vec![Some("on".into())]]
        );
        assert_eq!(
            eval("SHOW search_path").unwrap().rows,
            vec![vec![Some("public".into())]]
        );

        let err = eval("SHOW nonexistent_guc").unwrap_err();
        assert_eq!(err.sqlstate, "42704");
    }
}
