//! 11-dialect single-source temporal pushdown rewriter.
//!
//! Converts PostgreSQL-compatible temporal expressions (`to_date`, `to_timestamp`,
//! `to_char`, `date_trunc`, `extract`, `date_part`, `timezone`, `AT TIME ZONE`)
//! on a single remote source into native `<ext>_query(<catalog>, <remote_sql>)`
//! pushdowns wrapped in outer DuckDB type-alignment projections. Falls back to
//! local DuckDB execution whenever formats, timezones, or shapes cannot match
//! PostgreSQL semantics safely.

use crate::Analyzer;
use chrono::{NaiveDate, NaiveDateTime, Timelike};
use modorch_fedengine_core::*;
use modorch_fedengine_pg_compat::{
    SessionTimeZone, parse_session_timezone, parse_timezone_literal_for_at_time_zone,
};
use sqlparser::ast::*;
use std::{
    collections::{BTreeMap, BTreeSet},
    ops::ControlFlow,
};

const FMT_YYYYMMDD: &str = "YYYYMMDD";
const FMT_YYYYMMDD_HYPHEN: &str = "YYYY-MM-DD";
const FMT_YYYYMMDD_SLASH: &str = "YYYY/MM/DD";
const FMT_YYYYMMDDHH24MISS: &str = "YYYYMMDDHH24MISS";
const FMT_YYYYMMDDHH24COLON: &str = "YYYY-MM-DD HH24:MI:SS";
const FMT_YYYYMM: &str = "YYYY-MM";
const FMT_HH24MISS: &str = "HH24:MI:SS";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DialectFamily {
    Postgres,
    MySql,
    StarRocks,
    Oracle,
    SqlServer,
    Dameng,
    Db2,
    Hana,
}

impl DialectFamily {
    pub(crate) fn from_kind(kind: DataSourceKind) -> Self {
        match kind {
            DataSourceKind::Postgres | DataSourceKind::Greenplum | DataSourceKind::Kingbasees => {
                Self::Postgres
            }
            DataSourceKind::Mysql | DataSourceKind::Mariadb => Self::MySql,
            DataSourceKind::Starrocks => Self::StarRocks,
            DataSourceKind::Oracle => Self::Oracle,
            DataSourceKind::Sqlserver => Self::SqlServer,
            DataSourceKind::Dameng => Self::Dameng,
            DataSourceKind::Db2 => Self::Db2,
            DataSourceKind::Hana => Self::Hana,
        }
    }

    fn table_function(self) -> &'static str {
        match self {
            Self::Postgres => "postgres_query",
            Self::MySql | Self::StarRocks => "mysql_query",
            Self::Oracle => "oracle_query",
            Self::SqlServer => "sqlserver_query",
            Self::Dameng | Self::Db2 | Self::Hana => "odbc_query",
        }
    }

    fn quote_ident(self, name: &str) -> String {
        match self {
            Self::MySql | Self::StarRocks => format!("`{}`", name.replace('`', "``")),
            Self::SqlServer => format!("[{}]", name.replace(']', "]]")),
            _ => format!("\"{}\"", name.replace('"', "\"\"")),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OuterColKind {
    PassThrough,
    Date,
    TimestamptzFromNaiveUtc,
    Timestamptz,
}

struct OuterCol {
    alias: String,
    kind: OuterColKind,
}

struct IntervalSpan {
    amount: i64,
    unit: &'static str,
}

struct Ctx<'a> {
    kind: DataSourceKind,
    family: DialectFamily,
    session_tz: &'a SessionTimeZone,
    mysql_tz_spec: String,
    mysql_tz_available: Option<bool>,
    windows_tz: String,
    star_target: bool,
    outer_cols: Vec<OuterCol>,
    col_case_by_relation: BTreeMap<String, BTreeMap<String, String>>,
    col_exact_by_relation: BTreeMap<String, BTreeSet<String>>,
    col_case_unqualified: BTreeMap<String, String>,
    col_exact_any: BTreeSet<String>,
    table_ref_case: BTreeMap<String, String>,
    tz_cols_by_relation: BTreeMap<String, BTreeSet<String>>,
    tz_cols_unqualified: BTreeSet<String>,
}

/// Curated IANA -> Microsoft Windows timezone mapping for SQL Server `AT TIME ZONE`.
pub fn lookup_windows_timezone(iana: &str) -> Option<&'static str> {
    match iana.trim().to_ascii_lowercase().as_str() {
        "utc" | "etc/utc" | "gmt" | "etc/gmt" | "z" => Some("UTC"),
        "asia/shanghai" | "asia/chongqing" | "asia/harbin" | "asia/urumqi" | "asia/hong_kong"
        | "asia/macau" | "prc" => Some("China Standard Time"),
        "asia/taipei" => Some("Taipei Standard Time"),
        "asia/singapore" | "asia/kuala_lumpur" => Some("Singapore Standard Time"),
        "asia/tokyo" => Some("Tokyo Standard Time"),
        "asia/seoul" => Some("Korea Standard Time"),
        "asia/kolkata" | "asia/calcutta" => Some("India Standard Time"),
        "asia/bangkok" | "asia/jakarta" => Some("SE Asia Standard Time"),
        "asia/dubai" => Some("Arabian Standard Time"),
        "europe/london" | "europe/dublin" => Some("GMT Standard Time"),
        "europe/paris" | "europe/madrid" | "europe/brussels" => Some("Romance Standard Time"),
        "europe/berlin" | "europe/amsterdam" | "europe/rome" | "europe/zurich"
        | "europe/stockholm" => Some("W. Europe Standard Time"),
        "europe/moscow" => Some("Russian Standard Time"),
        "america/new_york" | "america/toronto" => Some("Eastern Standard Time"),
        "america/chicago" => Some("Central Standard Time"),
        "america/denver" => Some("Mountain Standard Time"),
        "america/los_angeles" | "america/vancouver" => Some("Pacific Standard Time"),
        "america/sao_paulo" => Some("E. South America Standard Time"),
        "australia/sydney" | "australia/melbourne" => Some("AUS Eastern Standard Time"),
        "pacific/auckland" => Some("New Zealand Standard Time"),
        _ => None,
    }
}

/// Returns the non-UTC named IANA timezone if `sql` is eligible for MySQL-family
/// temporal pushdown and needs a runtime `CONVERT_TZ` probe.
pub fn needs_mysql_tz_probe(sql: &str, session_timezone: &str) -> Option<String> {
    let Ok(tz) = parse_session_timezone(session_timezone) else {
        return None;
    };
    if tz.is_utc || fixed_hour_offset_string(&tz).is_some() {
        return None;
    }
    let Ok(stmts) = Analyzer::parse(sql) else {
        return None;
    };
    if stmts.len() != 1 {
        return None;
    }
    let query = match &stmts[0] {
        Statement::Query(q) => q.as_ref(),
        Statement::Explain { statement, .. } => match statement.as_ref() {
            Statement::Query(q) => q.as_ref(),
            _ => return None,
        },
        _ => return None,
    };
    if query_contains_temporal_expr(query) && !query_only_uses_tz_independent_temporal(query) {
        let name = if !tz.display.trim().is_empty() {
            tz.display.trim().to_string()
        } else {
            tz.duckdb_zone.trim().to_string()
        };
        if !name.is_empty() && !name.eq_ignore_ascii_case("UTC") {
            return Some(name);
        }
    }
    None
}

/// Returns true when `sql` is a single-statement temporal pushdown candidate for Oracle/Dameng/DB2/HANA.
pub fn needs_temporal_case_probe(sql: &str) -> bool {
    let Ok(stmts) = Analyzer::parse(sql) else {
        return false;
    };
    if stmts.len() != 1 {
        return false;
    }
    let query = match &stmts[0] {
        Statement::Query(q) => q.as_ref(),
        Statement::Explain { statement, .. } => match statement.as_ref() {
            Statement::Query(q) => q.as_ref(),
            _ => return false,
        },
        _ => return false,
    };
    query_contains_temporal_expr(query)
}

fn query_only_uses_tz_independent_temporal(query: &Query) -> bool {
    let mut saw_to_date = false;
    let mut saw_tz_dependent = false;
    let _ = visit_expressions(query, |expr| match expr {
        Expr::AtTimeZone { .. } | Expr::Extract { .. } => {
            saw_tz_dependent = true;
            ControlFlow::Break(())
        }
        Expr::Function(f) => {
            if let Some(name) = unqualified_lower(&f.name) {
                match name.as_str() {
                    "to_date" => saw_to_date = true,
                    "timezone" | "to_timestamp" | "date_trunc" | "extract" | "date_part"
                    | "to_char" => {
                        saw_tz_dependent = true;
                        return ControlFlow::Break(());
                    }
                    _ => {}
                }
            }
            ControlFlow::Continue(())
        }
        _ => ControlFlow::Continue(()),
    });
    saw_to_date && !saw_tz_dependent
}

pub(crate) fn query_contains_temporal_expr(query: &Query) -> bool {
    visit_expressions(query, |expr| match expr {
        Expr::AtTimeZone { .. } | Expr::Extract { .. } => ControlFlow::Break(()),
        Expr::Function(f) => {
            if let Some(name) = unqualified_lower(&f.name)
                && matches!(
                    name.as_str(),
                    "to_date"
                        | "to_timestamp"
                        | "to_char"
                        | "date_trunc"
                        | "date_part"
                        | "extract"
                        | "timezone"
                )
            {
                return ControlFlow::Break(());
            }
            ControlFlow::Continue(())
        }
        _ => ControlFlow::Continue(()),
    })
    .is_break()
}

#[cfg(test)]
pub(crate) fn try_rewrite(
    query: &Query,
    source: &DataSourceDefinition,
    session_timezone_raw: &str,
    mysql_tz_available: Option<bool>,
) -> Result<Option<String>> {
    try_rewrite_with_cases(
        query,
        source,
        session_timezone_raw,
        mysql_tz_available,
        &BTreeMap::new(),
    )
}

#[cfg(test)]
pub(crate) fn try_rewrite_with_cases(
    query: &Query,
    source: &DataSourceDefinition,
    session_timezone_raw: &str,
    mysql_tz_available: Option<bool>,
    remote_table_columns: &BTreeMap<String, Vec<String>>,
) -> Result<Option<String>> {
    try_rewrite_with_cases_and_tz(
        query,
        source,
        session_timezone_raw,
        mysql_tz_available,
        remote_table_columns,
        &BTreeMap::new(),
    )
}

