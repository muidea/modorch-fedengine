use crate::Analyzer;
use modorch_fedengine_contract::PgType;
use modorch_fedengine_core::*;
use sqlparser::{ast::*, dialect::PostgreSqlDialect, parser::Parser};
use std::{collections::BTreeMap, ops::ControlFlow};

fn parse_parameter_sql(sql: &str) -> Result<Vec<Statement>> {
    Analyzer::parse(sql).or_else(|_| {
        if sql.len() > 1024 * 1024 {
            return Err(EngineError::new("54000", "SQL exceeds 1 MiB limit"));
        }
        Parser::parse_sql(&PostgreSqlDialect {}, sql)
            .map_err(|_| EngineError::new("42601", "SQL syntax is outside the supported grammar"))
    })
}

pub fn is_bare_numeric_data_type(ty: &DataType) -> bool {
    match ty {
        DataType::Numeric(ExactNumberInfo::None) | DataType::Decimal(ExactNumberInfo::None) => true,
        DataType::Custom(name, modifiers) if modifiers.is_empty() => {
            let s = name.to_string().to_ascii_lowercase();
            matches!(
                s.as_str(),
                "numeric" | "decimal" | "pg_catalog.numeric" | "pg_catalog.decimal"
            )
        }
        _ => false,
    }
}

fn reindex_bypass(sql: &str) -> Result<Option<String>> {
    Ok(crate::analysis::parse_reindex_index(sql)?
        .map(|_| sql.trim().trim_end_matches(';').trim().to_string()))
}

/// Lower the parameters actually referenced by an execution plan to dense slots.
/// The returned zero-based indices address the original client parameter vector.
/// Client parameter discovery and validation must happen before this lowering.
pub fn compact_parameters(sql: &str) -> Result<(String, Vec<usize>)> {
    let mut statements = match parse_parameter_sql(sql) {
        Ok(s) => s,
        Err(err) => {
            if let Some(trimmed) = reindex_bypass(sql)? {
                return Ok((trimmed, vec![]));
            }
            return Err(err);
        }
    };
    if statements.len() != 1 {
        return Err(EngineError::unsupported("one SQL statement is required"));
    }
    // Validate the placeholder grammar and bound even when a caller has no types.
    parameter_hints(sql)?;
    let mut slots = std::collections::BTreeSet::new();
    let _ = visit_expressions(&statements, |e| {
        if let Expr::Value(v) = e
            && let Value::Placeholder(p) = &v.value
        {
            slots.insert(p[1..].parse::<usize>().expect("validated parameter") - 1);
        }
        ControlFlow::<()>::Continue(())
    });
    let slots = slots.into_iter().collect::<Vec<_>>();
    let _ = visit_expressions_mut(&mut statements, |e| {
        if let Expr::Value(v) = e
            && let Value::Placeholder(p) = &mut v.value
        {
            let original = p[1..].parse::<usize>().expect("validated parameter") - 1;
            *p = format!("${}", slots.binary_search(&original).unwrap() + 1);
        }
        ControlFlow::<()>::Continue(())
    });
    Ok((statements.remove(0).to_string(), slots))
}
/// Infer unspecified `$n` parameter types from SQL expression, predicate, and schema context.
///
/// Explicit entries in `existing` (from client Prepare OIDs or `$n::type` casts) are preserved.
/// Remaining `None` slots are filled from table/CTE/derived column types and operator/function
/// constraints; conflicting inferences for the same parameter return `42P18`.
pub fn infer_parameter_types(
    sql: &str,
    existing: &[Option<PgType>],
    table_columns: &BTreeMap<String, BTreeMap<String, PgType>>,
) -> Result<Vec<Option<PgType>>> {
    let mut inferred: Vec<Option<PgType>> = vec![None; existing.len()];
    if !existing.iter().any(Option::is_none) {
        return Ok(existing.to_vec());
    }
    let statements = parse_parameter_sql(sql)?;
    let empty_scope = ParamScope::new(table_columns);
    for stmt in &statements {
        infer_statement(stmt, &empty_scope, &mut inferred)?;
    }
    let mut out = Vec::with_capacity(existing.len());
    for (orig, ctx) in existing.iter().zip(inferred.into_iter()) {
        out.push(orig.or(ctx));
    }
    Ok(out)
}

struct ParamScope<'a> {
    tables: &'a BTreeMap<String, BTreeMap<String, PgType>>,
    ctes: BTreeMap<String, BTreeMap<String, PgType>>,
    relations: BTreeMap<String, BTreeMap<String, PgType>>,
    unqualified: BTreeMap<String, Option<PgType>>,
    parent: Option<&'a ParamScope<'a>>,
}

impl<'a> ParamScope<'a> {
    fn new(tables: &'a BTreeMap<String, BTreeMap<String, PgType>>) -> Self {
        Self {
            tables,
            ctes: BTreeMap::new(),
            relations: BTreeMap::new(),
            unqualified: BTreeMap::new(),
            parent: None,
        }
    }

    fn child(&'a self) -> Self {
        Self {
            tables: self.tables,
            ctes: BTreeMap::new(),
            relations: BTreeMap::new(),
            unqualified: BTreeMap::new(),
            parent: Some(self),
        }
    }

    fn add_relation(&mut self, key: String, cols: BTreeMap<String, PgType>) {
        for (col, ty) in &cols {
            match self.unqualified.get(col) {
                None => {
                    self.unqualified.insert(col.clone(), Some(*ty));
                }
                Some(Some(existing)) if *existing == *ty => {}
                Some(_) => {
                    self.unqualified.insert(col.clone(), None);
                }
            }
        }
        self.relations.insert(key, cols);
    }

    fn lookup_cte(&self, name: &str) -> Option<BTreeMap<String, PgType>> {
        if let Some(c) = self.ctes.get(name) {
            return Some(c.clone());
        }
        self.parent.and_then(|p| p.lookup_cte(name))
    }

