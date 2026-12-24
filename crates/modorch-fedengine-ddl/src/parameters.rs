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
    table_columns: &BTreeMap<String, Vec<(String, PgType)>>,
) -> Result<Vec<Option<PgType>>> {
    if !existing.iter().any(Option::is_none) {
        return Ok(existing.to_vec());
    }
    let statements = parse_parameter_sql(sql)?;
    let empty_scope = ParamScope::new(table_columns);
    let mut ctx = InferCtx {
        existing,
        inferred: vec![None; existing.len()],
        integer_only: vec![false; existing.len()],
    };
    for stmt in &statements {
        infer_statement(stmt, &empty_scope, &mut ctx)?;
    }
    let mut out = Vec::with_capacity(existing.len());
    for (orig, inferred) in existing.iter().zip(ctx.inferred.into_iter()) {
        out.push(orig.or(inferred));
    }
    Ok(out)
}

struct InferCtx<'a> {
    existing: &'a [Option<PgType>],
    inferred: Vec<Option<PgType>>,
    integer_only: Vec<bool>,
}

impl InferCtx<'_> {
    fn known(&self, idx: usize) -> Option<PgType> {
        self.existing
            .get(idx)
            .copied()
            .flatten()
            .or_else(|| self.inferred.get(idx).copied().flatten())
    }
}

struct ParamScope<'a> {
    tables: &'a BTreeMap<String, Vec<(String, PgType)>>,
    ctes: BTreeMap<String, Vec<(String, PgType)>>,
    relations: BTreeMap<String, Vec<(String, PgType)>>,
    qualified_relations: BTreeMap<(String, String), Vec<(String, PgType)>>,
    from_order: Vec<Vec<(String, PgType)>>,
    unqualified: BTreeMap<String, Option<PgType>>,
    parent: Option<&'a ParamScope<'a>>,
}

fn lookup_col(cols: &[(String, PgType)], col: &str) -> Option<PgType> {
    if let Some((_, ty)) = cols.iter().find(|(c, _)| c == col) {
        return Some(*ty);
    }
    let mut matched: Option<PgType> = None;
    for (c, ty) in cols {
        if c.eq_ignore_ascii_case(col) {
            if matched.is_some() {
                return None;
            }
            matched = Some(*ty);
        }
    }
    matched
}

impl<'a> ParamScope<'a> {
    fn new(tables: &'a BTreeMap<String, Vec<(String, PgType)>>) -> Self {
        Self {
            tables,
            ctes: BTreeMap::new(),
            relations: BTreeMap::new(),
            qualified_relations: BTreeMap::new(),
            from_order: Vec::new(),
            unqualified: BTreeMap::new(),
            parent: None,
        }
    }

    fn child(&'a self) -> Self {
        Self {
            tables: self.tables,
            ctes: BTreeMap::new(),
            relations: BTreeMap::new(),
            qualified_relations: BTreeMap::new(),
            from_order: Vec::new(),
            unqualified: BTreeMap::new(),
            parent: Some(self),
        }
    }

    fn add_relation(
        &mut self,
        key: String,
        qualified: Option<(String, String)>,
        cols: Vec<(String, PgType)>,
    ) {
        for (col, ty) in &cols {
            let lcol = col.to_ascii_lowercase();
            match self.unqualified.get(&lcol) {
                None => {
                    self.unqualified.insert(lcol, Some(*ty));
                }
                Some(Some(existing)) if *existing == *ty => {}
                Some(_) => {
                    self.unqualified.insert(lcol, None);
                }
            }
        }
        self.from_order.push(cols.clone());
        if let Some(q) = qualified {
            self.qualified_relations.insert(q, cols.clone());
        }
        self.relations.insert(key, cols);
    }

    fn lookup_cte(&self, name: &str) -> Option<Vec<(String, PgType)>> {
        if let Some(c) = self.ctes.get(name) {
            return Some(c.clone());
        }
        self.parent.and_then(|p| p.lookup_cte(name))
    }

    fn lookup_table_cols(&self, name: &ObjectName) -> Option<Vec<(String, PgType)>> {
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
        let mut ci_matches = self
            .tables
            .iter()
            .filter(|(k, _)| k.to_ascii_lowercase() == lower_quoted);
        let first = ci_matches.next()?;
        if ci_matches.next().is_some() {
            return None;
        }
        Some(first.1.clone())
    }

    fn resolve_unqualified(&self, col: &str) -> Option<PgType> {
        let lcol = col.to_ascii_lowercase();
        let mut exact_ty: Option<PgType> = None;
        let mut exact_count = 0usize;
        for cols in &self.from_order {
            if let Some((_, ty)) = cols.iter().find(|(c, _)| c == col) {
                exact_ty = Some(*ty);
                exact_count += 1;
            }
        }
        if exact_count == 1 {
            return exact_ty;
        }
        if let Some(entry) = self.unqualified.get(&lcol) {
            return *entry;
        }
        self.parent.and_then(|p| p.resolve_unqualified(col))
    }

    fn resolve_qualified_parts(&self, parts: &[Ident]) -> Option<PgType> {
        let col = &parts.last()?.value;
        if parts.len() >= 3 {
            let schema = parts[parts.len() - 3].value.to_ascii_lowercase();
            let table = parts[parts.len() - 2].value.to_ascii_lowercase();
            if let Some(cols) = self.qualified_relations.get(&(schema, table))
                && let Some(ty) = lookup_col(cols, col)
            {
                return Some(ty);
            }
        }
        if parts.len() >= 2 {
            let q_key = parts[parts.len() - 2].value.to_ascii_lowercase();
            if let Some(cols) = self.relations.get(&q_key)
                && let Some(ty) = lookup_col(cols, col)
            {
                return Some(ty);
            }
        }
        self.parent.and_then(|p| p.resolve_qualified_parts(parts))
    }
}