pub(crate) fn try_rewrite_with_cases_and_tz(
    query: &Query,
    source: &DataSourceDefinition,
    session_timezone_raw: &str,
    mysql_tz_available: Option<bool>,
    remote_table_columns: &BTreeMap<String, Vec<String>>,
    remote_tz_columns: &BTreeMap<String, BTreeSet<String>>,
) -> Result<Option<String>> {
    if !query_contains_temporal_expr(query) {
        return Ok(None);
    }
    let SetExpr::Select(select) = query.body.as_ref() else {
        return Ok(None);
    };
    if !is_single_source_select(query, &source.catalog_alias) || !supported_shape(query, select) {
        return Ok(None);
    }
    let Ok(session_tz) = parse_session_timezone(session_timezone_raw) else {
        return Ok(None);
    };
    let family = DialectFamily::from_kind(source.kind);
    let tz_independent = query_only_uses_tz_independent_temporal(query);

    let mysql_tz_spec = if matches!(family, DialectFamily::MySql | DialectFamily::StarRocks) {
        if tz_independent {
            resolve_mysql_tz_spec(&session_tz, mysql_tz_available).unwrap_or_default()
        } else {
            let Some(spec) = resolve_mysql_tz_spec(&session_tz, mysql_tz_available) else {
                return Ok(None);
            };
            spec
        }
    } else {
        String::new()
    };

    let windows_tz = if family == DialectFamily::SqlServer {
        if tz_independent {
            resolve_sqlserver_tz(&session_tz)
                .unwrap_or("UTC")
                .to_string()
        } else {
            let Some(win) = resolve_sqlserver_tz(&session_tz) else {
                return Ok(None);
            };
            win.to_string()
        }
    } else {
        String::new()
    };

    if family == DialectFamily::Db2
        && query_uses_to_timestamp(query)
        && !session_tz.is_utc
        && fixed_hour_offset_string(&session_tz).is_none()
    {
        return Ok(None);
    }

    let star_target = select.projection.iter().any(|p| {
        matches!(
            p,
            SelectItem::Wildcard(_) | SelectItem::QualifiedWildcard(_, _)
        )
    });
    let Some(outer_cols) = collect_outer_cols(select, family, &session_tz) else {
        return Ok(None);
    };
    let Some(outer_proj) = build_outer_projection(&outer_cols, star_target) else {
        return Ok(None);
    };

    let mut ctx = Ctx {
        kind: source.kind,
        family,
        session_tz: &session_tz,
        mysql_tz_spec,
        mysql_tz_available,
        windows_tz,
        star_target,
        outer_cols,
        col_case_by_relation: BTreeMap::new(),
        col_exact_by_relation: BTreeMap::new(),
        col_case_unqualified: BTreeMap::new(),
        col_exact_any: BTreeSet::new(),
        table_ref_case: BTreeMap::new(),
        tz_cols_by_relation: BTreeMap::new(),
        tz_cols_unqualified: BTreeSet::new(),
    };
    load_remote_column_cases(&mut ctx, select, remote_table_columns);
    load_remote_tz_columns(&mut ctx, select, remote_tz_columns);

    let Some(remote_sql) = render_select(&ctx, query, select) else {
        return Ok(None);
    };
    let _ = ctx.star_target;
    Ok(Some(format!(
        "SELECT {outer_proj} FROM {}({}, {})",
        family.table_function(),
        quote_literal(&source.catalog_alias),
        quote_literal(&remote_sql)
    )))
}

fn unqualified_lower(name: &ObjectName) -> Option<String> {
    let parts = name
        .0
        .iter()
        .map(|p| p.as_ident().map(|i| i.value.to_ascii_lowercase()))
        .collect::<Option<Vec<_>>>()?;
    match parts.as_slice() {
        [n] => Some(n.clone()),
        [s, n] if s == "pg_catalog" => Some(n.clone()),
        _ => None,
    }
}

fn sql_single_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "''"))
}

fn is_single_source_select(query: &Query, catalog: &str) -> bool {
    let SetExpr::Select(select) = query.body.as_ref() else {
        return false;
    };
    if query.with.is_some() || select.from.is_empty() {
        return false;
    }
    let mut count = 0usize;
    let mut star = false;
    for item in &select.projection {
        if matches!(
            item,
            SelectItem::Wildcard(_) | SelectItem::QualifiedWildcard(_, _)
        ) {
            star = true;
        }
    }
    let mut ok = true;
    let _ = visit_relations(select.as_ref(), |name| {
        let Some(parts) = crate::pushdown::object_parts_pub(name) else {
            ok = false;
            return ControlFlow::Break(());
        };
        if parts.len() == 3 && parts[0].eq_ignore_ascii_case(catalog) {
            count += 1;
            ControlFlow::Continue(())
        } else {
            ok = false;
            ControlFlow::Break(())
        }
    });
    if !ok || count == 0 || (count > 1 && star) {
        return false;
    }
    // Disallow nested subqueries for temporal single-source pushdown.
    visit_expressions(select.as_ref(), |e| match e {
        Expr::Subquery(_) | Expr::Exists { .. } | Expr::InSubquery { .. } => ControlFlow::Break(()),
        _ => ControlFlow::Continue(()),
    })
    .is_continue()
}

fn supported_shape(query: &Query, select: &Select) -> bool {
    if query.with.is_some()
        || !query.locks.is_empty()
        || query.for_clause.is_some()
        || query.fetch.is_some()
        || query.settings.is_some()
        || query.format_clause.is_some()
        || !query.pipe_operators.is_empty()
        || matches!(select.distinct, Some(Distinct::On(_)))
        || select.into.is_some()
        || !select.named_window.is_empty()
        || select.qualify.is_some()
        || !select.lateral_views.is_empty()
        || select.top.is_some()
        || !select.sort_by.is_empty()
    {
        return false;
    }
    match &select.group_by {
        GroupByExpr::All(_) => return false,
        GroupByExpr::Expressions(_, m) if !m.is_empty() => return false,
        _ => {}
    }
    for twj in &select.from {
        for join in &twj.joins {
            match &join.join_operator {
                JoinOperator::Join(JoinConstraint::On(_))
                | JoinOperator::Inner(JoinConstraint::On(_))
                | JoinOperator::Left(JoinConstraint::On(_))
                | JoinOperator::LeftOuter(JoinConstraint::On(_))
                | JoinOperator::Right(JoinConstraint::On(_))
                | JoinOperator::RightOuter(JoinConstraint::On(_)) => {}
                _ => return false,
            }
        }
    }
    if let Some(order_by) = &query.order_by {
        let OrderByKind::Expressions(exprs) = &order_by.kind else {
            return false;
        };
        if exprs.iter().any(|o| o.options.nulls_first.is_some()) {
            return false;
        }
    }
    let has_window = visit_expressions(select, |e| {
        if let Expr::Function(f) = e
            && (f.over.is_some()
                || !f.within_group.is_empty()
                || f.filter.is_some()
                || f.null_treatment.is_some())
        {
            return ControlFlow::Break(());
        }
        ControlFlow::Continue(())
    })
    .is_break();
    !has_window
}

fn query_uses_to_timestamp(query: &Query) -> bool {
    visit_expressions(query, |e| {
        if let Expr::Function(f) = e
            && unqualified_lower(&f.name).as_deref() == Some("to_timestamp")
            && positional_args(f).is_some_and(|a| a.len() == 2)
        {
            return ControlFlow::Break(());
        }
        ControlFlow::Continue(())
    })
    .is_break()
}

fn positional_args(f: &Function) -> Option<Vec<&Expr>> {
    let FunctionArguments::List(l) = &f.args else {
        return None;
    };
    if !l.clauses.is_empty() {
        return None;
    }
    let mut out = Vec::with_capacity(l.args.len());
    for a in &l.args {
        match a {
            FunctionArg::Unnamed(FunctionArgExpr::Expr(e)) => out.push(e),
            _ => return None,
        }
    }
    Some(out)
}

fn string_const(expr: &Expr) -> Option<String> {
    match expr {
        Expr::Value(v) => match &v.value {
            Value::SingleQuotedString(s) => Some(s.clone()),
            _ => None,
        },
        Expr::Cast {
            expr,
            data_type,
            kind: CastKind::Cast | CastKind::DoubleColon,
            ..
        } => {
            let tn = normalize_type_name(data_type);
            if matches!(tn.as_str(), "text" | "varchar" | "bpchar" | "char") {
                string_const(expr)
            } else {
                None
            }
        }
        _ => None,
    }
}

fn exact_pg_catalog_type_name(dt: &DataType) -> Option<String> {
    match dt {
        DataType::Custom(name, mods) if mods.is_empty() => match name.0.as_slice() {
            [ObjectNamePart::Identifier(id)] => {
                if id.quote_style.is_some() && id.value != id.value.to_ascii_lowercase() {
                    None
                } else {
                    Some(id.value.to_ascii_lowercase())
                }
            }
            [
                ObjectNamePart::Identifier(schema),
                ObjectNamePart::Identifier(id),
            ] => {
                let schema_ok = if schema.quote_style.is_some() {
                    schema.value == "pg_catalog"
                } else {
                    schema.value.eq_ignore_ascii_case("pg_catalog")
                };
                let id_ok = id.quote_style.is_none() || id.value == id.value.to_ascii_lowercase();
                (schema_ok && id_ok).then(|| id.value.to_ascii_lowercase())
            }
            _ => None,
        },
        _ => Some(normalize_type_name(dt)),
    }
}

fn normalize_type_name(dt: &DataType) -> String {
    dt.to_string()
        .to_ascii_lowercase()
        .trim_start_matches("pg_catalog.")
        .to_string()
}

fn fixed_hour_offset_string(tz: &SessionTimeZone) -> Option<String> {
    if tz.is_utc {
        return Some("+00:00".into());
    }
    let z = tz.duckdb_zone.trim();
    if let Some(rest) = z.strip_prefix("Etc/GMT") {
        if rest.is_empty() || rest == "+0" || rest == "-0" {
            return Some("+00:00".into());
        }
        let hours: i32 = rest.parse().ok()?;
        let east = -hours;
        return Some(if east >= 0 {
            format!("+{east:02}:00")
        } else {
            format!("-{:02}:00", -east)
        });
    }
    None
}

fn fixed_offset_seconds(tz: &SessionTimeZone) -> Option<i32> {
    if tz.is_utc {
        return Some(0);
    }
    let z = tz.duckdb_zone.trim();
    if let Some(rest) = z.strip_prefix("Etc/GMT") {
        if rest.is_empty() || rest == "+0" || rest == "-0" {
            return Some(0);
        }
        let hours: i32 = rest.parse().ok()?;
        return Some(-hours * 3600);
    }
    None
}

fn resolve_mysql_tz_spec(tz: &SessionTimeZone, mysql_tz_available: Option<bool>) -> Option<String> {
    if tz.is_utc {
        return Some("+00:00".into());
    }
    if let Some(off) = fixed_hour_offset_string(tz) {
        return Some(off);
    }
    let name = if !tz.display.trim().is_empty() {
        tz.display.trim()
    } else {
        tz.duckdb_zone.trim()
    };
    if name.eq_ignore_ascii_case("UTC") {
        return Some("+00:00".into());
    }
    if mysql_tz_available == Some(true) && !name.is_empty() {
        Some(name.to_string())
    } else {
        None
    }
}

fn resolve_sqlserver_tz(tz: &SessionTimeZone) -> Option<&'static str> {
    if tz.is_utc {
        return Some("UTC");
    }
    lookup_windows_timezone(&tz.display).or_else(|| lookup_windows_timezone(&tz.duckdb_zone))
}

fn pg_timezone_literal(tz: &SessionTimeZone) -> &str {
    if tz.is_utc {
        "UTC"
    } else if !tz.duckdb_zone.trim().is_empty() {
        tz.duckdb_zone.trim()
    } else {
        "UTC"
    }
}

fn oracle_timezone_literal(tz: &SessionTimeZone) -> Option<String> {
    if tz.is_utc {
        return Some("UTC".into());
    }
    if let Some(off) = fixed_hour_offset_string(tz) {
        return Some(off);
    }
    let z = tz.duckdb_zone.trim();
    if z.is_empty()
        || z.starts_with('+')
        || z.starts_with('-')
        || z.to_ascii_uppercase().starts_with("ETC/GMT")
    {
        return None;
    }
    Some(z.to_string())
}

fn dameng_timezone_literal(tz: &SessionTimeZone) -> Option<String> {
    if tz.is_utc {
        return Some("UTC".into());
    }
    fixed_hour_offset_string(tz)
}

fn hana_iana_timezone_literal(tz: &SessionTimeZone) -> Option<String> {
    if tz.is_utc {
        return Some("UTC".into());
    }
    if fixed_hour_offset_string(tz).is_some() {
        return None;
    }
    let z = tz.duckdb_zone.trim();
    if z.is_empty()
        || z.starts_with('+')
        || z.starts_with('-')
        || z.to_ascii_uppercase().starts_with("ETC/GMT")
    {
        return None;
    }
    Some(z.to_string())
}