    fn lookup_table_cols(&self, name: &ObjectName) -> Option<BTreeMap<String, PgType>> {
        let parts: Vec<String> = name
            .0
            .iter()
            .filter_map(|p| match p {
                ObjectNamePart::Identifier(i) => Some(i.value.clone()),
                _ => None,
            })
            .collect();
        if parts.len() == 1
            && let Some(cte) = self.lookup_cte(&parts[0].to_ascii_lowercase())
        {
            return Some(cte);
        }
        let quoted = parts
            .iter()
            .map(|p| quote_identifier(p))
            .collect::<Vec<_>>()
            .join(".");
        if let Some(cols) = self.tables.get(&quoted) {
            return Some(cols.clone());
        }
        let raw_key = name.to_string();
        if let Some(cols) = self.tables.get(&raw_key) {
            return Some(cols.clone());
        }
        let lower_quoted = quoted.to_ascii_lowercase();
        self.tables
            .iter()
            .find(|(k, _)| k.to_ascii_lowercase() == lower_quoted)
            .map(|(_, v)| v.clone())
    }

    fn resolve_unqualified(&self, col: &str) -> Option<PgType> {
        let key = col.to_ascii_lowercase();
        if let Some(entry) = self.unqualified.get(&key) {
            return *entry;
        }
        self.parent.and_then(|p| p.resolve_unqualified(&key))
    }

    fn resolve_qualified(&self, qualifier: &str, col: &str) -> Option<PgType> {
        let q_key = qualifier.to_ascii_lowercase();
        let c_key = col.to_ascii_lowercase();
        if let Some(cols) = self.relations.get(&q_key)
            && let Some(ty) = cols.get(&c_key)
        {
            return Some(*ty);
        }
        self.parent
            .and_then(|p| p.resolve_qualified(&q_key, &c_key))
    }
}

fn parse_pg_placeholder(s: &str) -> Option<usize> {
    s.strip_prefix('$')?
        .parse::<usize>()
        .ok()
        .and_then(|n| n.checked_sub(1))
}

fn record_inferred(inferred: &mut [Option<PgType>], idx: usize, ty: PgType) -> Result<()> {
    let Some(slot) = inferred.get_mut(idx) else {
        return Ok(());
    };
    match *slot {
        None => *slot = Some(ty),
        Some(existing) => {
            *slot = Some(merge_pg_types(existing, ty)?);
        }
    }
    Ok(())
}

fn merge_pg_types(a: PgType, b: PgType) -> Result<PgType> {
    if a == b {
        return Ok(a);
    }
    match (a, b) {
        (PgType::Int2, PgType::Int4 | PgType::Int8)
        | (PgType::Int4 | PgType::Int8, PgType::Int2) => {
            Ok(if a == PgType::Int8 || b == PgType::Int8 {
                PgType::Int8
            } else {
                PgType::Int4
            })
        }
        (PgType::Int4, PgType::Int8) | (PgType::Int8, PgType::Int4) => Ok(PgType::Int8),
        (PgType::Int2 | PgType::Int4 | PgType::Int8, PgType::Numeric)
        | (PgType::Numeric, PgType::Int2 | PgType::Int4 | PgType::Int8) => Ok(PgType::Numeric),
        (PgType::Float4, PgType::Float8) | (PgType::Float8, PgType::Float4) => Ok(PgType::Float8),
        (
            PgType::Int2 | PgType::Int4 | PgType::Int8 | PgType::Numeric,
            PgType::Float4 | PgType::Float8,
        )
        | (
            PgType::Float4 | PgType::Float8,
            PgType::Int2 | PgType::Int4 | PgType::Int8 | PgType::Numeric,
        ) => Ok(PgType::Float8),
        (PgType::Date, PgType::Timestamp | PgType::Timestamptz)
        | (PgType::Timestamp | PgType::Timestamptz, PgType::Date) => Ok(b.max_temporal(a)),
        (PgType::Timestamp, PgType::Timestamptz) | (PgType::Timestamptz, PgType::Timestamp) => {
            Ok(PgType::Timestamptz)
        }
        _ => Err(EngineError::new(
            "42P18",
            "parameter type cannot be determined due to conflicting contexts",
        )),
    }
}

trait TemporalMerge {
    fn max_temporal(self, other: Self) -> Self;
}
impl TemporalMerge for PgType {
    fn max_temporal(self, other: Self) -> Self {
        match (self, other) {
            (PgType::Timestamptz, _) | (_, PgType::Timestamptz) => PgType::Timestamptz,
            (PgType::Timestamp, _) | (_, PgType::Timestamp) => PgType::Timestamp,
            _ => self,
        }
    }
}

fn data_type_to_pg_type(dt: &DataType) -> Option<PgType> {
    let normalized = dt.to_string().to_ascii_lowercase();
    let trimmed = normalized
        .strip_prefix("pg_catalog.")
        .unwrap_or(&normalized)
        .trim();
    if trimmed.ends_with("[]") {
        let inner = trimmed.trim_end_matches("[]").trim();
        return Some(match inner {
            "bool" | "boolean" => PgType::Catalog(1000),
            "bytea" => PgType::Catalog(1001),
            "int2" | "smallint" => PgType::Catalog(1005),
            "int4" | "int" | "integer" => PgType::Catalog(1007),
            "int8" | "bigint" => PgType::Catalog(1016),
            "float4" | "real" => PgType::Catalog(1021),
            "float8" | "double precision" => PgType::Catalog(1022),
            "text" | "varchar" | "character varying" => PgType::Catalog(1009),
            "numeric" | "decimal" => PgType::Catalog(1231),
            "date" => PgType::Catalog(1182),
            "timestamp" | "timestamp without time zone" => PgType::Catalog(1115),
            "timestamptz" | "timestamp with time zone" => PgType::Catalog(1185),
            "uuid" => PgType::Catalog(2951),
            _ => return None,
        });
    }
    Some(match trimmed {
        "bool" | "boolean" => PgType::Bool,
        "bytea" => PgType::Bytea,
        "int2" | "smallint" => PgType::Int2,
        "int4" | "int" | "integer" => PgType::Int4,
        "int8" | "bigint" => PgType::Int8,
        "float4" | "real" => PgType::Float4,
        "float8" | "double precision" => PgType::Float8,
        "text" | "varchar" | "character varying" | "char" | "character" | "name" => PgType::Text,
        "date" => PgType::Date,
        "time" | "time without time zone" => PgType::Time,
        "timetz" | "time with time zone" => PgType::Timetz,
        "timestamp" | "timestamp without time zone" => PgType::Timestamp,
        "timestamptz" | "timestamp with time zone" => PgType::Timestamptz,
        "interval" => PgType::Interval,
        "uuid" => PgType::Uuid,
        "json" => PgType::Json,
        "jsonb" => PgType::Catalog(3802),
        "point" => PgType::Point,
        n if n.starts_with("numeric") || n.starts_with("decimal") || n.starts_with("dec") => {
            PgType::Numeric
        }
        n if n.starts_with("varchar(")
            || n.starts_with("character varying(")
            || n.starts_with("char(") =>
        {
            PgType::Text
        }
        _ => return None,
    })
}