fn parse_pg_placeholder(s: &str) -> Option<usize> {
    s.strip_prefix('$')?
        .parse::<usize>()
        .ok()
        .and_then(|n| n.checked_sub(1))
}

fn record_inferred(
    ctx: &mut InferCtx<'_>,
    idx: usize,
    ty: PgType,
    integer_only: bool,
) -> Result<()> {
    if ctx.existing.get(idx).copied().flatten().is_some() {
        return Ok(());
    }
    let Some(slot) = ctx.inferred.get_mut(idx) else {
        return Ok(());
    };
    if integer_only {
        ctx.integer_only[idx] = true;
    }
    let is_int_only = ctx.integer_only[idx];
    if is_int_only && !matches!(ty, PgType::Int2 | PgType::Int4 | PgType::Int8) {
        return Err(EngineError::new(
            "42P18",
            "parameter type cannot be determined due to integer-only constraint",
        ));
    }
    match *slot {
        None => *slot = Some(ty),
        Some(existing) => {
            *slot = Some(merge_pg_types(existing, ty, is_int_only)?);
        }
    }
    Ok(())
}

fn merge_pg_types(a: PgType, b: PgType, integer_only: bool) -> Result<PgType> {
    if integer_only
        && (!matches!(a, PgType::Int2 | PgType::Int4 | PgType::Int8)
            || !matches!(b, PgType::Int2 | PgType::Int4 | PgType::Int8))
    {
        return Err(EngineError::new(
            "42P18",
            "parameter type cannot be determined due to integer-only constraint",
        ));
    }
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
        (PgType::Int8, PgType::Float4) | (PgType::Float4, PgType::Int8) => Err(EngineError::new(
            "42P18",
            "parameter type cannot be determined due to conflicting contexts",
        )),
        (PgType::Int2 | PgType::Int4 | PgType::Numeric, PgType::Float4 | PgType::Float8)
        | (PgType::Float4 | PgType::Float8, PgType::Int2 | PgType::Int4 | PgType::Numeric)
        | (PgType::Int8, PgType::Float8)
        | (PgType::Float8, PgType::Int8) => Ok(PgType::Float8),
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

fn infer_statement(stmt: &Statement, scope: &ParamScope<'_>, ctx: &mut InferCtx<'_>) -> Result<()> {
    match stmt {
        Statement::Query(query) => {
            infer_query(query, None, scope, ctx)?;
        }
        Statement::Explain { statement, .. } => {
            infer_statement(statement, scope, ctx)?;
        }
        _ => {}
    }
    Ok(())
}

fn infer_window_spec(
    spec: &WindowSpec,
    scope: &ParamScope<'_>,
    ctx: &mut InferCtx<'_>,
) -> Result<()> {
    for expr in &spec.partition_by {
        infer_expr(expr, None, scope, ctx)?;
    }
    for obe in &spec.order_by {
        infer_expr(&obe.expr, None, scope, ctx)?;
    }
    if let Some(frame) = &spec.window_frame {
        for bound in std::iter::once(&frame.start_bound).chain(frame.end_bound.as_ref()) {
            match bound {
                WindowFrameBound::Preceding(Some(e)) | WindowFrameBound::Following(Some(e)) => {
                    infer_expr(e, None, scope, ctx)?;
                }
                _ => {}
            }
        }
    }
    Ok(())
}

fn infer_query(
    query: &Query,
    expected_cols: Option<&[Option<PgType>]>,
    outer: &ParamScope<'_>,
    ctx: &mut InferCtx<'_>,
) -> Result<Vec<(Option<String>, Option<PgType>)>> {
    let mut scope = outer.child();
    if let Some(with) = &query.with {
        for cte in &with.cte_tables {
            let cte_cols = infer_query(&cte.query, None, &scope, ctx)?;
            let mut col_vec = Vec::new();
            for (idx, (alias_name, ty)) in cte_cols.into_iter().enumerate() {
                let Some(ty) = ty else { continue };
                let col_name = cte
                    .alias
                    .columns
                    .get(idx)
                    .map(|c| c.name.value.to_ascii_lowercase())
                    .or(alias_name);
                if let Some(name) = col_name {
                    col_vec.push((name, ty));
                }
            }
            scope
                .ctes
                .insert(cte.alias.name.value.to_ascii_lowercase(), col_vec);
        }
    }

    let out_cols = match query.body.as_ref() {
        SetExpr::Select(select) => {
            infer_select(select, expected_cols, query.order_by.as_ref(), &scope, ctx)?
        }
        _ => {
            let cols = infer_set_expr(&query.body, expected_cols, &scope, ctx)?;
            if let Some(order_by) = &query.order_by
                && let OrderByKind::Expressions(exprs) = &order_by.kind
            {
                let mut ob_scope = scope.child();
                let alias_cols: Vec<(String, PgType)> = cols
                    .iter()
                    .filter_map(|(n, t)| n.as_ref().zip(*t).map(|(n, t)| (n.clone(), t)))
                    .collect();
                if !alias_cols.is_empty() {
                    ob_scope.add_relation("__order_aliases".into(), None, alias_cols);
                }
                for obe in exprs {
                    infer_expr(&obe.expr, None, &ob_scope, ctx)?;
                }
            }
            cols
        }
    };

    if let Some(limit_clause) = &query.limit_clause {
        match limit_clause {
            LimitClause::LimitOffset { limit, offset, .. } => {
                if let Some(l) = limit {
                    infer_limit_expr(l, &scope, ctx)?;
                }
                if let Some(o) = offset {
                    infer_limit_expr(&o.value, &scope, ctx)?;
                }
            }
            LimitClause::OffsetCommaLimit { offset, limit } => {
                infer_limit_expr(offset, &scope, ctx)?;
                infer_limit_expr(limit, &scope, ctx)?;
            }
        }
    }
    Ok(out_cols)
}

fn infer_limit_expr(expr: &Expr, scope: &ParamScope<'_>, ctx: &mut InferCtx<'_>) -> Result<()> {
    match expr {
        Expr::Value(v) => {
            if let Value::Placeholder(s) = &v.value
                && let Some(idx) = parse_pg_placeholder(s)
            {
                record_inferred(ctx, idx, PgType::Int8, true)?;
                return Ok(());
            }
        }
        Expr::Nested(inner) => return infer_limit_expr(inner, scope, ctx),
        _ => {}
    }
    infer_expr(expr, Some(PgType::Int8), scope, ctx)
}

fn infer_set_expr(
    body: &SetExpr,
    expected_cols: Option<&[Option<PgType>]>,
    outer: &ParamScope<'_>,
    ctx: &mut InferCtx<'_>,
) -> Result<Vec<(Option<String>, Option<PgType>)>> {
    match body {
        SetExpr::Select(select) => infer_select(select, expected_cols, None, outer, ctx),
        SetExpr::Query(inner) => infer_query(inner, expected_cols, outer, ctx),
        SetExpr::SetOperation { left, right, .. } => {
            let l_cols = infer_set_expr(left, expected_cols, outer, ctx)?;
            let r_cols = infer_set_expr(right, expected_cols, outer, ctx)?;
            let merged_expected: Vec<Option<PgType>> = (0..l_cols.len().max(r_cols.len()))
                .map(|idx| {
                    let lt = l_cols.get(idx).and_then(|c| c.1);
                    let rt = r_cols.get(idx).and_then(|c| c.1);
                    let exp = expected_cols.and_then(|e| e.get(idx).copied().flatten());
                    lt.or(rt).or(exp)
                })
                .collect();
            let _ = infer_set_expr(left, Some(&merged_expected), outer, ctx)?;
            let _ = infer_set_expr(right, Some(&merged_expected), outer, ctx)?;
            Ok(l_cols
                .into_iter()
                .zip(r_cols)
                .map(|((ln, lt), (_, rt))| (ln, lt.or(rt)))
                .collect())
        }
        SetExpr::Values(values) => {
            let width = values
                .rows
                .iter()
                .map(|r| r.content.len())
                .max()
                .unwrap_or(0);
            let mut col_types: Vec<Option<PgType>> = vec![None; width];
            for (col_idx, slot) in col_types.iter_mut().enumerate() {
                let mut ty = expected_cols.and_then(|e| e.get(col_idx).copied().flatten());
                if ty.is_none() {
                    ty = values
                        .rows
                        .iter()
                        .filter_map(|r| r.content.get(col_idx))
                        .find_map(|e| strong_expr_type(e, outer, ctx));
                }
                if ty.is_none() {
                    ty = values
                        .rows
                        .iter()
                        .filter_map(|r| r.content.get(col_idx))
                        .find_map(|e| expr_type(e, outer, ctx));
                }
                *slot = ty;
            }
            for row in &values.rows {
                for (col_idx, expr) in row.content.iter().enumerate() {
                    let exp = col_types.get(col_idx).copied().flatten();
                    infer_expr(expr, exp, outer, ctx)?;
                }
            }
            Ok(col_types.into_iter().map(|t| (None, t)).collect())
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
    outer_scope: &ParamScope<'_>,
    scope: &mut ParamScope<'_>,
    ctx: &mut InferCtx<'_>,
) -> Result<()> {
    match factor {
        TableFactor::Table { name, alias, .. } => {
            if let Some(cols) = scope.lookup_table_cols(name) {
                let parts: Vec<String> = name
                    .0
                    .iter()
                    .filter_map(|p| match p {
                        ObjectNamePart::Identifier(i) => Some(i.value.to_ascii_lowercase()),
                        _ => None,
                    })
                    .collect();
                let qualified = if alias.is_none() && parts.len() >= 2 {
                    Some((
                        parts[parts.len() - 2].clone(),
                        parts[parts.len() - 1].clone(),
                    ))
                } else {
                    None
                };
                let bind_name = alias
                    .as_ref()
                    .map(|a| a.name.value.to_ascii_lowercase())
                    .or_else(|| parts.last().cloned());
                if let Some(key) = bind_name {
                    scope.add_relation(key, qualified, cols);
                }
            }
        }
        TableFactor::Derived {
            lateral,
            subquery,
            alias,
            ..
        } => {
            let cols_vec = if *lateral {
                infer_query(subquery, None, scope, ctx)?
            } else {
                infer_query(subquery, None, outer_scope, ctx)?
            };
            if let Some(a) = alias {
                let mut col_vec = Vec::new();
                for (idx, (cname, ty)) in cols_vec.into_iter().enumerate() {
                    let Some(ty) = ty else { continue };
                    let key = a
                        .columns
                        .get(idx)
                        .map(|c| c.name.value.to_ascii_lowercase())
                        .or(cname);
                    if let Some(k) = key {
                        col_vec.push((k, ty));
                    }
                }
                scope.add_relation(a.name.value.to_ascii_lowercase(), None, col_vec);
            }
        }
        TableFactor::NestedJoin {
            table_with_joins, ..
        } => {
            bind_table_with_joins(table_with_joins, outer_scope, scope, ctx)?;
        }
        _ => {}
    }
    Ok(())
}

fn bind_table_with_joins(
    twj: &TableWithJoins,
    outer_scope: &ParamScope<'_>,
    scope: &mut ParamScope<'_>,
    ctx: &mut InferCtx<'_>,
) -> Result<()> {
    bind_table_factor(&twj.relation, outer_scope, scope, ctx)?;
    for join in &twj.joins {
        bind_table_factor(&join.relation, outer_scope, scope, ctx)?;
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

fn infer_table_factor_join_constraints(
    factor: &TableFactor,
    scope: &ParamScope<'_>,
    ctx: &mut InferCtx<'_>,
) -> Result<()> {
    if let TableFactor::NestedJoin {
        table_with_joins, ..
    } = factor
    {
        infer_table_with_joins_constraints(table_with_joins, scope, ctx)?;
    }
    Ok(())
}

fn infer_table_with_joins_constraints(
    twj: &TableWithJoins,
    scope: &ParamScope<'_>,
    ctx: &mut InferCtx<'_>,
) -> Result<()> {
    infer_table_factor_join_constraints(&twj.relation, scope, ctx)?;
    for join in &twj.joins {
        infer_table_factor_join_constraints(&join.relation, scope, ctx)?;
        if let Some(JoinConstraint::On(expr)) = join_constraint(&join.join_operator) {
            infer_expr(expr, Some(PgType::Bool), scope, ctx)?;
        }
    }
    Ok(())
}

fn infer_select(
    select: &Select,
    expected_cols: Option<&[Option<PgType>]>,
    order_by: Option<&OrderBy>,
    outer: &ParamScope<'_>,
    ctx: &mut InferCtx<'_>,
) -> Result<Vec<(Option<String>, Option<PgType>)>> {
    let mut scope = outer.child();
    for twj in &select.from {
        bind_table_with_joins(twj, outer, &mut scope, ctx)?;
    }
    for twj in &select.from {
        infer_table_with_joins_constraints(twj, &scope, ctx)?;
    }
    if let Some(Distinct::On(exprs)) = &select.distinct {
        for expr in exprs {
            infer_expr(expr, None, &scope, ctx)?;
        }
    }
    for nw in &select.named_window {
        match &nw.1 {
            NamedWindowExpr::WindowSpec(spec) => infer_window_spec(spec, &scope, ctx)?,
            NamedWindowExpr::NamedWindow(_) => {}
        }
    }
    if let Some(selection) = &select.selection {
        infer_expr(selection, Some(PgType::Bool), &scope, ctx)?;
    }
    if let GroupByExpr::Expressions(exprs, _) = &select.group_by {
        for expr in exprs {
            infer_expr(expr, None, &scope, ctx)?;
        }
    }
    if let Some(having) = &select.having {
        infer_expr(having, Some(PgType::Bool), &scope, ctx)?;
    }
    if let Some(qualify) = &select.qualify {
        infer_expr(qualify, Some(PgType::Bool), &scope, ctx)?;
    }

    let mut projected = Vec::new();
    for item in &select.projection {
        let pos = projected.len();
        let expected = expected_cols.and_then(|c| c.get(pos).copied().flatten());
        match item {
            SelectItem::UnnamedExpr(expr) => {
                infer_expr(expr, expected, &scope, ctx)?;
                let name = match expr {
                    Expr::Identifier(i) => Some(i.value.to_ascii_lowercase()),
                    Expr::CompoundIdentifier(p) => p.last().map(|i| i.value.to_ascii_lowercase()),
                    _ => None,
                };
                projected.push((name, expr_type(expr, &scope, ctx)));
            }
            SelectItem::ExprWithAlias { expr, alias } => {
                infer_expr(expr, expected, &scope, ctx)?;
                projected.push((
                    Some(alias.value.to_ascii_lowercase()),
                    expr_type(expr, &scope, ctx),
                ));
            }
            SelectItem::Wildcard(_) => {
                for cols in &scope.from_order {
                    for (cname, ty) in cols {
                        projected.push((Some(cname.to_ascii_lowercase()), Some(*ty)));
                    }
                }
            }
            SelectItem::QualifiedWildcard(obj, _) => {
                let parts: Vec<String> = match obj {
                    SelectItemQualifiedWildcardKind::ObjectName(on) => {
                        on.0.iter()
                            .filter_map(|p| match p {
                                ObjectNamePart::Identifier(i) => Some(i.value.to_ascii_lowercase()),
                                _ => None,
                            })
                            .collect()
                    }
                    SelectItemQualifiedWildcardKind::Expr(_) => vec![],
                };
                let matched_cols = if parts.len() >= 2 {
                    scope
                        .qualified_relations
                        .get(&(
                            parts[parts.len() - 2].clone(),
                            parts[parts.len() - 1].clone(),
                        ))
                        .or_else(|| parts.last().and_then(|k| scope.relations.get(k)))
                } else {
                    parts.first().and_then(|k| scope.relations.get(k))
                };
                if let Some(cols) = matched_cols {
                    for (cname, ty) in cols {
                        projected.push((Some(cname.to_ascii_lowercase()), Some(*ty)));
                    }
                }
            }
            SelectItem::ExprWithAliases { expr, .. } => {
                infer_expr(expr, expected, &scope, ctx)?;
            }
        }
    }

    if let Some(order_by) = order_by
        && let OrderByKind::Expressions(exprs) = &order_by.kind
    {
        let mut ob_scope = scope.child();
        let alias_cols: Vec<(String, PgType)> = projected
            .iter()
            .filter_map(|(n, t)| n.as_ref().zip(*t).map(|(n, t)| (n.clone(), t)))
            .collect();
        if !alias_cols.is_empty() {
            ob_scope.add_relation("__order_aliases".into(), None, alias_cols);
        }
        for obe in exprs {
            infer_expr(&obe.expr, None, &ob_scope, ctx)?;
        }
    }
    Ok(projected)
}

fn expr_type_inner(
    expr: &Expr,
    scope: &ParamScope<'_>,
    ctx: &InferCtx<'_>,
    include_text_literal: bool,
) -> Option<PgType> {
    match expr {
        Expr::Identifier(i) => scope.resolve_unqualified(&i.value),
        Expr::CompoundIdentifier(parts) => {
            if parts.len() >= 2 {
                scope.resolve_qualified_parts(parts)
            } else {
                parts
                    .first()
                    .and_then(|i| scope.resolve_unqualified(&i.value))
            }
        }
        Expr::Nested(inner) => expr_type_inner(inner, scope, ctx, include_text_literal),
        Expr::Cast { data_type, .. } => data_type_to_pg_type(data_type),
        Expr::TypedString(ts) => data_type_to_pg_type(&ts.data_type),
        Expr::Value(v) => match &v.value {
            Value::Placeholder(s) => parse_pg_placeholder(s).and_then(|idx| ctx.known(idx)),
            Value::Boolean(_) => Some(PgType::Bool),
            Value::Number(s, _) => {
                if s.contains('.') || s.contains('e') || s.contains('E') {
                    Some(PgType::Numeric)
                } else if s.parse::<i32>().is_ok() {
                    Some(PgType::Int4)
                } else if s.parse::<i64>().is_ok() {
                    Some(PgType::Int8)
                } else {
                    Some(PgType::Numeric)
                }
            }
            Value::SingleQuotedString(_) if include_text_literal => Some(PgType::Text),
            _ => None,
        },
        Expr::UnaryOp { op, expr } => match op {
            UnaryOperator::Not => Some(PgType::Bool),
            UnaryOperator::Plus | UnaryOperator::Minus => {
                expr_type_inner(expr, scope, ctx, include_text_literal)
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
                let lt = expr_type_inner(left, scope, ctx, include_text_literal);
                let rt = expr_type_inner(right, scope, ctx, include_text_literal);
                match (lt, rt) {
                    (Some(a), Some(b)) => merge_pg_types(a, b, false).ok().or(Some(a)),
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
        | Expr::InUnnest { .. }
        | Expr::Between { .. }
        | Expr::Like { .. }
        | Expr::ILike { .. }
        | Expr::SimilarTo { .. }
        | Expr::AnyOp { .. }
        | Expr::AllOp { .. }
        | Expr::Exists { .. } => Some(PgType::Bool),
        Expr::Position { .. } => Some(PgType::Int4),
        Expr::Overlay { .. } => Some(PgType::Text),
        Expr::Extract { .. } => Some(PgType::Numeric),
        Expr::AtTimeZone { timestamp, .. } => {
            match expr_type_inner(timestamp, scope, ctx, include_text_literal) {
                Some(PgType::Timestamp) => Some(PgType::Timestamptz),
                Some(PgType::Timestamptz) => Some(PgType::Timestamp),
                other => other,
            }
        }
        Expr::Case {
            conditions,
            else_result,
            ..
        } => {
            for c in conditions {
                if let Some(ty) = expr_type_inner(&c.result, scope, ctx, include_text_literal) {
                    return Some(ty);
                }
            }
            else_result
                .as_ref()
                .and_then(|e| expr_type_inner(e, scope, ctx, include_text_literal))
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
                "now" | "current_timestamp" | "to_timestamp" => Some(PgType::Timestamptz),
                "current_date" | "to_date" => Some(PgType::Date),
                "avg" => Some(PgType::Numeric),
                "coalesce" | "nullif" | "greatest" | "least" | "sum" | "min" | "max" => {
                    if let FunctionArguments::List(list) = &f.args {
                        for arg in &list.args {
                            if let FunctionArg::Unnamed(FunctionArgExpr::Expr(e)) = arg
                                && let Some(ty) =
                                    expr_type_inner(e, scope, ctx, include_text_literal)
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
                .find_map(|e| expr_type_inner(e, scope, ctx, include_text_literal))?;
            array_pg_type(elem_ty)
        }
        _ => None,
    }
}

fn expr_type(expr: &Expr, scope: &ParamScope<'_>, ctx: &InferCtx<'_>) -> Option<PgType> {
    expr_type_inner(expr, scope, ctx, false).or_else(|| expr_type_inner(expr, scope, ctx, true))
}

fn strong_expr_type(expr: &Expr, scope: &ParamScope<'_>, ctx: &InferCtx<'_>) -> Option<PgType> {
    expr_type_inner(expr, scope, ctx, false)
}

fn array_elem_pg_type(arr_ty: PgType) -> Option<PgType> {
    match arr_ty {
        PgType::Catalog(1000) => Some(PgType::Bool),
        PgType::Catalog(1001) => Some(PgType::Bytea),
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
        PgType::Catalog(2951) => Some(PgType::Uuid),
        _ => None,
    }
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
    ctx: &mut InferCtx<'_>,
) -> Result<()> {
    match expr {
        Expr::Value(v) => {
            if let Value::Placeholder(s) = &v.value
                && let Some(idx) = parse_pg_placeholder(s)
                && let Some(ty) = expected
            {
                record_inferred(ctx, idx, ty, false)?;
            }
        }
        Expr::Nested(inner) => infer_expr(inner, expected, scope, ctx)?,
        Expr::Cast {
            expr: inner,
            data_type,
            ..
        } => {
            let target = data_type_to_pg_type(data_type);
            infer_expr(inner, target, scope, ctx)?;
        }
        Expr::UnaryOp { op, expr: inner } => match op {
            UnaryOperator::Not => infer_expr(inner, Some(PgType::Bool), scope, ctx)?,
            UnaryOperator::Plus | UnaryOperator::Minus => infer_expr(inner, expected, scope, ctx)?,
            _ => infer_expr(inner, None, scope, ctx)?,
        },
        Expr::BinaryOp { left, op, right } => match op {
            BinaryOperator::And | BinaryOperator::Or | BinaryOperator::Xor => {
                infer_expr(left, Some(PgType::Bool), scope, ctx)?;
                infer_expr(right, Some(PgType::Bool), scope, ctx)?;
            }
            BinaryOperator::StringConcat => {
                infer_expr(left, Some(PgType::Text), scope, ctx)?;
                infer_expr(right, Some(PgType::Text), scope, ctx)?;
            }
            BinaryOperator::PGRegexMatch
            | BinaryOperator::PGRegexIMatch
            | BinaryOperator::PGRegexNotMatch
            | BinaryOperator::PGRegexNotIMatch => {
                infer_expr(left, Some(PgType::Text), scope, ctx)?;
                infer_expr(right, Some(PgType::Text), scope, ctx)?;
            }
            BinaryOperator::Eq
            | BinaryOperator::NotEq
            | BinaryOperator::Lt
            | BinaryOperator::LtEq
            | BinaryOperator::Gt
            | BinaryOperator::GtEq
            | BinaryOperator::Spaceship => {
                let lt = strong_expr_type(left, scope, ctx).or_else(|| expr_type(left, scope, ctx));
                let rt =
                    strong_expr_type(right, scope, ctx).or_else(|| expr_type(right, scope, ctx));
                infer_expr(left, rt, scope, ctx)?;
                infer_expr(right, lt, scope, ctx)?;
            }
            BinaryOperator::Plus
            | BinaryOperator::Minus
            | BinaryOperator::Multiply
            | BinaryOperator::Divide
            | BinaryOperator::Modulo => {
                let lt = strong_expr_type(left, scope, ctx).or(expected);
                let rt = strong_expr_type(right, scope, ctx).or(expected);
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
                infer_expr(left, target_left, scope, ctx)?;
                infer_expr(right, target_right, scope, ctx)?;
            }
            _ => {
                infer_expr(left, None, scope, ctx)?;
                infer_expr(right, None, scope, ctx)?;
            }
        },
        Expr::IsDistinctFrom(left, right) | Expr::IsNotDistinctFrom(left, right) => {
            let lt = strong_expr_type(left, scope, ctx).or_else(|| expr_type(left, scope, ctx));
            let rt = strong_expr_type(right, scope, ctx).or_else(|| expr_type(right, scope, ctx));
            infer_expr(left, rt, scope, ctx)?;
            infer_expr(right, lt, scope, ctx)?;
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
            infer_expr(target, Some(PgType::Text), scope, ctx)?;
            infer_expr(pattern, Some(PgType::Text), scope, ctx)?;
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
            let common = strong_expr_type(target, scope, ctx)
                .or_else(|| strong_expr_type(low, scope, ctx))
                .or_else(|| strong_expr_type(high, scope, ctx))
                .or_else(|| expr_type(target, scope, ctx))
                .or_else(|| expr_type(low, scope, ctx))
                .or_else(|| expr_type(high, scope, ctx));
            infer_expr(target, common, scope, ctx)?;
            infer_expr(low, common, scope, ctx)?;
            infer_expr(high, common, scope, ctx)?;
        }
        Expr::InList {
            expr: target, list, ..
        } => {
            let common = strong_expr_type(target, scope, ctx)
                .or_else(|| list.iter().find_map(|e| strong_expr_type(e, scope, ctx)))
                .or_else(|| expr_type(target, scope, ctx))
                .or_else(|| list.iter().find_map(|e| expr_type(e, scope, ctx)));
            infer_expr(target, common, scope, ctx)?;
            for item in list {
                infer_expr(item, common, scope, ctx)?;
            }
        }
        Expr::InSubquery {
            expr: target,
            subquery,
            ..
        } => {
            let cols = infer_query(subquery, None, scope, ctx)?;
            let sub_ty = cols.first().and_then(|(_, t)| *t);
            let target_ty =
                strong_expr_type(target, scope, ctx).or_else(|| expr_type(target, scope, ctx));
            infer_expr(target, sub_ty, scope, ctx)?;
            if let Some(tty) = target_ty
                && let Some(first_proj) = projected_exprs(&subquery.body).first()
            {
                infer_expr(first_proj, Some(tty), scope, ctx)?;
            }
        }
        Expr::InUnnest {
            expr: target,
            array_expr,
            ..
        } => {
            let lt = strong_expr_type(target, scope, ctx).or_else(|| expr_type(target, scope, ctx));
            let arr_elem = strong_expr_type(array_expr, scope, ctx)
                .or_else(|| expr_type(array_expr, scope, ctx))
                .and_then(array_elem_pg_type);
            infer_expr(target, arr_elem, scope, ctx)?;
            infer_expr(array_expr, lt.and_then(array_pg_type), scope, ctx)?;
        }
        Expr::AnyOp { left, right, .. } | Expr::AllOp { left, right, .. } => {
            if let Expr::Array(arr) = right.as_ref() {
                let common = strong_expr_type(left, scope, ctx)
                    .or_else(|| {
                        arr.elem
                            .iter()
                            .find_map(|e| strong_expr_type(e, scope, ctx))
                    })
                    .or_else(|| expr_type(left, scope, ctx))
                    .or_else(|| arr.elem.iter().find_map(|e| expr_type(e, scope, ctx)));
                infer_expr(left, common, scope, ctx)?;
                for elem in &arr.elem {
                    infer_expr(elem, common, scope, ctx)?;
                }
            } else if let Expr::Subquery(subquery) = right.as_ref() {
                let cols = infer_query(subquery, None, scope, ctx)?;
                let sub_ty = cols.first().and_then(|(_, t)| *t);
                let lt = strong_expr_type(left, scope, ctx).or_else(|| expr_type(left, scope, ctx));
                infer_expr(left, sub_ty, scope, ctx)?;
                if let Some(tty) = lt
                    && let Some(first_proj) = projected_exprs(&subquery.body).first()
                {
                    infer_expr(first_proj, Some(tty), scope, ctx)?;
                }
            } else {
                let lt = strong_expr_type(left, scope, ctx).or_else(|| expr_type(left, scope, ctx));
                let arr_ty = lt.and_then(array_pg_type);
                let elem_ty = strong_expr_type(right, scope, ctx)
                    .or_else(|| expr_type(right, scope, ctx))
                    .and_then(array_elem_pg_type);
                infer_expr(left, elem_ty, scope, ctx)?;
                infer_expr(right, arr_ty, scope, ctx)?;
            }
        }
        Expr::Array(arr) => {
            let elem_expected = expected.and_then(array_elem_pg_type);
            for elem in &arr.elem {
                infer_expr(elem, elem_expected, scope, ctx)?;
            }
        }
        Expr::Tuple(exprs) => {
            for elem in exprs {
                infer_expr(elem, None, scope, ctx)?;
            }
        }
        Expr::AtTimeZone {
            timestamp,
            time_zone,
        } => {
            infer_expr(timestamp, expected, scope, ctx)?;
            infer_expr(time_zone, Some(PgType::Text), scope, ctx)?;
        }
        Expr::Extract { expr: inner, .. } => {
            infer_expr(inner, None, scope, ctx)?;
        }
        Expr::Overlay {
            expr: target,
            overlay_what,
            overlay_from,
            overlay_for,
        } => {
            infer_expr(target, Some(PgType::Text), scope, ctx)?;
            infer_expr(overlay_what, Some(PgType::Text), scope, ctx)?;
            infer_expr(overlay_from, Some(PgType::Int4), scope, ctx)?;
            if let Some(for_expr) = overlay_for {
                infer_expr(for_expr, Some(PgType::Int4), scope, ctx)?;
            }
        }
        Expr::Position { expr: substr, r#in } => {
            infer_expr(substr, Some(PgType::Text), scope, ctx)?;
            infer_expr(r#in, Some(PgType::Text), scope, ctx)?;
        }
        Expr::IsTrue(inner)
        | Expr::IsNotTrue(inner)
        | Expr::IsFalse(inner)
        | Expr::IsNotFalse(inner)
        | Expr::IsUnknown(inner)
        | Expr::IsNotUnknown(inner) => {
            infer_expr(inner, Some(PgType::Bool), scope, ctx)?;
        }
        Expr::IsNull(inner) | Expr::IsNotNull(inner) => {
            infer_expr(inner, None, scope, ctx)?;
        }
        Expr::Case {
            operand,
            conditions,
            else_result,
            ..
        } => {
            let op_ty = operand.as_ref().and_then(|op| {
                strong_expr_type(op, scope, ctx).or_else(|| expr_type(op, scope, ctx))
            });
            if let Some(op) = operand {
                let branch_ty = conditions
                    .iter()
                    .find_map(|c| strong_expr_type(&c.condition, scope, ctx))
                    .or_else(|| {
                        conditions
                            .iter()
                            .find_map(|c| expr_type(&c.condition, scope, ctx))
                    });
                infer_expr(op, branch_ty, scope, ctx)?;
            }
            for c in conditions {
                let cond_expected = if operand.is_some() {
                    op_ty
                } else {
                    Some(PgType::Bool)
                };
                infer_expr(&c.condition, cond_expected, scope, ctx)?;
            }
            let res_ty = expected
                .or_else(|| {
                    conditions
                        .iter()
                        .find_map(|c| strong_expr_type(&c.result, scope, ctx))
                })
                .or_else(|| {
                    else_result
                        .as_ref()
                        .and_then(|e| strong_expr_type(e, scope, ctx))
                })
                .or_else(|| {
                    conditions
                        .iter()
                        .find_map(|c| expr_type(&c.result, scope, ctx))
                })
                .or_else(|| else_result.as_ref().and_then(|e| expr_type(e, scope, ctx)));
            for c in conditions {
                infer_expr(&c.result, res_ty, scope, ctx)?;
            }
            if let Some(else_e) = else_result {
                infer_expr(else_e, res_ty, scope, ctx)?;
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
                        FunctionArg::Unnamed(FunctionArgExpr::Expr(e))
                        | FunctionArg::Named {
                            arg: FunctionArgExpr::Expr(e),
                            ..
                        } => Some(e),
                        _ => None,
                    })
                    .collect();
                match fname.as_str() {
                    "coalesce" | "nullif" | "greatest" | "least" => {
                        let common = expected
                            .or_else(|| {
                                arg_exprs
                                    .iter()
                                    .flatten()
                                    .find_map(|e| strong_expr_type(e, scope, ctx))
                            })
                            .or_else(|| {
                                arg_exprs
                                    .iter()
                                    .flatten()
                                    .find_map(|e| expr_type(e, scope, ctx))
                            });
                        for e in arg_exprs.into_iter().flatten() {
                            infer_expr(e, common, scope, ctx)?;
                        }
                    }
                    "lower" | "upper" | "btrim" | "ltrim" | "rtrim" | "trim" | "length"
                    | "char_length" | "character_length" | "octet_length" | "strpos"
                    | "replace" | "split_part" | "concat" | "concat_ws" | "regexp_replace"
                    | "regexp_match" | "regexp_matches" => {
                        for (idx, e) in arg_exprs.into_iter().enumerate() {
                            if let Some(expr) = e {
                                let exp = if fname == "split_part" && idx == 2 {
                                    Some(PgType::Int4)
                                } else {
                                    Some(PgType::Text)
                                };
                                infer_expr(expr, exp, scope, ctx)?;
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
                                infer_expr(expr, exp, scope, ctx)?;
                            }
                        }
                    }
                    "to_char" => {
                        for (idx, e) in arg_exprs.into_iter().enumerate() {
                            if let Some(expr) = e {
                                let exp = if idx == 1 { Some(PgType::Text) } else { None };
                                infer_expr(expr, exp, scope, ctx)?;
                            }
                        }
                    }
                    "to_date" => {
                        for expr in arg_exprs.into_iter().flatten() {
                            infer_expr(expr, Some(PgType::Text), scope, ctx)?;
                        }
                    }
                    "to_timestamp" => {
                        let two_arg = arg_exprs.len() == 2;
                        for expr in arg_exprs.into_iter().flatten() {
                            let exp = if two_arg {
                                Some(PgType::Text)
                            } else {
                                Some(PgType::Float8)
                            };
                            infer_expr(expr, exp, scope, ctx)?;
                        }
                    }
                    "sum" | "avg" | "min" | "max" => {
                        for e in arg_exprs.into_iter().flatten() {
                            infer_expr(e, expected, scope, ctx)?;
                        }
                    }
                    _ => {
                        for e in arg_exprs.into_iter().flatten() {
                            infer_expr(e, None, scope, ctx)?;
                        }
                    }
                }
                for clause in &list.clauses {
                    match clause {
                        FunctionArgumentClause::OrderBy(exprs) => {
                            for obe in exprs {
                                infer_expr(&obe.expr, None, scope, ctx)?;
                            }
                        }
                        FunctionArgumentClause::Limit(e) => {
                            infer_limit_expr(e, scope, ctx)?;
                        }
                        _ => {}
                    }
                }
            }
            if let Some(filter) = &f.filter {
                infer_expr(filter, Some(PgType::Bool), scope, ctx)?;
            }
            for obe in &f.within_group {
                infer_expr(&obe.expr, None, scope, ctx)?;
            }
            if let Some(WindowType::WindowSpec(spec)) = &f.over {
                infer_window_spec(spec, scope, ctx)?;
            }
        }
        Expr::Substring {
            expr: target,
            substring_from,
            substring_for,
            ..
        } => {
            infer_expr(target, Some(PgType::Text), scope, ctx)?;
            if let Some(from) = substring_from {
                infer_expr(from, Some(PgType::Int4), scope, ctx)?;
            }
            if let Some(for_len) = substring_for {
                infer_expr(for_len, Some(PgType::Int4), scope, ctx)?;
            }
        }
        Expr::Trim {
            expr: target,
            trim_what,
            trim_characters,
            ..
        } => {
            infer_expr(target, Some(PgType::Text), scope, ctx)?;
            if let Some(what) = trim_what {
                infer_expr(what, Some(PgType::Text), scope, ctx)?;
            }
            if let Some(chars) = trim_characters {
                for ch in chars {
                    infer_expr(ch, Some(PgType::Text), scope, ctx)?;
                }
            }
        }
        Expr::Subquery(subquery) => {
            let _ = infer_query(subquery, None, scope, ctx)?;
            if let Some(exp) = expected
                && let Some(first_proj) = projected_exprs(&subquery.body).first()
            {
                infer_expr(first_proj, Some(exp), scope, ctx)?;
            }
        }
        Expr::Exists { subquery, .. } => {
            let _ = infer_query(subquery, None, scope, ctx)?;
        }
        _ => {}
    }
    Ok(())
}

/// Infer only explicit casts. Context-sensitive inference is refused rather than guessing an OID.
pub fn parameter_hints(sql: &str) -> Result<Vec<Option<String>>> {
    struct Hints {
        types: Vec<Option<DataType>>,
    }
    fn merge_explicit_cast(prev: &DataType, next: &DataType) -> Option<DataType> {
        let p_pg = data_type_to_pg_type(prev);
        let n_pg = data_type_to_pg_type(next);
        if let (Some(pt), Some(nt)) = (p_pg, n_pg) {
            if pt != nt {
                return None;
            }
            if pt == PgType::Numeric {
                let prev_bare = is_bare_numeric_data_type(prev);
                let next_bare = is_bare_numeric_data_type(next);
                return match (prev_bare, next_bare) {
                    (true, true) => Some(prev.clone()),
                    (true, false) => Some(next.clone()),
                    (false, true) => Some(prev.clone()),
                    (false, false) => {
                        let pn = prev.to_string().to_ascii_lowercase().replace(' ', "");
                        let nn = next.to_string().to_ascii_lowercase().replace(' ', "");
                        (pn == nn).then(|| prev.clone())
                    }
                };
            }
            return Some(prev.clone());
        }
        let pn = prev.to_string().to_ascii_lowercase().replace(' ', "");
        let nn = next.to_string().to_ascii_lowercase().replace(' ', "");
        (pn == nn).then(|| prev.clone())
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
                match &self.types[n - 1] {
                    None => self.types[n - 1] = Some(data_type.clone()),
                    Some(prev) => match merge_explicit_cast(prev, data_type) {
                        Some(merged) => self.types[n - 1] = Some(merged),
                        None => {
                            return ControlFlow::Break(EngineError::new(
                                "42P18",
                                "parameter type cannot be determined due to conflicting explicit casts",
                            ));
                        }
                    },
                }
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
    Ok(hints
        .types
        .into_iter()
        .map(|dt| dt.map(|d| d.to_string()))
        .collect())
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