fn register_fold_ident(map: &mut BTreeMap<String, String>, exact: &str) {
    let key = exact.to_ascii_lowercase();
    if let Some(prev) = map.get(&key) {
        if prev != exact {
            map.insert(key, String::new());
        }
        return;
    }
    map.insert(key, exact.to_string());
}

fn collect_select_relations<'a>(
    factor: &'a TableFactor,
    out: &mut Vec<(&'a ObjectName, Option<&'a str>)>,
) {
    match factor {
        TableFactor::Table { name, alias, .. } => {
            out.push((name, alias.as_ref().map(|a| a.name.value.as_str())));
        }
        TableFactor::NestedJoin {
            table_with_joins, ..
        } => {
            collect_select_relations(&table_with_joins.relation, out);
            for j in &table_with_joins.joins {
                collect_select_relations(&j.relation, out);
            }
        }
        _ => {}
    }
}

fn load_remote_column_cases(
    ctx: &mut Ctx<'_>,
    select: &Select,
    remote_table_columns: &BTreeMap<String, Vec<String>>,
) {
    if remote_table_columns.is_empty()
        || !matches!(
            ctx.family,
            DialectFamily::Oracle
                | DialectFamily::Dameng
                | DialectFamily::Db2
                | DialectFamily::Hana
        )
    {
        return;
    }
    let mut relations = Vec::new();
    for twj in &select.from {
        collect_select_relations(&twj.relation, &mut relations);
        for j in &twj.joins {
            collect_select_relations(&j.relation, &mut relations);
        }
    }
    for (name, alias) in relations {
        let Some(parts) = crate::pushdown::object_parts_pub(name) else {
            continue;
        };
        if parts.len() != 3 {
            continue;
        }
        let key = format!(
            "{}.{}",
            parts[1].to_ascii_lowercase(),
            parts[2].to_ascii_lowercase()
        );
        let Some(cols) = remote_table_columns.get(&key) else {
            continue;
        };
        let table = &parts[2];
        let mut rel_keys = vec![table.to_ascii_lowercase()];
        if let Some(a) = alias
            && !a.trim().is_empty()
        {
            rel_keys.push(a.trim().to_ascii_lowercase());
        } else {
            register_fold_ident(&mut ctx.table_ref_case, table);
        }
        for rk in rel_keys {
            let fold = ctx.col_case_by_relation.entry(rk.clone()).or_default();
            let exact = ctx.col_exact_by_relation.entry(rk).or_default();
            for col in cols {
                exact.insert(col.clone());
                register_fold_ident(fold, col);
            }
        }
        for col in cols {
            ctx.col_exact_any.insert(col.clone());
            register_fold_ident(&mut ctx.col_case_unqualified, col);
        }
    }
}

fn resolve_col_ident(ctx: &Ctx<'_>, qualifier: &str, col: &str) -> String {
    if ctx.col_case_unqualified.is_empty() {
        return col.to_string();
    }
    if !qualifier.is_empty() {
        let rel_key = qualifier.to_ascii_lowercase();
        if let Some(exact) = ctx.col_exact_by_relation.get(&rel_key)
            && exact.contains(col)
        {
            return col.to_string();
        }
        if let Some(fold) = ctx.col_case_by_relation.get(&rel_key)
            && let Some(resolved) = fold.get(&col.to_ascii_lowercase())
            && !resolved.is_empty()
        {
            return resolved.clone();
        }
        return col.to_string();
    }
    if ctx.col_exact_any.contains(col) {
        return col.to_string();
    }
    if let Some(resolved) = ctx.col_case_unqualified.get(&col.to_ascii_lowercase())
        && !resolved.is_empty()
    {
        return resolved.clone();
    }
    col.to_string()
}

fn resolve_table_ref_ident(ctx: &Ctx<'_>, qualifier: &str) -> String {
    if let Some(mapped) = ctx.table_ref_case.get(&qualifier.to_ascii_lowercase())
        && !mapped.is_empty()
    {
        return mapped.clone();
    }
    qualifier.to_string()
}

fn normalize_to_date_format(raw: &str) -> Option<&'static str> {
    match raw.to_ascii_uppercase().as_str() {
        FMT_YYYYMMDD => Some(FMT_YYYYMMDD),
        FMT_YYYYMMDD_HYPHEN => Some(FMT_YYYYMMDD_HYPHEN),
        FMT_YYYYMMDD_SLASH => Some(FMT_YYYYMMDD_SLASH),
        _ => None,
    }
}

fn normalize_to_timestamp_format(raw: &str) -> Option<&'static str> {
    match raw.to_ascii_uppercase().as_str() {
        FMT_YYYYMMDDHH24MISS => Some(FMT_YYYYMMDDHH24MISS),
        FMT_YYYYMMDDHH24COLON => Some(FMT_YYYYMMDDHH24COLON),
        _ => None,
    }
}

fn normalize_to_char_format(raw: &str) -> Option<&'static str> {
    match raw.to_ascii_uppercase().as_str() {
        FMT_YYYYMM => Some(FMT_YYYYMM),
        FMT_YYYYMMDD_HYPHEN => Some(FMT_YYYYMMDD_HYPHEN),
        FMT_YYYYMMDD => Some(FMT_YYYYMMDD),
        FMT_YYYYMMDDHH24COLON => Some(FMT_YYYYMMDDHH24COLON),
        FMT_YYYYMMDDHH24MISS => Some(FMT_YYYYMMDDHH24MISS),
        FMT_HH24MISS => Some(FMT_HH24MISS),
        _ => None,
    }
}

fn allowed_unit(raw: &str) -> Option<&'static str> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "year" => Some("year"),
        "month" => Some("month"),
        "day" => Some("day"),
        "hour" => Some("hour"),
        "minute" => Some("minute"),
        "second" => Some("second"),
        _ => None,
    }
}

fn parse_fixed_interval(expr: &Expr) -> Option<IntervalSpan> {
    let Expr::Interval(iv) = expr else {
        return None;
    };
    if iv.leading_field.is_some()
        || iv.last_field.is_some()
        || iv.fractional_seconds_precision.is_some()
    {
        return None;
    }
    let raw = string_const(&iv.value)?;
    let parts: Vec<&str> = raw.split_whitespace().collect();
    if parts.len() != 2 {
        return None;
    }
    let amount: i64 = parts[0].parse().ok()?;
    let unit = match parts[1].to_ascii_lowercase().as_str() {
        "day" | "days" | "d" => "day",
        "hour" | "hours" | "h" => "hour",
        "minute" | "minutes" | "min" | "mins" => "minute",
        "second" | "seconds" | "sec" | "secs" => "second",
        _ => return None,
    };
    Some(IntervalSpan { amount, unit })
}

fn extract_const_date(expr: &Expr) -> Option<String> {
    let Expr::Cast {
        expr: inner,
        data_type,
        kind: CastKind::Cast | CastKind::DoubleColon,
        ..
    } = expr
    else {
        return None;
    };
    if normalize_type_name(data_type) != "date" {
        return None;
    }
    let raw = string_const(inner)?;
    let trimmed = raw.trim();
    NaiveDate::parse_from_str(trimmed, "%Y-%m-%d").ok()?;
    Some(trimmed.to_string())
}

fn extract_const_timestamptz_utc(
    expr: &Expr,
    session_tz: &SessionTimeZone,
) -> Option<NaiveDateTime> {
    let Expr::Cast {
        expr: inner,
        data_type,
        kind: CastKind::Cast | CastKind::DoubleColon,
        ..
    } = expr
    else {
        return None;
    };
    let dt = normalize_type_name(data_type);
    if !matches!(dt.as_str(), "timestamptz" | "timestamp with time zone") {
        return None;
    }
    let raw = string_const(inner)?;
    let trimmed = raw.trim();
    // Try explicit RFC3339 / numeric offset first, then naive in session timezone.
    if let Ok(fixed) = chrono::DateTime::parse_from_str(trimmed, "%Y-%m-%d %H:%M:%S%.f%:z")
        .or_else(|_| chrono::DateTime::parse_from_rfc3339(trimmed))
    {
        return Some(fixed.naive_utc());
    }
    for fmt in ["%Y-%m-%d %H:%M:%S%.f", "%Y-%m-%d %H:%M:%S", "%Y-%m-%d"] {
        if let Ok(naive) = NaiveDateTime::parse_from_str(trimmed, fmt) {
            let micros = session_tz.local_naive_to_utc_micros(naive).ok()?;
            return chrono::DateTime::from_timestamp_micros(micros).map(|d| d.naive_utc());
        }
        if fmt == "%Y-%m-%d"
            && let Ok(date) = NaiveDate::parse_from_str(trimmed, fmt)
        {
            let naive = date.and_hms_opt(0, 0, 0)?;
            let micros = session_tz.local_naive_to_utc_micros(naive).ok()?;
            return chrono::DateTime::from_timestamp_micros(micros).map(|d| d.naive_utc());
        }
    }
    None
}

fn is_known_naive_temporal_expr(expr: &Expr) -> bool {
    match expr {
        Expr::Cast { data_type, .. } => {
            matches!(
                normalize_type_name(data_type).as_str(),
                "date" | "timestamp" | "timestamp without time zone"
            )
        }
        Expr::Function(f) => {
            let Some(name) = unqualified_lower(&f.name) else {
                return false;
            };
            let Some(args) = positional_args(f) else {
                return false;
            };
            match name.as_str() {
                "to_date" | "timezone" => args.len() == 2,
                "min" | "max" => args.len() == 1 && is_known_naive_temporal_expr(args[0]),
                "date_trunc" => args.len() == 2 && is_known_naive_temporal_expr(args[1]),
                "coalesce" => {
                    let mut saw = false;
                    for a in args {
                        if matches!(a, Expr::Value(v) if matches!(v.value, Value::Null)) {
                            continue;
                        }
                        if !is_known_naive_temporal_expr(a) {
                            return false;
                        }
                        saw = true;
                    }
                    saw
                }
                _ => false,
            }
        }
        Expr::BinaryOp {
            left,
            op: BinaryOperator::Plus | BinaryOperator::Minus,
            right,
        } if parse_fixed_interval(right).is_some() => is_known_naive_temporal_expr(left),
        Expr::Nested(inner) => is_known_naive_temporal_expr(inner),
        _ => false,
    }
}

fn load_remote_tz_columns(
    ctx: &mut Ctx<'_>,
    select: &Select,
    remote_tz_columns: &BTreeMap<String, BTreeSet<String>>,
) {
    if remote_tz_columns.is_empty() {
        return;
    }
    let mut relations = Vec::new();
    for twj in &select.from {
        collect_select_relations(&twj.relation, &mut relations);
        for j in &twj.joins {
            collect_select_relations(&j.relation, &mut relations);
        }
    }
    for (name, alias) in relations {
        let Some(parts) = crate::pushdown::object_parts_pub(name) else {
            continue;
        };
        if parts.len() != 3 {
            continue;
        }
        let key = format!(
            "{}.{}",
            parts[1].to_ascii_lowercase(),
            parts[2].to_ascii_lowercase()
        );
        let Some(tz_cols) = remote_tz_columns.get(&key) else {
            continue;
        };
        let mut rel_keys = vec![parts[2].to_ascii_lowercase()];
        if let Some(a) = alias
            && !a.trim().is_empty()
        {
            rel_keys.push(a.trim().to_ascii_lowercase());
        }
        for rk in rel_keys {
            let entry = ctx.tz_cols_by_relation.entry(rk).or_default();
            for col in tz_cols {
                entry.insert(col.to_ascii_lowercase());
            }
        }
        for col in tz_cols {
            ctx.tz_cols_unqualified.insert(col.to_ascii_lowercase());
        }
    }
}