fn infer_statement(
    stmt: &Statement,
    scope: &ParamScope<'_>,
    inferred: &mut [Option<PgType>],
) -> Result<()> {
    match stmt {
        Statement::Query(query) => {
            infer_query(query, scope, inferred)?;
        }
        Statement::Explain { statement, .. } => {
            infer_statement(statement, scope, inferred)?;
        }
        _ => {}
    }
    Ok(())
}

fn infer_query(
    query: &Query,
    outer: &ParamScope<'_>,
    inferred: &mut [Option<PgType>],
) -> Result<Vec<(Option<String>, Option<PgType>)>> {
    let mut scope = outer.child();
    if let Some(with) = &query.with {
        for cte in &with.cte_tables {
            let cte_cols = infer_query(&cte.query, &scope, inferred)?;
            let mut col_map = BTreeMap::new();
            for (idx, (alias_name, ty)) in cte_cols.into_iter().enumerate() {
                let Some(ty) = ty else { continue };
                let col_name = cte
                    .alias
                    .columns
                    .get(idx)
                    .map(|c| c.name.value.to_ascii_lowercase())
                    .or(alias_name);
                if let Some(name) = col_name {
                    col_map.insert(name, ty);
                }
            }
            scope
                .ctes
                .insert(cte.alias.name.value.to_ascii_lowercase(), col_map);
        }
    }

    let out_cols = infer_set_expr(&query.body, &scope, inferred)?;

    if let Some(order_by) = &query.order_by
        && let OrderByKind::Expressions(exprs) = &order_by.kind
    {
        for obe in exprs {
            infer_expr(&obe.expr, None, &scope, inferred)?;
        }
    }
    if let Some(limit_clause) = &query.limit_clause {
        match limit_clause {
            LimitClause::LimitOffset { limit, offset, .. } => {
                if let Some(l) = limit {
                    infer_expr(l, Some(PgType::Int8), &scope, inferred)?;
                }
                if let Some(o) = offset {
                    infer_expr(&o.value, Some(PgType::Int8), &scope, inferred)?;
                }
            }
            LimitClause::OffsetCommaLimit { offset, limit } => {
                infer_expr(offset, Some(PgType::Int8), &scope, inferred)?;
                infer_expr(limit, Some(PgType::Int8), &scope, inferred)?;
            }
        }
    }
    Ok(out_cols)
}

fn infer_set_expr(
    body: &SetExpr,
    outer: &ParamScope<'_>,
    inferred: &mut [Option<PgType>],
) -> Result<Vec<(Option<String>, Option<PgType>)>> {
    match body {
        SetExpr::Select(select) => infer_select(select, outer, inferred),
        SetExpr::Query(inner) => infer_query(inner, outer, inferred),
        SetExpr::SetOperation { left, right, .. } => {
            let l_cols = infer_set_expr(left, outer, inferred)?;
            let r_cols = infer_set_expr(right, outer, inferred)?;
            let l_exprs = projected_exprs(left);
            let r_exprs = projected_exprs(right);
            for idx in 0..l_cols.len().min(r_cols.len()) {
                let lt = l_cols[idx].1;
                let rt = r_cols[idx].1;
                if let (None, Some(ty), Some(le)) = (lt, rt, l_exprs.get(idx)) {
                    infer_expr(le, Some(ty), outer, inferred)?;
                } else if let (Some(ty), None, Some(re)) = (lt, rt, r_exprs.get(idx)) {
                    infer_expr(re, Some(ty), outer, inferred)?;
                }
            }
            Ok(l_cols
                .into_iter()
                .zip(r_cols)
                .map(|((ln, lt), (_, rt))| (ln, lt.or(rt)))
                .collect())
        }
        SetExpr::Values(values) => {
            for row in &values.rows {
                for expr in &row.content {
                    infer_expr(expr, None, outer, inferred)?;
                }
            }
            Ok(vec![])
        }
        _ => Ok(vec![]),
    }
}

fn projected_exprs(body: &SetExpr) -> Vec<&Expr> {
    match body {
        SetExpr::Select(select) => select
            .projection
            .iter()
            .filter_map(|item| match item {
                SelectItem::UnnamedExpr(e) | SelectItem::ExprWithAlias { expr: e, .. } => Some(e),
                _ => None,
            })
            .collect(),
        SetExpr::Query(q) => projected_exprs(&q.body),
        SetExpr::SetOperation { left, .. } => projected_exprs(left),
        _ => vec![],
    }
}

fn bind_table_factor(
    factor: &TableFactor,
    scope: &mut ParamScope<'_>,
    inferred: &mut [Option<PgType>],
) -> Result<()> {
    match factor {
        TableFactor::Table { name, alias, .. } => {
            if let Some(cols) = scope.lookup_table_cols(name) {
                let bind_name = alias
                    .as_ref()
                    .map(|a| a.name.value.to_ascii_lowercase())
                    .or_else(|| {
                        name.0.last().and_then(|p| match p {
                            ObjectNamePart::Identifier(i) => Some(i.value.to_ascii_lowercase()),
                            _ => None,
                        })
                    });
                if let Some(key) = bind_name {
                    scope.add_relation(key, cols);
                }
            }
        }
        TableFactor::Derived {
            subquery, alias, ..
        } => {
            let cols_vec = infer_query(subquery, scope, inferred)?;
            if let Some(a) = alias {
                let mut col_map = BTreeMap::new();
                for (idx, (cname, ty)) in cols_vec.into_iter().enumerate() {
                    let Some(ty) = ty else { continue };
                    let key = a
                        .columns
                        .get(idx)
                        .map(|c| c.name.value.to_ascii_lowercase())
                        .or(cname);
                    if let Some(k) = key {
                        col_map.insert(k, ty);
                    }
                }
                scope.add_relation(a.name.value.to_ascii_lowercase(), col_map);
            }
        }
        TableFactor::NestedJoin {
            table_with_joins, ..
        } => {
            bind_table_with_joins(table_with_joins, scope, inferred)?;
        }
        _ => {}
    }
    Ok(())
}

fn bind_table_with_joins(
    twj: &TableWithJoins,
    scope: &mut ParamScope<'_>,
    inferred: &mut [Option<PgType>],
) -> Result<()> {
    bind_table_factor(&twj.relation, scope, inferred)?;
    for join in &twj.joins {
        bind_table_factor(&join.relation, scope, inferred)?;
    }
    Ok(())
}

fn join_constraint(op: &JoinOperator) -> Option<&JoinConstraint> {
    match op {
        JoinOperator::Join(c)
        | JoinOperator::Inner(c)
        | JoinOperator::Left(c)
        | JoinOperator::LeftOuter(c)
        | JoinOperator::Right(c)
        | JoinOperator::RightOuter(c)
        | JoinOperator::FullOuter(c)
        | JoinOperator::CrossJoin(c)
        | JoinOperator::Semi(c)
        | JoinOperator::LeftSemi(c)
        | JoinOperator::RightSemi(c)
        | JoinOperator::Anti(c)
        | JoinOperator::LeftAnti(c)
        | JoinOperator::RightAnti(c)
        | JoinOperator::StraightJoin(c) => Some(c),
        _ => None,
    }
}

fn infer_select(
    select: &Select,
    outer: &ParamScope<'_>,
    inferred: &mut [Option<PgType>],
) -> Result<Vec<(Option<String>, Option<PgType>)>> {
    let mut scope = outer.child();
    for twj in &select.from {
        bind_table_with_joins(twj, &mut scope, inferred)?;
    }
    for twj in &select.from {
        for join in &twj.joins {
            if let Some(JoinConstraint::On(expr)) = join_constraint(&join.join_operator) {
                infer_expr(expr, Some(PgType::Bool), &scope, inferred)?;
            }
        }
    }
    if let Some(selection) = &select.selection {
        infer_expr(selection, Some(PgType::Bool), &scope, inferred)?;
    }
    if let GroupByExpr::Expressions(exprs, _) = &select.group_by {
        for expr in exprs {
            infer_expr(expr, None, &scope, inferred)?;
        }
    }
    if let Some(having) = &select.having {
        infer_expr(having, Some(PgType::Bool), &scope, inferred)?;
    }
    if let Some(qualify) = &select.qualify {
        infer_expr(qualify, Some(PgType::Bool), &scope, inferred)?;
    }

    let mut projected = Vec::new();
    for item in &select.projection {
        match item {
            SelectItem::UnnamedExpr(expr) => {
                infer_expr(expr, None, &scope, inferred)?;
                let name = match expr {
                    Expr::Identifier(i) => Some(i.value.to_ascii_lowercase()),
                    Expr::CompoundIdentifier(p) => p.last().map(|i| i.value.to_ascii_lowercase()),
                    _ => None,
                };
                projected.push((name, expr_type(expr, &scope)));
            }
            SelectItem::ExprWithAlias { expr, alias } => {
                infer_expr(expr, None, &scope, inferred)?;
                projected.push((
                    Some(alias.value.to_ascii_lowercase()),
                    expr_type(expr, &scope),
                ));
            }
            _ => {}
        }
    }
    Ok(projected)
}