fn is_known_timestamptz_column(ctx: &Ctx<'_>, expr: &Expr) -> bool {
    match expr {
        Expr::Identifier(id) => ctx
            .tz_cols_unqualified
            .contains(&id.value.to_ascii_lowercase()),
        Expr::CompoundIdentifier(parts) => match parts.as_slice() {
            [rel, col] => ctx
                .tz_cols_by_relation
                .get(&rel.value.to_ascii_lowercase())
                .is_some_and(|cols| cols.contains(&col.value.to_ascii_lowercase())),
            [_, _, rel, col] => ctx
                .tz_cols_by_relation
                .get(&rel.value.to_ascii_lowercase())
                .is_some_and(|cols| cols.contains(&col.value.to_ascii_lowercase())),
            _ => false,
        },
        _ => false,
    }
}

fn is_known_timestamptz_expr(ctx: &Ctx<'_>, expr: &Expr) -> bool {
    if extract_const_timestamptz_utc(expr, ctx.session_tz).is_some()
        || is_known_timestamptz_column(ctx, expr)
    {
        return true;
    }
    match expr {
        Expr::Function(f) => {
            let Some(name) = unqualified_lower(&f.name) else {
                return false;
            };
            let Some(args) = positional_args(f) else {
                return false;
            };
            match name.as_str() {
                "to_timestamp" => args.len() == 2,
                "min" | "max" => args.len() == 1 && is_known_timestamptz_expr(ctx, args[0]),
                "nullif" => args.len() == 2 && is_known_timestamptz_expr(ctx, args[0]),
                "coalesce" | "greatest" | "least" => {
                    let mut saw = false;
                    for a in args {
                        if matches!(a, Expr::Value(v) if matches!(v.value, Value::Null)) {
                            continue;
                        }
                        if !is_known_timestamptz_expr(ctx, a) {
                            return false;
                        }
                        saw = true;
                    }
                    saw
                }
                _ => false,
            }
        }
        Expr::Case {
            conditions,
            else_result,
            ..
        } => {
            let mut saw = false;
            for w in conditions {
                if matches!(w.result, Expr::Value(ref v) if matches!(v.value, Value::Null)) {
                    continue;
                }
                if !is_known_timestamptz_expr(ctx, &w.result) {
                    return false;
                }
                saw = true;
            }
            if let Some(el) = else_result
                && !matches!(el.as_ref(), Expr::Value(v) if matches!(v.value, Value::Null))
            {
                if !is_known_timestamptz_expr(ctx, el) {
                    return false;
                }
                saw = true;
            }
            saw
        }
        Expr::BinaryOp {
            left,
            op: BinaryOperator::Plus | BinaryOperator::Minus,
            right,
        } if parse_fixed_interval(right).is_some() => is_known_timestamptz_expr(ctx, left),
        Expr::Nested(inner) => is_known_timestamptz_expr(ctx, inner),
        _ => false,
    }
}

fn expr_contains_fallible_temporal_call(expr: &Expr) -> bool {
    visit_expressions(expr, |cur| {
        if let Expr::Function(f) = cur
            && let Some(name) = unqualified_lower(&f.name)
            && matches!(name.as_str(), "to_date" | "to_timestamp")
            && positional_args(f).is_some_and(|a| a.len() == 2)
        {
            return ControlFlow::Break(());
        }
        ControlFlow::Continue(())
    })
    .is_break()
}

#[allow(clippy::only_used_in_recursion)]
fn infer_outer_kind(
    expr: &Expr,
    family: DialectFamily,
    session_tz: &SessionTimeZone,
) -> Option<OuterColKind> {
    match expr {
        Expr::Function(f) => {
            let name = unqualified_lower(&f.name).unwrap_or_default();
            let args = positional_args(f).unwrap_or_default();
            match name.as_str() {
                "to_date" if args.len() == 2 => match family {
                    DialectFamily::Oracle
                    | DialectFamily::Dameng
                    | DialectFamily::Db2
                    | DialectFamily::Hana
                    | DialectFamily::SqlServer => Some(OuterColKind::Date),
                    _ => Some(OuterColKind::PassThrough),
                },
                "to_timestamp" if args.len() == 2 => match family {
                    DialectFamily::MySql
                    | DialectFamily::StarRocks
                    | DialectFamily::Db2
                    | DialectFamily::Hana => Some(OuterColKind::TimestamptzFromNaiveUtc),
                    DialectFamily::Oracle | DialectFamily::Dameng | DialectFamily::SqlServer => {
                        Some(OuterColKind::Timestamptz)
                    }
                    DialectFamily::Postgres => Some(OuterColKind::PassThrough),
                },
                "min" | "max" if args.len() == 1 => infer_outer_kind(args[0], family, session_tz),
                "date_trunc" if args.len() == 2 => {
                    let inner = infer_outer_kind(args[1], family, session_tz)?;
                    match inner {
                        OuterColKind::TimestamptzFromNaiveUtc => {
                            Some(OuterColKind::TimestamptzFromNaiveUtc)
                        }
                        OuterColKind::Timestamptz => None,
                        _ => Some(OuterColKind::PassThrough),
                    }
                }
                "coalesce" => {
                    let mut chosen = None;
                    for a in args {
                        if matches!(a, Expr::Value(v) if matches!(v.value, Value::Null)) {
                            continue;
                        }
                        let k = infer_outer_kind(a, family, session_tz)?;
                        if let Some(prev) = chosen {
                            if prev != k {
                                return None;
                            }
                        } else {
                            chosen = Some(k);
                        }
                    }
                    Some(chosen.unwrap_or(OuterColKind::PassThrough))
                }
                "to_char" | "extract" | "date_part" | "timezone" | "count" | "sum" | "avg" => {
                    Some(OuterColKind::PassThrough)
                }
                _ => {
                    if expr_contains_fallible_temporal_call(expr) {
                        None
                    } else {
                        Some(OuterColKind::PassThrough)
                    }
                }
            }
        }
        Expr::Cast { data_type, .. } => match normalize_type_name(data_type).as_str() {
            "date"
                if matches!(
                    family,
                    DialectFamily::Oracle
                        | DialectFamily::Dameng
                        | DialectFamily::Db2
                        | DialectFamily::Hana
                        | DialectFamily::SqlServer
                ) =>
            {
                Some(OuterColKind::Date)
            }
            "timestamptz" | "timestamp with time zone" => match family {
                DialectFamily::MySql
                | DialectFamily::StarRocks
                | DialectFamily::Db2
                | DialectFamily::Hana => Some(OuterColKind::TimestamptzFromNaiveUtc),
                DialectFamily::Oracle | DialectFamily::Dameng | DialectFamily::SqlServer => {
                    Some(OuterColKind::Timestamptz)
                }
                DialectFamily::Postgres => Some(OuterColKind::PassThrough),
            },
            _ => {
                if expr_contains_fallible_temporal_call(expr) {
                    None
                } else {
                    Some(OuterColKind::PassThrough)
                }
            }
        },
        Expr::BinaryOp {
            left,
            op: BinaryOperator::Plus | BinaryOperator::Minus,
            right,
        } if parse_fixed_interval(right).is_some() => infer_outer_kind(left, family, session_tz),
        Expr::Case {
            conditions,
            else_result,
            ..
        } => {
            let mut chosen = None;
            for cw in conditions {
                if matches!(&cw.result, Expr::Value(v) if matches!(v.value, Value::Null)) {
                    continue;
                }
                let k = infer_outer_kind(&cw.result, family, session_tz)?;
                if let Some(prev) = chosen {
                    if prev != k {
                        return None;
                    }
                } else {
                    chosen = Some(k);
                }
            }
            if let Some(el) = else_result
                && !matches!(el.as_ref(), Expr::Value(v) if matches!(v.value, Value::Null))
            {
                let k = infer_outer_kind(el, family, session_tz)?;
                if let Some(prev) = chosen {
                    if prev != k {
                        return None;
                    }
                } else {
                    chosen = Some(k);
                }
            }
            Some(chosen.unwrap_or(OuterColKind::PassThrough))
        }
        Expr::Nested(inner) => infer_outer_kind(inner, family, session_tz),
        _ => {
            if expr_contains_fallible_temporal_call(expr) {
                None
            } else {
                Some(OuterColKind::PassThrough)
            }
        }
    }
}

fn default_target_alias(expr: &Expr) -> String {
    match expr {
        Expr::Identifier(i) => i.value.clone(),
        Expr::CompoundIdentifier(p) => p.last().map(|i| i.value.clone()).unwrap_or_default(),
        Expr::Function(f) => unqualified_lower(&f.name).unwrap_or_else(|| "col".into()),
        Expr::Extract { .. } => "extract".into(),
        Expr::AtTimeZone { .. } => "timezone".into(),
        _ => "?column?".into(),
    }
}

fn collect_outer_cols(
    select: &Select,
    family: DialectFamily,
    session_tz: &SessionTimeZone,
) -> Option<Vec<OuterCol>> {
    let mut cols = Vec::with_capacity(select.projection.len());
    for (idx, item) in select.projection.iter().enumerate() {
        match item {
            SelectItem::Wildcard(_) | SelectItem::QualifiedWildcard(_, _) => {
                cols.push(OuterCol {
                    alias: "*".into(),
                    kind: OuterColKind::PassThrough,
                });
            }
            SelectItem::UnnamedExpr(expr) => {
                let kind = infer_outer_kind(expr, family, session_tz)?;
                let mut alias = default_target_alias(expr);
                if alias.is_empty() || alias == "?column?" {
                    alias = format!("c{idx}");
                }
                cols.push(OuterCol { alias, kind });
            }
            SelectItem::ExprWithAlias { expr, alias } => {
                let kind = infer_outer_kind(expr, family, session_tz)?;
                cols.push(OuterCol {
                    alias: alias.value.clone(),
                    kind,
                });
            }
            SelectItem::ExprWithAliases { .. } => return None,
        }
    }
    Some(cols)
}

fn build_outer_projection(cols: &[OuterCol], star: bool) -> Option<String> {
    if star || cols.is_empty() {
        return Some("*".into());
    }
    let mut counts: BTreeMap<String, usize> = BTreeMap::new();
    for c in cols {
        *counts.entry(c.alias.to_ascii_lowercase()).or_default() += 1;
    }
    if counts.values().any(|&n| n > 1) {
        return None;
    }
    let parts = cols
        .iter()
        .map(|c| {
            let quoted = quote_identifier(&c.alias);
            match c.kind {
                OuterColKind::Date => format!("CAST({quoted} AS DATE) AS {quoted}"),
                OuterColKind::TimestamptzFromNaiveUtc => {
                    format!("timezone('UTC', {quoted}) AS {quoted}")
                }
                OuterColKind::Timestamptz => format!("CAST({quoted} AS TIMESTAMPTZ) AS {quoted}"),
                OuterColKind::PassThrough => quoted,
            }
        })
        .collect::<Vec<_>>();
    Some(parts.join(", "))
}