fn expr_type_inner(
    expr: &Expr,
    scope: &ParamScope<'_>,
    include_text_literal: bool,
) -> Option<PgType> {
    match expr {
        Expr::Identifier(i) => scope.resolve_unqualified(&i.value),
        Expr::CompoundIdentifier(parts) => {
            if parts.len() >= 2 {
                scope
                    .resolve_qualified(&parts[parts.len() - 2].value, &parts[parts.len() - 1].value)
            } else {
                parts
                    .first()
                    .and_then(|i| scope.resolve_unqualified(&i.value))
            }
        }
        Expr::Nested(inner) => expr_type_inner(inner, scope, include_text_literal),
        Expr::Cast { data_type, .. } => data_type_to_pg_type(data_type),
        Expr::TypedString(ts) => data_type_to_pg_type(&ts.data_type),
        Expr::Value(v) => match &v.value {
            Value::Boolean(_) => Some(PgType::Bool),
            Value::Number(s, _) => {
                if s.contains('.') || s.contains('e') || s.contains('E') {
                    Some(PgType::Numeric)
                } else if s.parse::<i32>().is_ok() {
                    Some(PgType::Int4)
                } else {
                    Some(PgType::Int8)
                }
            }
            Value::SingleQuotedString(_) if include_text_literal => Some(PgType::Text),
            _ => None,
        },
        Expr::UnaryOp { op, expr } => match op {
            UnaryOperator::Not => Some(PgType::Bool),
            UnaryOperator::Plus | UnaryOperator::Minus => {
                expr_type_inner(expr, scope, include_text_literal)
            }
            _ => None,
        },
        Expr::BinaryOp { left, op, right } => match op {
            BinaryOperator::And
            | BinaryOperator::Or
            | BinaryOperator::Xor
            | BinaryOperator::Eq
            | BinaryOperator::NotEq
            | BinaryOperator::Lt
            | BinaryOperator::LtEq
            | BinaryOperator::Gt
            | BinaryOperator::GtEq
            | BinaryOperator::Spaceship
            | BinaryOperator::PGRegexMatch
            | BinaryOperator::PGRegexIMatch
            | BinaryOperator::PGRegexNotMatch
            | BinaryOperator::PGRegexNotIMatch => Some(PgType::Bool),
            BinaryOperator::StringConcat => Some(PgType::Text),
            BinaryOperator::Plus
            | BinaryOperator::Minus
            | BinaryOperator::Multiply
            | BinaryOperator::Divide
            | BinaryOperator::Modulo => {
                let lt = expr_type_inner(left, scope, include_text_literal);
                let rt = expr_type_inner(right, scope, include_text_literal);
                match (lt, rt) {
                    (Some(a), Some(b)) => merge_pg_types(a, b).ok().or(Some(a)),
                    (a, b) => a.or(b),
                }
            }
            _ => None,
        },
        Expr::IsNull(_)
        | Expr::IsNotNull(_)
        | Expr::IsTrue(_)
        | Expr::IsNotTrue(_)
        | Expr::IsFalse(_)
        | Expr::IsNotFalse(_)
        | Expr::IsUnknown(_)
        | Expr::IsNotUnknown(_)
        | Expr::IsDistinctFrom(_, _)
        | Expr::IsNotDistinctFrom(_, _)
        | Expr::InList { .. }
        | Expr::InSubquery { .. }
        | Expr::Between { .. }
        | Expr::Like { .. }
        | Expr::ILike { .. }
        | Expr::SimilarTo { .. }
        | Expr::AnyOp { .. }
        | Expr::AllOp { .. }
        | Expr::Exists { .. } => Some(PgType::Bool),
        Expr::Case {
            conditions,
            else_result,
            ..
        } => {
            for c in conditions {
                if let Some(ty) = expr_type_inner(&c.result, scope, include_text_literal) {
                    return Some(ty);
                }
            }
            else_result
                .as_ref()
                .and_then(|e| expr_type_inner(e, scope, include_text_literal))
        }
        Expr::Function(f) => {
            let fname = f
                .name
                .0
                .last()
                .and_then(|p| match p {
                    ObjectNamePart::Identifier(i) => Some(i.value.to_ascii_lowercase()),
                    _ => None,
                })
                .unwrap_or_default();
            match fname.as_str() {
                "count" => Some(PgType::Int8),
                "length" | "char_length" | "character_length" | "octet_length" | "strpos" => {
                    Some(PgType::Int4)
                }
                "lower" | "upper" | "btrim" | "ltrim" | "rtrim" | "trim" | "substr"
                | "substring" | "to_char" | "concat" | "concat_ws" | "replace" | "split_part"
                | "regexp_replace" | "pg_typeof" => Some(PgType::Text),
                "json_build_object" => Some(PgType::Json),
                "now" | "current_timestamp" => Some(PgType::Timestamptz),
                "current_date" => Some(PgType::Date),
                "avg" => Some(PgType::Numeric),
                "coalesce" | "nullif" | "sum" | "min" | "max" => {
                    if let FunctionArguments::List(list) = &f.args {
                        for arg in &list.args {
                            if let FunctionArg::Unnamed(FunctionArgExpr::Expr(e)) = arg
                                && let Some(ty) = expr_type_inner(e, scope, include_text_literal)
                            {
                                return Some(ty);
                            }
                        }
                    }
                    None
                }
                _ => None,
            }
        }
        Expr::Array(arr) => {
            let elem_ty = arr
                .elem
                .iter()
                .find_map(|e| expr_type_inner(e, scope, include_text_literal))?;
            array_pg_type(elem_ty)
        }
        _ => None,
    }
}

fn expr_type(expr: &Expr, scope: &ParamScope<'_>) -> Option<PgType> {
    expr_type_inner(expr, scope, false).or_else(|| expr_type_inner(expr, scope, true))
}

fn strong_expr_type(expr: &Expr, scope: &ParamScope<'_>) -> Option<PgType> {
    expr_type_inner(expr, scope, false)
}

fn array_pg_type(elem: PgType) -> Option<PgType> {
    Some(match elem {
        PgType::Bool => PgType::Catalog(1000),
        PgType::Bytea => PgType::Catalog(1001),
        PgType::Int2 => PgType::Catalog(1005),
        PgType::Int4 => PgType::Catalog(1007),
        PgType::Int8 => PgType::Catalog(1016),
        PgType::Float4 => PgType::Catalog(1021),
        PgType::Float8 => PgType::Catalog(1022),
        PgType::Text => PgType::Catalog(1009),
        PgType::Numeric => PgType::Catalog(1231),
        PgType::Date => PgType::Catalog(1182),
        PgType::Timestamp => PgType::Catalog(1115),
        PgType::Timestamptz => PgType::Catalog(1185),
        PgType::Uuid => PgType::Catalog(2951),
        _ => return None,
    })
}

fn infer_expr(
    expr: &Expr,
    expected: Option<PgType>,
    scope: &ParamScope<'_>,
    inferred: &mut [Option<PgType>],
) -> Result<()> {
    match expr {
        Expr::Value(v) => {
            if let Value::Placeholder(s) = &v.value
                && let Some(idx) = parse_pg_placeholder(s)
                && let Some(ty) = expected
            {
                record_inferred(inferred, idx, ty)?;
            }
        }
        Expr::Nested(inner) => infer_expr(inner, expected, scope, inferred)?,
        Expr::Cast {
            expr: inner,
            data_type,
            ..
        } => {
            let target = data_type_to_pg_type(data_type);
            infer_expr(inner, target, scope, inferred)?;
        }
        Expr::UnaryOp { op, expr: inner } => match op {
            UnaryOperator::Not => infer_expr(inner, Some(PgType::Bool), scope, inferred)?,
            UnaryOperator::Plus | UnaryOperator::Minus => {
                infer_expr(inner, expected, scope, inferred)?
            }
            _ => infer_expr(inner, None, scope, inferred)?,
        },
        Expr::BinaryOp { left, op, right } => match op {
            BinaryOperator::And | BinaryOperator::Or | BinaryOperator::Xor => {
                infer_expr(left, Some(PgType::Bool), scope, inferred)?;
                infer_expr(right, Some(PgType::Bool), scope, inferred)?;
            }
            BinaryOperator::StringConcat => {
                infer_expr(left, Some(PgType::Text), scope, inferred)?;
                infer_expr(right, Some(PgType::Text), scope, inferred)?;
            }
            BinaryOperator::PGRegexMatch
            | BinaryOperator::PGRegexIMatch
            | BinaryOperator::PGRegexNotMatch
            | BinaryOperator::PGRegexNotIMatch => {
                infer_expr(left, Some(PgType::Text), scope, inferred)?;
                infer_expr(right, Some(PgType::Text), scope, inferred)?;
            }
            BinaryOperator::Eq
            | BinaryOperator::NotEq
            | BinaryOperator::Lt
            | BinaryOperator::LtEq
            | BinaryOperator::Gt
            | BinaryOperator::GtEq
            | BinaryOperator::Spaceship => {
                let lt = strong_expr_type(left, scope).or_else(|| expr_type(left, scope));
                let rt = strong_expr_type(right, scope).or_else(|| expr_type(right, scope));
                infer_expr(left, rt, scope, inferred)?;
                infer_expr(right, lt, scope, inferred)?;
            }
            BinaryOperator::Plus
            | BinaryOperator::Minus
            | BinaryOperator::Multiply
            | BinaryOperator::Divide
            | BinaryOperator::Modulo => {
                let lt = strong_expr_type(left, scope).or(expected);
                let rt = strong_expr_type(right, scope).or(expected);
                let target_left = rt.filter(|t| {
                    !matches!(
                        (op, t),
                        (
                            BinaryOperator::Plus | BinaryOperator::Minus,
                            PgType::Date | PgType::Timestamp | PgType::Timestamptz
                        )
                    )
                });
                let target_right = lt.filter(|t| {
                    !matches!(
                        (op, t),
                        (
                            BinaryOperator::Plus | BinaryOperator::Minus,
                            PgType::Date | PgType::Timestamp | PgType::Timestamptz
                        )
                    )
                });
                infer_expr(left, target_left, scope, inferred)?;
                infer_expr(right, target_right, scope, inferred)?;
            }
            _ => {
                infer_expr(left, None, scope, inferred)?;
                infer_expr(right, None, scope, inferred)?;
            }
        },
        Expr::IsDistinctFrom(left, right) | Expr::IsNotDistinctFrom(left, right) => {
            let lt = strong_expr_type(left, scope).or_else(|| expr_type(left, scope));
            let rt = strong_expr_type(right, scope).or_else(|| expr_type(right, scope));
            infer_expr(left, rt, scope, inferred)?;
            infer_expr(right, lt, scope, inferred)?;
        }
        Expr::Like {
            expr: target,
            pattern,
            escape_char,
            ..
        }
        | Expr::ILike {
            expr: target,
            pattern,
            escape_char,
            ..
        }
        | Expr::SimilarTo {
            expr: target,
            pattern,
            escape_char,
            ..
        } => {
            infer_expr(target, Some(PgType::Text), scope, inferred)?;
            infer_expr(pattern, Some(PgType::Text), scope, inferred)?;
            if let Some(esc) = escape_char {
                let _ = esc;
            }
        }
        Expr::Between {
            expr: target,
            low,
            high,
            ..
        } => {
            let common = strong_expr_type(target, scope)
                .or_else(|| strong_expr_type(low, scope))
                .or_else(|| strong_expr_type(high, scope))
                .or_else(|| expr_type(target, scope))
                .or_else(|| expr_type(low, scope))
                .or_else(|| expr_type(high, scope));
            infer_expr(target, common, scope, inferred)?;
            infer_expr(low, common, scope, inferred)?;
            infer_expr(high, common, scope, inferred)?;
        }
        Expr::InList {
            expr: target, list, ..
        } => {
            let common = strong_expr_type(target, scope)
                .or_else(|| list.iter().find_map(|e| strong_expr_type(e, scope)))
                .or_else(|| expr_type(target, scope))
                .or_else(|| list.iter().find_map(|e| expr_type(e, scope)));
            infer_expr(target, common, scope, inferred)?;
            for item in list {
                infer_expr(item, common, scope, inferred)?;
            }
        }
        Expr::InSubquery {
            expr: target,
            subquery,
            ..
        } => {
            let cols = infer_query(subquery, scope, inferred)?;
            let sub_ty = cols.first().and_then(|(_, t)| *t);
            let target_ty = strong_expr_type(target, scope).or_else(|| expr_type(target, scope));
            infer_expr(target, sub_ty, scope, inferred)?;
            if let Some(tty) = target_ty
                && let Some(first_proj) = projected_exprs(&subquery.body).first()
            {
                infer_expr(first_proj, Some(tty), scope, inferred)?;
            }
        }
        Expr::AnyOp { left, right, .. } | Expr::AllOp { left, right, .. } => {
            if let Expr::Array(arr) = right.as_ref() {
                let common = strong_expr_type(left, scope)
                    .or_else(|| arr.elem.iter().find_map(|e| strong_expr_type(e, scope)))
                    .or_else(|| expr_type(left, scope))
                    .or_else(|| arr.elem.iter().find_map(|e| expr_type(e, scope)));
                infer_expr(left, common, scope, inferred)?;
                for elem in &arr.elem {
                    infer_expr(elem, common, scope, inferred)?;
                }
            } else {
                let lt = strong_expr_type(left, scope).or_else(|| expr_type(left, scope));
                let arr_ty = lt.and_then(array_pg_type);
                infer_expr(left, None, scope, inferred)?;
                infer_expr(right, arr_ty, scope, inferred)?;
            }
        }
        Expr::Array(arr) => {
            let elem_expected = expected.and_then(|t| match t {
                PgType::Catalog(1000) => Some(PgType::Bool),
                PgType::Catalog(1005) => Some(PgType::Int2),
                PgType::Catalog(1007) => Some(PgType::Int4),
                PgType::Catalog(1016) => Some(PgType::Int8),
                PgType::Catalog(1021) => Some(PgType::Float4),
                PgType::Catalog(1022) => Some(PgType::Float8),
                PgType::Catalog(1009) => Some(PgType::Text),
                PgType::Catalog(1231) => Some(PgType::Numeric),
                PgType::Catalog(1182) => Some(PgType::Date),
                PgType::Catalog(1115) => Some(PgType::Timestamp),
                PgType::Catalog(1185) => Some(PgType::Timestamptz),
                _ => None,
            });
            for elem in &arr.elem {
                infer_expr(elem, elem_expected, scope, inferred)?;
            }
        }
        Expr::IsTrue(inner)
        | Expr::IsNotTrue(inner)
        | Expr::IsFalse(inner)
        | Expr::IsNotFalse(inner)
        | Expr::IsUnknown(inner)
        | Expr::IsNotUnknown(inner) => {
            infer_expr(inner, Some(PgType::Bool), scope, inferred)?;
        }
        Expr::IsNull(inner) | Expr::IsNotNull(inner) => {
            infer_expr(inner, None, scope, inferred)?;
        }
        Expr::Case {
            operand,
            conditions,
            else_result,
            ..
        } => {
            let op_ty = operand
                .as_ref()
                .and_then(|op| strong_expr_type(op, scope).or_else(|| expr_type(op, scope)));
            if let Some(op) = operand {
                let branch_ty = conditions
                    .iter()
                    .find_map(|c| strong_expr_type(&c.condition, scope));
                infer_expr(op, branch_ty, scope, inferred)?;
            }
            for c in conditions {
                let cond_expected = if operand.is_some() {
                    op_ty
                } else {
                    Some(PgType::Bool)
                };
                infer_expr(&c.condition, cond_expected, scope, inferred)?;
            }
            let res_ty = expected
                .or_else(|| {
                    conditions
                        .iter()
                        .find_map(|c| strong_expr_type(&c.result, scope))
                })
                .or_else(|| {
                    else_result
                        .as_ref()
                        .and_then(|e| strong_expr_type(e, scope))
                });
            for c in conditions {
                infer_expr(&c.result, res_ty, scope, inferred)?;
            }
            if let Some(else_e) = else_result {
                infer_expr(else_e, res_ty, scope, inferred)?;
            }
        }
        Expr::Function(f) => {
            let fname = f
                .name
                .0
                .last()
                .and_then(|p| match p {
                    ObjectNamePart::Identifier(i) => Some(i.value.to_ascii_lowercase()),
                    _ => None,
                })
                .unwrap_or_default();
            if let FunctionArguments::List(list) = &f.args {
                let arg_exprs: Vec<Option<&Expr>> = list
                    .args
                    .iter()
                    .map(|a| match a {
                        FunctionArg::Unnamed(FunctionArgExpr::Expr(e)) => Some(e),
                        _ => None,
                    })
                    .collect();
                match fname.as_str() {
                    "coalesce" | "nullif" => {
                        let common = expected
                            .or_else(|| {
                                arg_exprs
                                    .iter()
                                    .flatten()
                                    .find_map(|e| strong_expr_type(e, scope))
                            })
                            .or_else(|| {
                                arg_exprs.iter().flatten().find_map(|e| expr_type(e, scope))
                            });
                        for e in arg_exprs.into_iter().flatten() {
                            infer_expr(e, common, scope, inferred)?;
                        }
                    }
                    "lower" | "upper" | "btrim" | "ltrim" | "rtrim" | "trim" | "length"
                    | "char_length" | "character_length" | "octet_length" | "strpos"
                    | "replace" | "split_part" | "concat" | "concat_ws" | "regexp_replace"
                    | "regexp_match" => {
                        for (idx, e) in arg_exprs.into_iter().enumerate() {
                            if let Some(expr) = e {
                                let exp = if fname == "split_part" && idx == 2 {
                                    Some(PgType::Int4)
                                } else {
                                    Some(PgType::Text)
                                };
                                infer_expr(expr, exp, scope, inferred)?;
                            }
                        }
                    }
                    "substr" | "substring" => {
                        for (idx, e) in arg_exprs.into_iter().enumerate() {
                            if let Some(expr) = e {
                                let exp = if idx == 0 {
                                    Some(PgType::Text)
                                } else {
                                    Some(PgType::Int4)
                                };
                                infer_expr(expr, exp, scope, inferred)?;
                            }
                        }
                    }
                    "to_char" => {
                        for (idx, e) in arg_exprs.into_iter().enumerate() {
                            if let Some(expr) = e {
                                let exp = if idx == 1 { Some(PgType::Text) } else { None };
                                infer_expr(expr, exp, scope, inferred)?;
                            }
                        }
                    }
                    "sum" | "avg" | "min" | "max" => {
                        for e in arg_exprs.into_iter().flatten() {
                            infer_expr(e, expected, scope, inferred)?;
                        }
                    }
                    _ => {
                        for e in arg_exprs.into_iter().flatten() {
                            infer_expr(e, None, scope, inferred)?;
                        }
                    }
                }
            }
        }
        Expr::Substring {
            expr: target,
            substring_from,
            substring_for,
            ..
        } => {
            infer_expr(target, Some(PgType::Text), scope, inferred)?;
            if let Some(from) = substring_from {
                infer_expr(from, Some(PgType::Int4), scope, inferred)?;
            }
            if let Some(for_len) = substring_for {
                infer_expr(for_len, Some(PgType::Int4), scope, inferred)?;
            }
        }
        Expr::Trim {
            expr: target,
            trim_what,
            trim_characters,
            ..
        } => {
            infer_expr(target, Some(PgType::Text), scope, inferred)?;
            if let Some(what) = trim_what {
                infer_expr(what, Some(PgType::Text), scope, inferred)?;
            }
            if let Some(chars) = trim_characters {
                for ch in chars {
                    infer_expr(ch, Some(PgType::Text), scope, inferred)?;
                }
            }
        }
        Expr::Subquery(subquery) => {
            let _ = infer_query(subquery, scope, inferred)?;
            if let Some(exp) = expected
                && let Some(first_proj) = projected_exprs(&subquery.body).first()
            {
                infer_expr(first_proj, Some(exp), scope, inferred)?;
            }
        }
        Expr::Exists { subquery, .. } => {
            let _ = infer_query(subquery, scope, inferred)?;
        }
        _ => {}
    }
    Ok(())
}