fn render_select(ctx: &Ctx<'_>, query: &Query, select: &Select) -> Option<String> {
    let mut out = String::from("SELECT ");
    if matches!(select.distinct, Some(Distinct::Distinct)) {
        out.push_str("DISTINCT ");
    }
    let mut targets = Vec::with_capacity(select.projection.len());
    for (idx, item) in select.projection.iter().enumerate() {
        match item {
            SelectItem::Wildcard(_) => targets.push("*".into()),
            SelectItem::QualifiedWildcard(kind_q, _) => {
                let SelectItemQualifiedWildcardKind::ObjectName(q) = kind_q else {
                    return None;
                };
                let name = q.0.last()?.as_ident()?;
                targets.push(format!("{}.*", ctx.family.quote_ident(&name.value)));
            }
            SelectItem::ExprWithAliases { .. } => return None,
            SelectItem::UnnamedExpr(e) | SelectItem::ExprWithAlias { expr: e, .. } => {
                let rendered = render_expr(ctx, e)?;
                if matches!(item, SelectItem::Wildcard(_)) {
                    targets.push(rendered);
                } else {
                    let alias = ctx.outer_cols.get(idx)?.alias.as_str();
                    if ctx.family == DialectFamily::Oracle {
                        targets.push(format!("{rendered} {}", ctx.family.quote_ident(alias)));
                    } else {
                        targets.push(format!("{rendered} AS {}", ctx.family.quote_ident(alias)));
                    }
                }
            }
        }
    }
    out.push_str(&targets.join(", "));

    if !select.from.is_empty() {
        let mut froms = Vec::with_capacity(select.from.len());
        for twj in &select.from {
            froms.push(render_table_with_joins(ctx, twj)?);
        }
        out.push_str(" FROM ");
        out.push_str(&froms.join(", "));
    }
    if let Some(where_clause) = &select.selection {
        out.push_str(" WHERE ");
        out.push_str(&render_expr(ctx, where_clause)?);
    }
    if let GroupByExpr::Expressions(exprs, _) = &select.group_by
        && !exprs.is_empty()
    {
        let mut groups = Vec::with_capacity(exprs.len());
        for e in exprs {
            groups.push(render_expr(ctx, e)?);
        }
        out.push_str(" GROUP BY ");
        out.push_str(&groups.join(", "));
    }
    if let Some(having) = &select.having {
        out.push_str(" HAVING ");
        out.push_str(&render_expr(ctx, having)?);
    }
    if let Some(order_by) = &query.order_by
        && let OrderByKind::Expressions(exprs) = &order_by.kind
        && !exprs.is_empty()
    {
        if matches!(
            ctx.family,
            DialectFamily::MySql
                | DialectFamily::StarRocks
                | DialectFamily::SqlServer
                | DialectFamily::Hana
                | DialectFamily::Dameng
        ) {
            return None;
        }
        let mut sorts = Vec::with_capacity(exprs.len());
        for s in exprs {
            let mut item = render_expr(ctx, &s.expr)?;
            match s.options.asc {
                Some(true) => item.push_str(" ASC"),
                Some(false) => item.push_str(" DESC"),
                None => {}
            }
            sorts.push(item);
        }
        out.push_str(" ORDER BY ");
        out.push_str(&sorts.join(", "));
    }

    let (limit_val, offset_val) = extract_limit_offset(query)?;
    if limit_val.is_some() || offset_val.is_some() {
        match ctx.family {
            DialectFamily::Postgres => {
                if let Some(l) = limit_val {
                    out.push_str(&format!(" LIMIT {l}"));
                }
                if let Some(o) = offset_val {
                    out.push_str(&format!(" OFFSET {o}"));
                }
            }
            DialectFamily::MySql | DialectFamily::StarRocks | DialectFamily::Hana => {
                let l = limit_val?;
                out.push_str(&format!(" LIMIT {l}"));
                if let Some(o) = offset_val {
                    out.push_str(&format!(" OFFSET {o}"));
                }
            }
            DialectFamily::Oracle | DialectFamily::Dameng => {
                if offset_val.is_some() {
                    return None;
                }
                let l = limit_val?;
                out = format!("SELECT * FROM ({out}) WHERE ROWNUM <= {l}");
            }
            DialectFamily::Db2 => {
                if offset_val.is_some() {
                    return None;
                }
                let l = limit_val?;
                out.push_str(&format!(" FETCH FIRST {l} ROWS ONLY"));
            }
            DialectFamily::SqlServer => {
                let has_order = matches!(
                    &query.order_by,
                    Some(ob) if matches!(&ob.kind, OrderByKind::Expressions(v) if !v.is_empty())
                );
                if !has_order {
                    return None;
                }
                let o = offset_val.unwrap_or(0);
                out.push_str(&format!(" OFFSET {o} ROWS"));
                if let Some(l) = limit_val {
                    out.push_str(&format!(" FETCH NEXT {l} ROWS ONLY"));
                }
            }
        }
    }
    Some(out)
}

fn extract_limit_offset(query: &Query) -> Option<(Option<u64>, Option<u64>)> {
    let Some(lc) = &query.limit_clause else {
        return Some((None, None));
    };
    let LimitClause::LimitOffset {
        limit,
        offset,
        limit_by,
    } = lc
    else {
        return None;
    };
    if !limit_by.is_empty() {
        return None;
    }
    let parse_u64 = |e: &Expr| -> Option<u64> {
        let Expr::Value(v) = e else { return None };
        match &v.value {
            Value::Number(s, false) => s.parse().ok(),
            _ => None,
        }
    };
    let l = match limit {
        Some(e) => Some(parse_u64(e)?),
        None => None,
    };
    let o = match offset {
        Some(o) => Some(parse_u64(&o.value)?),
        None => None,
    };
    Some((l, o))
}

fn render_table_with_joins(ctx: &Ctx<'_>, twj: &TableWithJoins) -> Option<String> {
    let mut out = render_table_factor(ctx, &twj.relation)?;
    for j in &twj.joins {
        let kw = match &j.join_operator {
            JoinOperator::Join(_) | JoinOperator::Inner(_) => "INNER JOIN",
            JoinOperator::Left(_) | JoinOperator::LeftOuter(_) => "LEFT JOIN",
            JoinOperator::Right(_) | JoinOperator::RightOuter(_) => "RIGHT JOIN",
            _ => return None,
        };
        let on = match &j.join_operator {
            JoinOperator::Join(JoinConstraint::On(e))
            | JoinOperator::Inner(JoinConstraint::On(e))
            | JoinOperator::Left(JoinConstraint::On(e))
            | JoinOperator::LeftOuter(JoinConstraint::On(e))
            | JoinOperator::Right(JoinConstraint::On(e))
            | JoinOperator::RightOuter(JoinConstraint::On(e)) => render_expr(ctx, e)?,
            _ => return None,
        };
        let right = render_table_factor(ctx, &j.relation)?;
        out.push_str(&format!(" {kw} {right} ON {on}"));
    }
    Some(out)
}

fn render_table_factor(ctx: &Ctx<'_>, factor: &TableFactor) -> Option<String> {
    let TableFactor::Table {
        name,
        alias,
        args: None,
        version: None,
        partitions,
        ..
    } = factor
    else {
        return None;
    };
    if !partitions.is_empty() {
        return None;
    }
    let parts = crate::pushdown::object_parts_pub(name)?;
    if parts.len() != 3 {
        return None;
    }
    let table_sql = format!(
        "{}.{}",
        ctx.family.quote_ident(&parts[1]),
        ctx.family.quote_ident(&parts[2])
    );
    if let Some(a) = alias {
        if ctx.family == DialectFamily::Oracle {
            Some(format!(
                "{table_sql} {}",
                ctx.family.quote_ident(&a.name.value)
            ))
        } else {
            Some(format!(
                "{table_sql} AS {}",
                ctx.family.quote_ident(&a.name.value)
            ))
        }
    } else {
        Some(table_sql)
    }
}

fn render_expr(ctx: &Ctx<'_>, expr: &Expr) -> Option<String> {
    match expr {
        Expr::Identifier(i) => Some(
            ctx.family
                .quote_ident(&resolve_col_ident(ctx, "", &i.value)),
        ),
        Expr::CompoundIdentifier(parts) => {
            if parts.len() == 2 {
                let qual = resolve_table_ref_ident(ctx, &parts[0].value);
                let col = resolve_col_ident(ctx, &parts[0].value, &parts[1].value);
                Some(format!(
                    "{}.{}",
                    ctx.family.quote_ident(&qual),
                    ctx.family.quote_ident(&col)
                ))
            } else {
                None
            }
        }
        Expr::Value(v) => match &v.value {
            Value::Null => Some("NULL".into()),
            Value::Boolean(b) => Some(match ctx.family {
                DialectFamily::Oracle | DialectFamily::SqlServer => {
                    if *b { "1" } else { "0" }.into()
                }
                _ => if *b { "TRUE" } else { "FALSE" }.into(),
            }),
            Value::Number(n, false) => Some(n.clone()),
            Value::SingleQuotedString(s) => Some(sql_single_quote(s)),
            _ => None,
        },
        Expr::Nested(inner) => Some(format!("({})", render_expr(ctx, inner)?)),
        Expr::IsNull(inner) => Some(format!("({} IS NULL)", render_expr(ctx, inner)?)),
        Expr::IsNotNull(inner) => Some(format!("({} IS NOT NULL)", render_expr(ctx, inner)?)),
        Expr::InList {
            expr,
            list,
            negated,
        } => {
            if list.is_empty() {
                return None;
            }
            let l = render_expr(ctx, expr)?;
            let items = list
                .iter()
                .map(|i| render_expr(ctx, i))
                .collect::<Option<Vec<_>>>()?;
            let kw = if *negated { "NOT IN" } else { "IN" };
            Some(format!("({l} {kw} ({}))", items.join(", ")))
        }
        Expr::Between {
            expr,
            negated,
            low,
            high,
        } => {
            let e = render_expr(ctx, expr)?;
            let lo = render_expr(ctx, low)?;
            let hi = render_expr(ctx, high)?;
            let kw = if *negated { "NOT BETWEEN" } else { "BETWEEN" };
            Some(format!("({e} {kw} {lo} AND {hi})"))
        }
        Expr::Case {
            operand,
            conditions,
            else_result,
            ..
        } => {
            let mut s = String::from("CASE");
            if let Some(op) = operand {
                s.push(' ');
                s.push_str(&render_expr(ctx, op)?);
            }
            for cw in conditions {
                s.push_str(&format!(
                    " WHEN {} THEN {}",
                    render_expr(ctx, &cw.condition)?,
                    render_expr(ctx, &cw.result)?
                ));
            }
            if let Some(el) = else_result {
                s.push_str(&format!(" ELSE {}", render_expr(ctx, el)?));
            }
            s.push_str(" END");
            Some(s)
        }
        Expr::UnaryOp { op, expr } => {
            let inner = render_expr(ctx, expr)?;
            match op {
                UnaryOperator::Not => Some(format!("(NOT {inner})")),
                UnaryOperator::Minus => Some(format!("(-{inner})")),
                UnaryOperator::Plus => Some(format!("(+{inner})")),
                _ => None,
            }
        }
        Expr::BinaryOp { left, op, right } => {
            if matches!(op, BinaryOperator::Plus | BinaryOperator::Minus)
                && let Some(mut span) = parse_fixed_interval(right)
            {
                if *op == BinaryOperator::Minus {
                    span.amount = -span.amount;
                }
                let l = render_expr(ctx, left)?;
                return render_interval_add(ctx, &l, &span);
            }
            let sym = match op {
                BinaryOperator::Eq => "=",
                BinaryOperator::NotEq => "<>",
                BinaryOperator::Lt => "<",
                BinaryOperator::LtEq => "<=",
                BinaryOperator::Gt => ">",
                BinaryOperator::GtEq => ">=",
                BinaryOperator::And => "AND",
                BinaryOperator::Or => "OR",
                BinaryOperator::Plus => "+",
                BinaryOperator::Minus => "-",
                BinaryOperator::Multiply => "*",
                BinaryOperator::StringConcat
                    if !matches!(ctx.family, DialectFamily::MySql | DialectFamily::StarRocks) =>
                {
                    "||"
                }
                _ => return None,
            };
            Some(format!(
                "({} {sym} {})",
                render_expr(ctx, left)?,
                render_expr(ctx, right)?
            ))
        }
        Expr::Cast {
            expr: inner,
            data_type,
            kind: CastKind::Cast | CastKind::DoubleColon,
            ..
        } => render_cast(ctx, expr, inner, data_type),
        Expr::AtTimeZone {
            timestamp,
            time_zone,
        } => {
            let tz_raw = string_const(time_zone)?;
            render_timezone_conversion(ctx, &tz_raw, timestamp)
        }
        Expr::Extract {
            field, expr: inner, ..
        } => {
            let raw_unit = field.to_string();
            let unit = allowed_unit(&raw_unit)?;
            render_extract(ctx, unit, inner)
        }
        Expr::Function(f) => render_function(ctx, f),
        _ => None,
    }
}

fn render_cast(ctx: &Ctx<'_>, whole: &Expr, inner: &Expr, data_type: &DataType) -> Option<String> {
    if let Some(d) = extract_const_date(whole) {
        return Some(match ctx.family {
            DialectFamily::SqlServer => format!("CONVERT(date, {}, 23)", sql_single_quote(&d)),
            _ => format!("DATE {}", sql_single_quote(&d)),
        });
    }
    if let Some(ts_utc) = extract_const_timestamptz_utc(whole, ctx.session_tz) {
        let formatted = ts_utc.format("%Y-%m-%d %H:%M:%S%.f").to_string();
        let trimmed = formatted.trim_end_matches('0').trim_end_matches('.');
        return Some(match ctx.family {
            DialectFamily::Postgres => {
                format!(
                    "TIMESTAMPTZ {}",
                    sql_single_quote(&ts_utc.format("%Y-%m-%d %H:%M:%S%.f+00").to_string())
                )
            }
            DialectFamily::MySql
            | DialectFamily::StarRocks
            | DialectFamily::Db2
            | DialectFamily::Hana => format!("TIMESTAMP {}", sql_single_quote(trimmed)),
            DialectFamily::Oracle | DialectFamily::Dameng => {
                format!("FROM_TZ(TIMESTAMP {}, 'UTC')", sql_single_quote(trimmed))
            }
            DialectFamily::SqlServer => {
                if ts_utc.nanosecond() != 0 {
                    format!(
                        "CONVERT(datetime2(6), {}, 121) AT TIME ZONE 'UTC'",
                        sql_single_quote(trimmed)
                    )
                } else {
                    format!(
                        "CONVERT(datetime2(0), {}, 120) AT TIME ZONE 'UTC'",
                        sql_single_quote(&ts_utc.format("%Y-%m-%d %H:%M:%S").to_string())
                    )
                }
            }
        });
    }

    let tname = exact_pg_catalog_type_name(data_type)?;
    let inner_sql = render_expr(ctx, inner)?;
    match tname.as_str() {
        "text" | "varchar" => Some(match ctx.family {
            DialectFamily::Postgres => format!("CAST({inner_sql} AS TEXT)"),
            DialectFamily::MySql | DialectFamily::StarRocks => {
                format!("CAST({inner_sql} AS CHAR)")
            }
            DialectFamily::Oracle | DialectFamily::Dameng => {
                format!("CAST({inner_sql} AS VARCHAR2(4000))")
            }
            _ => format!("CAST({inner_sql} AS VARCHAR(4000))"),
        }),
        "int2" | "int4" | "int8" | "integer" | "bigint" | "numeric" | "decimal" | "float4"
        | "float8" | "double" | "date" => {
            if matches!(ctx.family, DialectFamily::MySql | DialectFamily::StarRocks) {
                return match tname.as_str() {
                    "date" => Some(format!("CAST({inner_sql} AS DATE)")),
                    _ => None,
                };
            }
            let sql_ty = match tname.as_str() {
                "int2" => "SMALLINT",
                "int4" | "integer" => "INTEGER",
                "int8" | "bigint" => {
                    if ctx.family == DialectFamily::Oracle {
                        return None;
                    }
                    "BIGINT"
                }
                "float4" => "REAL",
                "float8" | "double" => {
                    if matches!(
                        ctx.family,
                        DialectFamily::Oracle | DialectFamily::SqlServer | DialectFamily::Hana
                    ) {
                        return None;
                    }
                    "DOUBLE PRECISION"
                }
                "numeric" | "decimal" => {
                    if matches!(
                        ctx.family,
                        DialectFamily::Oracle
                            | DialectFamily::Dameng
                            | DialectFamily::SqlServer
                            | DialectFamily::Db2
                            | DialectFamily::Hana
                    ) {
                        return None;
                    }
                    if tname == "numeric" {
                        "NUMERIC"
                    } else {
                        "DECIMAL"
                    }
                }
                "date" => "DATE",
                _ => return None,
            };
            Some(format!("CAST({inner_sql} AS {sql_ty})"))
        }
        _ => None,
    }
}

fn render_interval_add(ctx: &Ctx<'_>, left: &str, span: &IntervalSpan) -> Option<String> {
    let n = span.amount;
    let u = span.unit.to_ascii_uppercase();
    match ctx.family {
        DialectFamily::Postgres => Some(format!("({left} + INTERVAL '{n} {}')", span.unit)),
        DialectFamily::MySql | DialectFamily::StarRocks => {
            Some(format!("DATE_ADD({left}, INTERVAL {n} {u})"))
        }
        DialectFamily::Oracle | DialectFamily::Dameng => {
            Some(format!("({left} + NUMTODSINTERVAL({n}, '{u}'))"))
        }
        DialectFamily::SqlServer => Some(format!("DATEADD({}, {n}, {left})", span.unit)),
        DialectFamily::Db2 => Some(format!("({left} + {n} {u}S)")),
        DialectFamily::Hana => match span.unit {
            "day" => Some(format!("ADD_DAYS({left}, {n})")),
            "hour" => Some(format!("ADD_SECONDS({left}, {})", n * 3600)),
            "minute" => Some(format!("ADD_SECONDS({left}, {})", n * 60)),
            "second" => Some(format!("ADD_SECONDS({left}, {n})")),
            _ => None,
        },
    }
}

fn render_function(ctx: &Ctx<'_>, f: &Function) -> Option<String> {
    let name = unqualified_lower(&f.name)?;
    if matches!(name.as_str(), "sum" | "count" | "max" | "min" | "avg") {
        let upper = name.to_ascii_uppercase();
        if upper == "AVG" && matches!(ctx.family, DialectFamily::SqlServer | DialectFamily::Db2) {
            return None;
        }
        if upper == "SUM" && matches!(ctx.family, DialectFamily::SqlServer | DialectFamily::Db2) {
            return None;
        }
        if let FunctionArguments::List(l) = &f.args {
            if l.args.len() == 1
                && matches!(l.args[0], FunctionArg::Unnamed(FunctionArgExpr::Wildcard))
            {
                return Some(format!("{upper}(*)"));
            }
            let distinct = match l.duplicate_treatment {
                Some(DuplicateTreatment::Distinct) => "DISTINCT ",
                None => "",
                _ => return None,
            };
            if l.args.len() == 1
                && let FunctionArg::Unnamed(FunctionArgExpr::Expr(e)) = &l.args[0]
            {
                return Some(format!("{upper}({distinct}{})", render_expr(ctx, e)?));
            }
        }
        return None;
    }

    let args = positional_args(f)?;
    if name == "coalesce" {
        if args.is_empty() {
            return None;
        }
        let rendered = args
            .iter()
            .map(|a| render_expr(ctx, a))
            .collect::<Option<Vec<_>>>()?;
        return Some(format!("COALESCE({})", rendered.join(", ")));
    }
    if args.len() != 2 {
        return None;
    }

    match name.as_str() {
        "to_date" => render_to_date(ctx, args[0], args[1]),
        "to_timestamp" => render_to_timestamp(ctx, args[0], args[1]),
        "timezone" => {
            let tz_raw = string_const(args[0])?;
            render_timezone_conversion(ctx, &tz_raw, args[1])
        }
        "date_trunc" => render_date_trunc(ctx, args[0], args[1]),
        "extract" | "date_part" => {
            let unit_raw = string_const(args[0])?;
            let unit = allowed_unit(&unit_raw)?;
            if name == "extract" {
                render_extract(ctx, unit, args[1])
            } else {
                render_date_part(ctx, unit, args[1])
            }
        }
        "to_char" => render_to_char(ctx, args[0], args[1]),
        _ => None,
    }
}

fn mysql_str_to_date_format(canon: &str) -> Option<&'static str> {
    match canon {
        FMT_YYYYMMDD => Some("%Y%m%d"),
        FMT_YYYYMMDD_HYPHEN => Some("%Y-%m-%d"),
        FMT_YYYYMMDD_SLASH => Some("%Y/%m/%d"),
        FMT_YYYYMMDDHH24MISS => Some("%Y%m%d%H%i%s"),
        FMT_YYYYMMDDHH24COLON => Some("%Y-%m-%d %H:%i:%s"),
        _ => None,
    }
}

fn mysql_date_format(canon: &str) -> Option<&'static str> {
    match canon {
        FMT_YYYYMM => Some("%Y-%m"),
        FMT_YYYYMMDD_HYPHEN => Some("%Y-%m-%d"),
        FMT_YYYYMMDD => Some("%Y%m%d"),
        FMT_YYYYMMDDHH24COLON => Some("%Y-%m-%d %H:%i:%s"),
        FMT_YYYYMMDDHH24MISS => Some("%Y%m%d%H%i%s"),
        FMT_HH24MISS => Some("%H:%i:%s"),
        _ => None,
    }
}

fn oracle_trunc_format(unit: &str) -> Option<&'static str> {
    match unit {
        "year" => Some("YYYY"),
        "month" => Some("MM"),
        "day" => Some("DD"),
        "hour" => Some("HH24"),
        "minute" => Some("MI"),
        "second" => Some(""),
        _ => None,
    }
}

fn sqlserver_to_char_format(canon: &str) -> Option<&'static str> {
    match canon {
        FMT_YYYYMM => Some("yyyy-MM"),
        FMT_YYYYMMDD_HYPHEN => Some("yyyy-MM-dd"),
        FMT_YYYYMMDD => Some("yyyyMMdd"),
        FMT_YYYYMMDDHH24COLON => Some("yyyy-MM-dd HH:mm:ss"),
        FMT_YYYYMMDDHH24MISS => Some("yyyyMMddHHmmss"),
        FMT_HH24MISS => Some("HH:mm:ss"),
        _ => None,
    }
}

fn render_to_date(ctx: &Ctx<'_>, val: &Expr, fmt: &Expr) -> Option<String> {
    let fmt_raw = string_const(fmt)?;
    let canon = normalize_to_date_format(&fmt_raw)?;
    let arg0 = render_expr(ctx, val)?;
    Some(match ctx.family {
        DialectFamily::Postgres => format!("to_date({arg0}, {})", sql_single_quote(canon)),
        DialectFamily::MySql | DialectFamily::StarRocks => {
            let mf = mysql_str_to_date_format(canon)?;
            format!("STR_TO_DATE({arg0}, {})", sql_single_quote(mf))
        }
        DialectFamily::Oracle | DialectFamily::Dameng | DialectFamily::Hana => {
            format!("TO_DATE({arg0}, {})", sql_single_quote(canon))
        }
        DialectFamily::Db2 => format!(
            "DATE(TIMESTAMP_FORMAT({arg0}, {}))",
            sql_single_quote(canon)
        ),
        DialectFamily::SqlServer => match canon {
            FMT_YYYYMMDD => format!("CONVERT(date, {arg0}, 112)"),
            FMT_YYYYMMDD_HYPHEN => format!("CONVERT(date, {arg0}, 23)"),
            FMT_YYYYMMDD_SLASH => format!("CONVERT(date, {arg0}, 111)"),
            _ => return None,
        },
    })
}