/// Infer only explicit casts. Context-sensitive inference is refused rather than guessing an OID.
pub fn parameter_hints(sql: &str) -> Result<Vec<Option<String>>> {
    struct Hints {
        types: Vec<Option<String>>,
    }
    impl Visitor for Hints {
        type Break = EngineError;
        fn pre_visit_expr(&mut self, e: &Expr) -> ControlFlow<Self::Break> {
            if let Expr::Value(v) = e
                && let Value::Placeholder(p) = &v.value
            {
                let Some(n) = p
                    .strip_prefix('$')
                    .and_then(|v| v.parse::<usize>().ok())
                    .filter(|n| *n > 0 && *n <= 1024)
                else {
                    return ControlFlow::Break(EngineError::unsupported(
                        "only numeric $1..$1024 parameters are supported",
                    ));
                };
                self.types.resize(self.types.len().max(n), None);
            }
            if let Expr::Cast {
                expr, data_type, ..
            } = e
                && let Expr::Value(v) = expr.as_ref()
                && let Value::Placeholder(p) = &v.value
                && let Some(n) = p
                    .strip_prefix('$')
                    .and_then(|v| v.parse::<usize>().ok())
                    .filter(|n| *n > 0 && *n <= 1024)
            {
                self.types.resize(self.types.len().max(n), None);
                self.types[n - 1].get_or_insert_with(|| data_type.to_string());
            }
            ControlFlow::Continue(())
        }
    }
    let mut hints = Hints { types: Vec::new() };
    let statements = match parse_parameter_sql(sql) {
        Ok(s) => s,
        Err(err) => {
            if reindex_bypass(sql)?.is_some() {
                return Ok(vec![]);
            }
            return Err(err);
        }
    };
    for s in statements {
        if let ControlFlow::Break(e) = Visit::visit(&s, &mut hints) {
            return Err(e);
        }
    }
    Ok(hints.types)
}