fn render_to_timestamp(ctx: &Ctx<'_>, val: &Expr, fmt: &Expr) -> Option<String> {
    let fmt_raw = string_const(fmt)?;
    let canon = normalize_to_timestamp_format(&fmt_raw)?;
    let arg0 = render_expr(ctx, val)?;
    match ctx.family {
        DialectFamily::Postgres => {
            let tz_lit = pg_timezone_literal(ctx.session_tz);
            Some(format!(
                "(to_timestamp({arg0}, {})::timestamp AT TIME ZONE {})",
                sql_single_quote(canon),
                sql_single_quote(tz_lit)
            ))
        }
        DialectFamily::MySql | DialectFamily::StarRocks => {
            let mf = mysql_str_to_date_format(canon)?;
            let parsed = format!("STR_TO_DATE({arg0}, {})", sql_single_quote(mf));
            if ctx.mysql_tz_spec == "+00:00" {
                Some(parsed)
            } else {
                Some(format!(
                    "CONVERT_TZ({parsed}, {}, '+00:00')",
                    sql_single_quote(&ctx.mysql_tz_spec)
                ))
            }
        }
        DialectFamily::Oracle => {
            let tz_lit = oracle_timezone_literal(ctx.session_tz)?;
            Some(format!(
                "FROM_TZ(TO_TIMESTAMP({arg0}, {}), {}) AT TIME ZONE 'UTC'",
                sql_single_quote(canon),
                sql_single_quote(&tz_lit)
            ))
        }
        DialectFamily::SqlServer => {
            let naive = match canon {
                FMT_YYYYMMDDHH24COLON => format!("CONVERT(datetime2(0), {arg0}, 120)"),
                FMT_YYYYMMDDHH24MISS => {
                    let iso = format!(
                        "STUFF(STUFF(STUFF(STUFF(STUFF({arg0}, 13, 0, ':'), 11, 0, ':'), 9, 0, ' '), 7, 0, '-'), 5, 0, '-')"
                    );
                    format!(
                        "CONVERT(datetime2(0), CASE WHEN LEN({arg0}) = 14 THEN {iso} ELSE 'INVALID' END, 120)"
                    )
                }
                _ => return None,
            };
            if ctx.windows_tz == "UTC" {
                Some(format!("{naive} AT TIME ZONE 'UTC'"))
            } else {
                Some(format!(
                    "{naive} AT TIME ZONE {} AT TIME ZONE 'UTC'",
                    sql_single_quote(&ctx.windows_tz)
                ))
            }
        }
        DialectFamily::Dameng => {
            let tz_lit = dameng_timezone_literal(ctx.session_tz)?;
            Some(format!(
                "FROM_TZ(TO_TIMESTAMP({arg0}, {}), {}) AT TIME ZONE 'UTC'",
                sql_single_quote(canon),
                sql_single_quote(&tz_lit)
            ))
        }
        DialectFamily::Db2 => {
            let base = format!("TIMESTAMP_FORMAT({arg0}, {})", sql_single_quote(canon));
            if ctx.session_tz.is_utc {
                Some(base)
            } else {
                let east = fixed_offset_seconds(ctx.session_tz)?;
                Some(format!("({base} - {east} SECONDS)"))
            }
        }
        DialectFamily::Hana => {
            let base = format!("TO_TIMESTAMP({arg0}, {})", sql_single_quote(canon));
            let tz_lit = hana_iana_timezone_literal(ctx.session_tz)?;
            if tz_lit == "UTC" {
                Some(base)
            } else {
                Some(format!("LOCALTOUTC({base}, {})", sql_single_quote(&tz_lit)))
            }
        }
    }
}

fn render_timezone_conversion(ctx: &Ctx<'_>, tz_raw: &str, expr: &Expr) -> Option<String> {
    if ctx.family == DialectFamily::Postgres {
        let _ = parse_timezone_literal_for_at_time_zone(tz_raw, false).ok()?;
        let arg = render_expr(ctx, expr)?;
        return Some(format!("({arg} AT TIME ZONE {})", sql_single_quote(tz_raw)));
    }
    if !is_known_timestamptz_expr(ctx, expr) {
        return None;
    }
    let arg = render_expr(ctx, expr)?;
    match ctx.family {
        DialectFamily::MySql | DialectFamily::StarRocks => {
            let parsed = parse_session_timezone(tz_raw).ok()?;
            let spec = resolve_mysql_tz_spec(&parsed, ctx.mysql_tz_available)?;
            Some(format!(
                "CONVERT_TZ({arg}, '+00:00', {})",
                sql_single_quote(&spec)
            ))
        }
        DialectFamily::Oracle => {
            let parsed = parse_session_timezone(tz_raw).ok()?;
            let tz_lit = oracle_timezone_literal(&parsed)?;
            Some(format!(
                "CAST(({arg} AT TIME ZONE {}) AS TIMESTAMP)",
                sql_single_quote(&tz_lit)
            ))
        }
        DialectFamily::SqlServer => {
            let win = lookup_windows_timezone(tz_raw)?;
            Some(format!(
                "CAST(({arg} AT TIME ZONE {}) AS datetime2(6))",
                sql_single_quote(win)
            ))
        }
        DialectFamily::Dameng => {
            let parsed = parse_session_timezone(tz_raw).ok()?;
            let tz_lit = dameng_timezone_literal(&parsed)?;
            Some(format!(
                "CAST(({arg} AT TIME ZONE {}) AS TIMESTAMP)",
                sql_single_quote(&tz_lit)
            ))
        }
        DialectFamily::Db2 => {
            let parsed = parse_session_timezone(tz_raw).ok()?;
            let east = fixed_offset_seconds(&parsed)?;
            Some(format!("({arg} + {east} SECONDS)"))
        }
        DialectFamily::Hana => {
            let parsed = parse_session_timezone(tz_raw).ok()?;
            let tz_lit = hana_iana_timezone_literal(&parsed)?;
            Some(format!("UTCTOLOCAL({arg}, {})", sql_single_quote(&tz_lit)))
        }
        DialectFamily::Postgres => unreachable!(),
    }
}

fn non_utc_requires_naive(ctx: &Ctx<'_>, expr: &Expr) -> bool {
    if is_known_timestamptz_expr(ctx, expr) {
        return true;
    }
    if ctx.session_tz.is_utc {
        return false;
    }
    match ctx.family {
        DialectFamily::MySql
        | DialectFamily::Oracle
        | DialectFamily::Dameng
        | DialectFamily::SqlServer => !is_known_naive_temporal_expr(expr),
        _ => false,
    }
}

fn render_date_trunc(ctx: &Ctx<'_>, unit_expr: &Expr, val: &Expr) -> Option<String> {
    let unit_raw = string_const(unit_expr)?;
    let unit = allowed_unit(&unit_raw)?;
    if ctx.family == DialectFamily::Postgres {
        let arg = render_expr(ctx, val)?;
        if !ctx.session_tz.is_utc {
            if ctx.kind == DataSourceKind::Greenplum || !is_known_timestamptz_expr(ctx, val) {
                return None;
            }
            return Some(format!(
                "date_trunc({}, {arg}, {})",
                sql_single_quote(unit),
                sql_single_quote(pg_timezone_literal(ctx.session_tz))
            ));
        }
        return Some(format!("date_trunc({}, {arg})", sql_single_quote(unit)));
    }
    if non_utc_requires_naive(ctx, val) {
        return None;
    }
    let arg = render_expr(ctx, val)?;
    match ctx.family {
        DialectFamily::StarRocks => Some(format!("DATE_TRUNC({}, {arg})", sql_single_quote(unit))),
        DialectFamily::MySql => Some(match unit {
            "year" => {
                format!("STR_TO_DATE(DATE_FORMAT({arg}, '%Y-01-01 00:00:00'), '%Y-%m-%d %H:%i:%s')")
            }
            "month" => {
                format!("STR_TO_DATE(DATE_FORMAT({arg}, '%Y-%m-01 00:00:00'), '%Y-%m-%d %H:%i:%s')")
            }
            "day" => {
                format!("STR_TO_DATE(DATE_FORMAT({arg}, '%Y-%m-%d 00:00:00'), '%Y-%m-%d %H:%i:%s')")
            }
            "hour" => {
                format!("STR_TO_DATE(DATE_FORMAT({arg}, '%Y-%m-%d %H:00:00'), '%Y-%m-%d %H:%i:%s')")
            }
            "minute" => {
                format!("STR_TO_DATE(DATE_FORMAT({arg}, '%Y-%m-%d %H:%i:00'), '%Y-%m-%d %H:%i:%s')")
            }
            "second" => {
                format!("STR_TO_DATE(DATE_FORMAT({arg}, '%Y-%m-%d %H:%i:%s'), '%Y-%m-%d %H:%i:%s')")
            }
            _ => return None,
        }),
        DialectFamily::Oracle | DialectFamily::Dameng => {
            if unit == "second" {
                Some(format!(
                    "TO_TIMESTAMP(TO_CHAR({arg}, 'YYYY-MM-DD HH24:MI:SS'), 'YYYY-MM-DD HH24:MI:SS')"
                ))
            } else {
                let fmt = oracle_trunc_format(unit)?;
                Some(format!("TRUNC({arg}, {})", sql_single_quote(fmt)))
            }
        }
        DialectFamily::Db2 => {
            let fmt = if unit == "second" {
                "SS"
            } else {
                oracle_trunc_format(unit)?
            };
            Some(format!("TRUNC_TIMESTAMP({arg}, {})", sql_single_quote(fmt)))
        }
        DialectFamily::Hana => Some(match unit {
            "year" => format!(
                "TO_TIMESTAMP(TO_VARCHAR({arg}, 'YYYY') || '-01-01 00:00:00', 'YYYY-MM-DD HH24:MI:SS')"
            ),
            "month" => format!(
                "TO_TIMESTAMP(TO_VARCHAR({arg}, 'YYYY-MM') || '-01 00:00:00', 'YYYY-MM-DD HH24:MI:SS')"
            ),
            "day" => format!(
                "TO_TIMESTAMP(TO_VARCHAR({arg}, 'YYYY-MM-DD') || ' 00:00:00', 'YYYY-MM-DD HH24:MI:SS')"
            ),
            "hour" => format!(
                "TO_TIMESTAMP(TO_VARCHAR({arg}, 'YYYY-MM-DD HH24') || ':00:00', 'YYYY-MM-DD HH24:MI:SS')"
            ),
            "minute" => format!(
                "TO_TIMESTAMP(TO_VARCHAR({arg}, 'YYYY-MM-DD HH24:MI') || ':00', 'YYYY-MM-DD HH24:MI:SS')"
            ),
            "second" => format!(
                "TO_TIMESTAMP(TO_VARCHAR({arg}, 'YYYY-MM-DD HH24:MI:SS'), 'YYYY-MM-DD HH24:MI:SS')"
            ),
            _ => return None,
        }),
        DialectFamily::SqlServer => {
            if unit == "second" {
                Some(format!(
                    "CONVERT(datetime2(0), CONVERT(varchar(19), {arg}, 120), 120)"
                ))
            } else {
                Some(format!("DATEADD({unit}, DATEDIFF({unit}, 0, {arg}), 0)"))
            }
        }
        DialectFamily::Postgres => unreachable!(),
    }
}

fn render_extract(ctx: &Ctx<'_>, unit: &str, val: &Expr) -> Option<String> {
    if unit == "second"
        && matches!(
            ctx.family,
            DialectFamily::MySql | DialectFamily::StarRocks | DialectFamily::SqlServer
        )
    {
        return None;
    }
    if ctx.family != DialectFamily::Postgres && non_utc_requires_naive(ctx, val) {
        return None;
    }
    let arg = render_expr(ctx, val)?;
    match ctx.family {
        DialectFamily::SqlServer => Some(format!("DATEPART({unit}, {arg})")),
        DialectFamily::Oracle if matches!(unit, "hour" | "minute" | "second") => Some(format!(
            "EXTRACT({} FROM CAST({arg} AS TIMESTAMP))",
            unit.to_ascii_uppercase()
        )),
        _ => Some(format!("EXTRACT({} FROM {arg})", unit.to_ascii_uppercase())),
    }
}

fn render_date_part(ctx: &Ctx<'_>, unit: &str, val: &Expr) -> Option<String> {
    if ctx.family == DialectFamily::Postgres {
        let arg = render_expr(ctx, val)?;
        return Some(format!("date_part({}, {arg})", sql_single_quote(unit)));
    }
    render_extract(ctx, unit, val)
}

fn render_to_char(ctx: &Ctx<'_>, val: &Expr, fmt: &Expr) -> Option<String> {
    let fmt_raw = string_const(fmt)?;
    let canon = normalize_to_char_format(&fmt_raw)?;
    if ctx.family == DialectFamily::Postgres {
        let arg = render_expr(ctx, val)?;
        if !ctx.session_tz.is_utc {
            if !is_known_timestamptz_expr(ctx, val) {
                return None;
            }
            return Some(format!(
                "to_char(({arg}) AT TIME ZONE {}, {})",
                sql_single_quote(pg_timezone_literal(ctx.session_tz)),
                sql_single_quote(canon)
            ));
        }
        return Some(format!("to_char({arg}, {})", sql_single_quote(canon)));
    }
    if non_utc_requires_naive(ctx, val) {
        return None;
    }
    let arg = render_expr(ctx, val)?;
    match ctx.family {
        DialectFamily::MySql | DialectFamily::StarRocks => {
            let mf = mysql_date_format(canon)?;
            Some(format!("DATE_FORMAT({arg}, {})", sql_single_quote(mf)))
        }
        DialectFamily::Oracle | DialectFamily::Dameng => {
            Some(format!("TO_CHAR({arg}, {})", sql_single_quote(canon)))
        }
        DialectFamily::Db2 => Some(format!(
            "VARCHAR_FORMAT({arg}, {})",
            sql_single_quote(canon)
        )),
        DialectFamily::Hana => Some(format!("TO_VARCHAR({arg}, {})", sql_single_quote(canon))),
        DialectFamily::SqlServer => {
            let sf = sqlserver_to_char_format(canon)?;
            Some(format!("FORMAT({arg}, {})", sql_single_quote(sf)))
        }
        DialectFamily::Postgres => unreachable!(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn source(kind: DataSourceKind, alias: &str) -> DataSourceDefinition {
        DataSourceDefinition {
            organization: None,
            id: DataSourceId(alias.into()),
            kind,
            catalog_alias: alias.into(),
            namespace: None,
            secret_ref: "ENV".into(),
            default_schema: "public".into(),
            read_only: true,
            ddl_enabled: false,
            allowed_schemas: vec!["public".into()],
            enabled: true,
        }
    }

    fn rewrite_one(
        sql: &str,
        src: &DataSourceDefinition,
        tz: &str,
        my_tz: Option<bool>,
    ) -> Option<String> {
        let mut stmts = Analyzer::parse(sql).unwrap();
        let Statement::Query(q) = stmts.remove(0) else {
            panic!()
        };
        try_rewrite(&q, src, tz, my_tz).unwrap()
    }

    #[test]
    fn pushes_temporal_functions_across_dialects_with_type_alignment() {
        let oracle = source(DataSourceKind::Oracle, "ora_src");
        let out = rewrite_one(
            "SELECT to_date(d_str, 'YYYY-MM-DD') AS d, to_timestamp(ts_str, 'YYYY-MM-DD HH24:MI:SS') AS ts FROM ora_src.hr.events",
            &oracle,
            "Asia/Shanghai",
            None,
        )
        .unwrap();
        assert!(out.contains("oracle_query('ora_src'"));
        assert!(out.contains("FROM_TZ(TO_TIMESTAMP"));
        assert!(out.contains("CAST(\"d\" AS DATE) AS \"d\""));
        assert!(out.contains("CAST(\"ts\" AS TIMESTAMPTZ) AS \"ts\""));

        let ss = source(DataSourceKind::Sqlserver, "ss_src");
        let out_ss = rewrite_one(
            "SELECT to_timestamp(ts_str, 'YYYYMMDDHH24MISS') AS ts FROM ss_src.dbo.events",
            &ss,
            "Asia/Shanghai",
            None,
        )
        .unwrap();
        assert!(out_ss.contains("sqlserver_query('ss_src'"));
        assert!(out_ss.contains("China Standard Time"));
        assert!(out_ss.contains("CASE WHEN LEN"));

        let db2 = source(DataSourceKind::Db2, "db2_src");
        let out_db2 = rewrite_one(
            "SELECT to_date(d_str, 'YYYY/MM/DD') AS d FROM db2_src.app.events",
            &db2,
            "UTC",
            None,
        )
        .unwrap();
        assert!(out_db2.contains("odbc_query('db2_src'"));
        assert!(out_db2.contains("DATE(TIMESTAMP_FORMAT"));

        // Dynamic format falls back locally cleanly.
        assert!(
            rewrite_one(
                "SELECT to_date(d_str, fmt_col) FROM ora_src.hr.events",
                &oracle,
                "UTC",
                None
            )
            .is_none()
        );
        // Unprobed named IANA TZ falls back on MySQL.
        let my = source(DataSourceKind::Mysql, "my_src");
        assert!(
            rewrite_one(
                "SELECT to_timestamp(ts_str, 'YYYY-MM-DD HH24:MI:SS') AS ts FROM my_src.erp.events",
                &my,
                "Asia/Shanghai",
                Some(false)
            )
            .is_none()
        );
        assert!(
            rewrite_one(
                "SELECT to_timestamp(ts_str, 'YYYY-MM-DD HH24:MI:SS') AS ts FROM my_src.erp.events",
                &my,
                "Asia/Shanghai",
                Some(true)
            )
            .is_some()
        );
        // Pure to_date bypasses timezone checks on MySQL and SQL Server.
        assert!(
            rewrite_one(
                "SELECT to_date(d_str, 'YYYY-MM-DD') AS d FROM my_src.erp.events",
                &my,
                "Asia/Shanghai",
                Some(false)
            )
            .is_some()
        );
        assert!(
            rewrite_one(
                "SELECT to_date(d_str, 'YYYY-MM-DD') AS d FROM ss_src.dbo.events",
                &ss,
                "Etc/GMT+5",
                None
            )
            .is_some()
        );

        // Dameng ORDER BY & DB2 SUM fall back; Dameng fixed offset normalizes to ±HH:00; HANA rejects fixed offsets; Oracle normalizes Etc/GMT+5 -> -05:00.
        let dm = source(DataSourceKind::Dameng, "dm_src");
        assert!(
            rewrite_one(
                "SELECT to_date(d_str, 'YYYY-MM-DD') AS d FROM dm_src.hr.events ORDER BY d",
                &dm,
                "UTC",
                None
            )
            .is_none()
        );
        let dm_fixed = rewrite_one(
            "SELECT to_timestamp(ts_str, 'YYYY-MM-DD HH24:MI:SS') AS ts FROM dm_src.hr.events",
            &dm,
            "Etc/GMT-8",
            None,
        )
        .unwrap();
        assert!(dm_fixed.contains("'+08:00'"), "{dm_fixed}");
        assert!(
            rewrite_one(
                "SELECT SUM(v), to_date(d_str, 'YYYY-MM-DD') AS d FROM db2_src.app.events GROUP BY d_str",
                &db2,
                "UTC",
                None
            )
            .is_none()
        );
        let hana = source(DataSourceKind::Hana, "hn_src");
        assert!(
            rewrite_one(
                "SELECT to_timestamp(ts_str, 'YYYY-MM-DD HH24:MI:SS') AS ts FROM hn_src.app.events",
                &hana,
                "+08:00",
                None
            )
            .is_none()
        );
        let ora_fixed = rewrite_one(
            "SELECT to_timestamp(ts_str, 'YYYY-MM-DD HH24:MI:SS') AS ts FROM ora_src.hr.events",
            &oracle,
            "Etc/GMT+5",
            None,
        )
        .unwrap();
        assert!(ora_fixed.contains("'-05:00'"), "{ora_fixed}");

        // Remote column casing preserves uppercase identifiers on Oracle/Dameng/DB2/HANA.
        let mut stmts = Analyzer::parse(
            "SELECT to_timestamp(ts_col, 'YYYY-MM-DD HH24:MI:SS') AS ts, to_date(d_col, 'YYYY-MM-DD') AS d FROM ora_src.hr.events",
        )
        .unwrap();
        let Statement::Query(q) = stmts.remove(0) else {
            panic!()
        };
        let mut cases = BTreeMap::new();
        cases.insert(
            "hr.events".to_string(),
            vec!["TS_COL".to_string(), "D_COL".to_string()],
        );
        let cased = try_rewrite_with_cases(&q, &oracle, "UTC", None, &cases)
            .unwrap()
            .unwrap();
        assert!(
            cased.contains("\"TS_COL\"") && cased.contains("\"D_COL\""),
            "{cased}"
        );

        // Duplicate aliases rejected even without outer casts.
        let dup_cols = vec![
            OuterCol {
                alias: "x".into(),
                kind: OuterColKind::PassThrough,
            },
            OuterCol {
                alias: "X".into(),
                kind: OuterColKind::PassThrough,
            },
        ];
        assert!(build_outer_projection(&dup_cols, false).is_none());

        // EXTRACT(SECOND ...) rejected on MySQL, StarRocks, SQL Server.
        let sr = source(DataSourceKind::Starrocks, "sr_src");
        for src in [&my, &sr, &ss] {
            assert!(
                rewrite_one(
                    &format!(
                        "SELECT EXTRACT(SECOND FROM ts_col) AS s FROM {}.s.events",
                        src.catalog_alias
                    ),
                    src,
                    "UTC",
                    None
                )
                .is_none(),
                "expected EXTRACT(SECOND) rejected for {:?}",
                src.kind
            );
        }

        // MySQL/StarRocks CAST(... AS int4) must NOT emit lossy CAST(... AS SIGNED).
        for src in [&my, &sr] {
            let out = rewrite_one(
                &format!(
                    "SELECT to_date(d_str, 'YYYY-MM-DD') AS d, CAST(n AS int4) AS ni FROM {}.erp.events",
                    src.catalog_alias
                ),
                src,
                "UTC",
                None,
            );
            assert!(
                out.is_none(),
                "expected no SIGNED cast for {:?}: {out:?}",
                src.kind
            );
        }

        // HANA bare numeric cast rejected.
        assert!(
            rewrite_one(
                "SELECT to_date(d_str, 'YYYY-MM-DD') AS d, CAST(n AS numeric) AS nn FROM hn_src.app.events",
                &hana,
                "UTC",
                None,
            )
            .is_none()
        );

        // TZ-aware remote column blocked for date_trunc/extract/to_char even in UTC.
        let mut tz_map = BTreeMap::new();
        tz_map.insert(
            "dbo.events".to_string(),
            BTreeSet::from(["ts_tz".to_string()]),
        );
        for qsql in [
            "SELECT date_trunc('day', ts_tz) AS d FROM ss_src.dbo.events",
            "SELECT EXTRACT(HOUR FROM ts_tz) AS h FROM ss_src.dbo.events",
            "SELECT to_char(ts_tz, 'YYYY-MM-DD') AS c FROM ss_src.dbo.events",
        ] {
            let mut stmts = Analyzer::parse(qsql).unwrap();
            let Statement::Query(q) = stmts.remove(0) else {
                panic!()
            };
            assert!(
                try_rewrite_with_cases_and_tz(&q, &ss, "UTC", None, &BTreeMap::new(), &tz_map)
                    .unwrap()
                    .is_none(),
                "expected UTC block on TZ-aware col: {qsql}"
            );
        }
        // SQL Server untyped column blocked in non-UTC session.
        assert!(
            rewrite_one(
                "SELECT date_trunc('day', ts_col) AS d FROM ss_src.dbo.events",
                &ss,
                "Asia/Shanghai",
                None,
            )
            .is_none()
        );
    }
}