fn parse_cast_data_type(t: &str) -> Result<DataType> {
    let mut p = Analyzer::parse(&format!("SELECT CAST(1 AS {t})"))?;
    let Statement::Query(q) = p.remove(0) else {
        unreachable!()
    };
    let SetExpr::Select(s) = *q.body else {
        unreachable!()
    };
    let SelectItem::UnnamedExpr(Expr::Cast { data_type, .. }) =
        s.projection.into_iter().next().unwrap()
    else {
        unreachable!()
    };
    Ok(data_type)
}

/// Add parameter casts with the SQL AST; strings/comments are never rewritten.
/// Explicit casts on individual placeholder occurrences are preserved unless they are bare NUMERIC/DECIMAL.
pub fn cast_parameters(sql: &str, types: &[String]) -> Result<String> {
    struct Casts {
        types: Vec<Option<DataType>>,
        skip_depth: usize,
    }
    impl VisitorMut for Casts {
        type Break = EngineError;
        fn pre_visit_expr(&mut self, e: &mut Expr) -> ControlFlow<Self::Break> {
            if self.skip_depth > 0 {
                return ControlFlow::Continue(());
            }
            if let Expr::Cast {
                expr, data_type, ..
            } = e
                && let Expr::Value(v) = expr.as_ref()
                && let Value::Placeholder(p) = &v.value
                && let Some(n) = p.strip_prefix('$').and_then(|v| v.parse::<usize>().ok())
            {
                if is_bare_numeric_data_type(data_type)
                    && let Some(Some(t)) = n.checked_sub(1).and_then(|i| self.types.get(i))
                {
                    *data_type = t.clone();
                }
                self.skip_depth = 1;
            }
            ControlFlow::Continue(())
        }
        fn post_visit_expr(&mut self, e: &mut Expr) -> ControlFlow<Self::Break> {
            if self.skip_depth > 0 {
                if matches!(e, Expr::Cast { .. }) {
                    self.skip_depth = 0;
                }
                return ControlFlow::Continue(());
            }
            if let Expr::Value(v) = e
                && let Value::Placeholder(p) = &v.value
                && let Some(n) = p.strip_prefix('$').and_then(|v| v.parse::<usize>().ok())
                && let Some(Some(t)) = n.checked_sub(1).and_then(|i| self.types.get(i))
            {
                let template = format!("SELECT CAST({p} AS {t})");
                if let Ok(mut statements) = parse_parameter_sql(&template)
                    && let Statement::Query(q) = statements.remove(0)
                    && let SetExpr::Select(s) = *q.body
                    && let SelectItem::UnnamedExpr(cast) = s.projection.into_iter().next().unwrap()
                {
                    *e = cast;
                }
            }
            ControlFlow::Continue(())
        }
    }
    let mut parsed = match parse_parameter_sql(sql) {
        Ok(s) => s,
        Err(err) => {
            if let Some(trimmed) = reindex_bypass(sql)? {
                return Ok(trimmed);
            }
            return Err(err);
        }
    };
    let mut casts = Casts {
        types: Vec::new(),
        skip_depth: 0,
    };
    for t in types {
        if t == "SKIP" {
            casts.types.push(None);
            continue;
        }
        casts.types.push(Some(parse_cast_data_type(t)?));
    }
    for s in &mut parsed {
        if let ControlFlow::Break(e) = VisitMut::visit(s, &mut casts) {
            return Err(e);
        }
    }
    Ok(parsed[0].to_string())
}
