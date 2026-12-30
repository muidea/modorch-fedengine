//! Controlled post-binding read pushdown and dialect normalization.
//! Runs only after Analyzer binding, Policy authorization and source read fences.
use crate::Analyzer;
use modorch_fedengine_core::*;
use sqlparser::ast::*;
use std::{
    collections::{BTreeMap, BTreeSet},
    ops::ControlFlow,
};

pub fn rewrite(
    sql: &str,
    sources: &BTreeSet<DataSourceId>,
    definitions: &[DataSourceDefinition],
) -> Result<String> {
    rewrite_with_timezone(sql, sources, definitions, "UTC")
}

/// Timezone-aware pushdown rewriter. Single-source full-query pushdown is bypassed when the
/// active session timezone is non-UTC or the AST uses `AT TIME ZONE` / `timezone(...)`.
pub fn rewrite_with_timezone(
    sql: &str,
    sources: &BTreeSet<DataSourceId>,
    definitions: &[DataSourceDefinition],
    session_timezone: &str,
) -> Result<String> {
    rewrite_with_temporal_context(sql, sources, definitions, session_timezone, None)
}

/// Timezone-aware pushdown rewriter with optional MySQL `CONVERT_TZ` probe status.
pub fn rewrite_with_temporal_context(
    sql: &str,
    sources: &BTreeSet<DataSourceId>,
    definitions: &[DataSourceDefinition],
    session_timezone: &str,
    mysql_tz_available: Option<bool>,
) -> Result<String> {
    rewrite_with_temporal_and_case_context(
        sql,
        sources,
        definitions,
        session_timezone,
        mysql_tz_available,
        &BTreeMap::new(),
    )
}

/// Timezone- and remote-column-casing-aware pushdown rewriter.
pub fn rewrite_with_temporal_and_case_context(
    sql: &str,
    sources: &BTreeSet<DataSourceId>,
    definitions: &[DataSourceDefinition],
    session_timezone: &str,
    mysql_tz_available: Option<bool>,
    remote_table_columns: &BTreeMap<String, Vec<String>>,
) -> Result<String> {
    rewrite_with_temporal_case_and_tz_context(
        sql,
        sources,
        definitions,
        session_timezone,
        mysql_tz_available,
        remote_table_columns,
        &BTreeMap::new(),
    )
}

/// Timezone-, remote-column-casing-, and remote-timestamptz-aware pushdown rewriter.
pub fn rewrite_with_temporal_case_and_tz_context(
    sql: &str,
    sources: &BTreeSet<DataSourceId>,
    definitions: &[DataSourceDefinition],
    session_timezone: &str,
    mysql_tz_available: Option<bool>,
    remote_table_columns: &BTreeMap<String, Vec<String>>,
    remote_tz_columns: &BTreeMap<String, BTreeSet<String>>,
) -> Result<String> {
    let mut statements = Analyzer::parse(sql)?;
    if statements.len() != 1 {
        return Ok(sql.to_string());
    }
    let mut explain_wrapper = false;
    let query: &mut Query = match &mut statements[0] {
        Statement::Query(q) => q.as_mut(),
        Statement::Explain { statement, .. } => {
            let Statement::Query(q) = statement.as_mut() else {
                return Ok(sql.to_string());
            };
            explain_wrapper = true;
            q.as_mut()
        }
        _ => return Ok(sql.to_string()),
    };
    let has_param_or_decode = visit_expressions(&*query, |expr| {
        if let Expr::Value(v) = expr
            && matches!(v.value, Value::Placeholder(_))
        {
            return ControlFlow::Break(());
        }
        if let Expr::Function(f) = expr
            && f.name.to_string().eq_ignore_ascii_case("decode")
        {
            return ControlFlow::Break(());
        }
        ControlFlow::Continue(())
    })
    .is_break();
    let has_timezone_fn = visit_expressions(&*query, |expr| match expr {
        Expr::AtTimeZone { .. } => ControlFlow::Break(()),
        Expr::Function(f)
            if f.name
                .0
                .last()
                .and_then(|p| p.as_ident())
                .is_some_and(|i| i.value.eq_ignore_ascii_case("timezone")) =>
        {
            ControlFlow::Break(())
        }
        _ => ControlFlow::Continue(()),
    })
    .is_break();
    let wrap_explain = |rewritten: String, mut statements: Vec<Statement>| -> Result<String> {
        if !explain_wrapper {
            return Ok(rewritten);
        }
        let mut parsed = Analyzer::parse(&rewritten)?;
        let Some(Statement::Query(rewritten_query)) = parsed.pop() else {
            return Err(EngineError::new(
                "XX000",
                "failed to rewrap EXPLAIN query after pushdown",
            ));
        };
        if !parsed.is_empty() {
            return Err(EngineError::new(
                "XX000",
                "failed to rewrap EXPLAIN query after pushdown",
            ));
        }
        if let Statement::Explain { statement, .. } = &mut statements[0] {
            *statement = Statement::Query(rewritten_query).into();
        }
        Ok(statements.remove(0).to_string())
    };
    if !has_param_or_decode
        && sources.len() == 1
        && let Some(id) = sources.iter().next()
        && let Some(source) = definitions.iter().find(|d| &d.id == id)
        && let Some(rewritten) = crate::temporal_pushdown::try_rewrite_with_cases_and_tz(
            query,
            source,
            session_timezone,
            mysql_tz_available,
            remote_table_columns,
            remote_tz_columns,
        )?
    {
        return wrap_explain(rewritten, statements);
    }
    let non_utc_session = !session_timezone.trim().eq_ignore_ascii_case("UTC");
    if !has_param_or_decode
        && !non_utc_session
        && !has_timezone_fn
        && sources.len() == 1
        && let Some(id) = sources.iter().next()
        && let Some(source) = definitions.iter().find(|d| &d.id == id)
        && (source.kind.is_mysql_family()
            || matches!(
                source.kind,
                DataSourceKind::Greenplum | DataSourceKind::Kingbasees
            ))
        && let Some(rewritten) = try_single_source_pushdown(query, source)?
    {
        return wrap_explain(rewritten, statements);
    }
    if sources.iter().any(|id| {
        definitions
            .iter()
            .find(|d| &d.id == id)
            .is_some_and(|d| d.kind == DataSourceKind::Greenplum)
    }) {
        rewrite_greenplum_cross_scans(query, definitions)?;
        return Ok(statements.remove(0).to_string());
    }
    Ok(sql.to_string())
}

fn ident_text(ident: &Ident) -> String {
    ident.value.clone()
}

pub(crate) fn object_parts_pub(name: &ObjectName) -> Option<Vec<String>> {
    object_parts(name)
}
fn object_parts(name: &ObjectName) -> Option<Vec<String>> {
    name.0
        .iter()
        .map(|p| match p {
            ObjectNamePart::Identifier(i) => Some(ident_text(i)),
            _ => None,
        })
        .collect()
}

fn parse_table_factor(sql: &str) -> Result<TableFactor> {
    let mut parsed = Analyzer::parse(sql)?;
    let Statement::Query(q) = parsed.remove(0) else {
        return Err(EngineError::new("XX000", "invalid pushdown table template"));
    };
    let SetExpr::Select(s) = *q.body else {
        return Err(EngineError::new("XX000", "invalid pushdown table template"));
    };
    Ok(s.from.into_iter().next().unwrap().relation)
}

fn rewrite_greenplum_compound_refs(expr: &mut Expr, bindings: &[GreenplumBinding]) {
    if bindings.is_empty() {
        return;
    }
    if let Expr::CompoundIdentifier(parts) = expr
        && parts.len() == 4
    {
        for b in bindings {
            if parts[0].value.eq_ignore_ascii_case(&b.catalog)
                && parts[1].value.eq_ignore_ascii_case(&b.schema)
                && parts[2].value.eq_ignore_ascii_case(&b.table)
            {
                let col = parts.pop().unwrap();
                *parts = vec![Ident::with_quote('"', &b.alias), col];
                break;
            }
        }
    }
}

fn rewrite_greenplum_cross_scans(
    query: &mut Query,
    definitions: &[DataSourceDefinition],
) -> Result<()> {
    if let Some(with) = &mut query.with {
        for cte in &mut with.cte_tables {
            rewrite_greenplum_cross_scans(&mut cte.query, definitions)?;
        }
    }
    let bindings = match query.body.as_mut() {
        SetExpr::Select(select) => rewrite_greenplum_select(select, definitions)?,
        SetExpr::Query(inner) => {
            rewrite_greenplum_cross_scans(inner, definitions)?;
            Vec::new()
        }
        SetExpr::SetOperation { left, right, .. } => {
            rewrite_greenplum_set_expr(left, definitions)?;
            rewrite_greenplum_set_expr(right, definitions)?;
            Vec::new()
        }
        _ => Vec::new(),
    };
    if let Some(order_by) = &mut query.order_by {
        let mut err = None;
        let _ = visit_expressions_mut(order_by, |expr| {
            let sub_res = match expr {
                Expr::Subquery(sub)
                | Expr::Exists { subquery: sub, .. }
                | Expr::InSubquery { subquery: sub, .. } => {
                    rewrite_greenplum_cross_scans(sub, definitions)
                }
                _ => {
                    rewrite_greenplum_compound_refs(expr, &bindings);
                    Ok(())
                }
            };
            if let Err(e) = sub_res {
                err = Some(e);
                return ControlFlow::Break(());
            }
            ControlFlow::Continue(())
        });
        if let Some(e) = err {
            return Err(e);
        }
    }
    if let Some(limit_clause) = &mut query.limit_clause {
        let mut err = None;
        let _ = visit_expressions_mut(limit_clause, |expr| {
            let sub_res = match expr {
                Expr::Subquery(sub)
                | Expr::Exists { subquery: sub, .. }
                | Expr::InSubquery { subquery: sub, .. } => {
                    rewrite_greenplum_cross_scans(sub, definitions)
                }
                _ => {
                    rewrite_greenplum_compound_refs(expr, &bindings);
                    Ok(())
                }
            };
            if let Err(e) = sub_res {
                err = Some(e);
                return ControlFlow::Break(());
            }
            ControlFlow::Continue(())
        });
        if let Some(e) = err {
            return Err(e);
        }
    }
    Ok(())
}

fn rewrite_greenplum_set_expr(
    set_expr: &mut SetExpr,
    definitions: &[DataSourceDefinition],
) -> Result<()> {
    match set_expr {
        SetExpr::Select(select) => {
            let _ = rewrite_greenplum_select(select, definitions)?;
            Ok(())
        }
        SetExpr::Query(inner) => rewrite_greenplum_cross_scans(inner, definitions),
        SetExpr::SetOperation { left, right, .. } => {
            rewrite_greenplum_set_expr(left, definitions)?;
            rewrite_greenplum_set_expr(right, definitions)
        }
        _ => Ok(()),
    }
}

struct GreenplumBinding {
    catalog: String,
    schema: String,
    table: String,
    alias: String,
}

fn rewrite_greenplum_expr_subqueries(
    expr: &mut Expr,
    definitions: &[DataSourceDefinition],
) -> Result<()> {
    let mut err = None;
    let _ = visit_expressions_mut(expr, |cur| {
        let sub_res = match cur {
            Expr::Subquery(sub)
            | Expr::Exists { subquery: sub, .. }
            | Expr::InSubquery { subquery: sub, .. } => {
                rewrite_greenplum_cross_scans(sub, definitions)
            }
            _ => Ok(()),
        };
        if let Err(e) = sub_res {
            err = Some(e);
            return ControlFlow::Break(());
        }
        ControlFlow::Continue(())
    });
    if let Some(e) = err { Err(e) } else { Ok(()) }
}

fn rewrite_greenplum_select(
    select: &mut Select,
    definitions: &[DataSourceDefinition],
) -> Result<Vec<GreenplumBinding>> {
    let mut bindings = Vec::new();
    for item in &mut select.from {
        rewrite_greenplum_table_factor(&mut item.relation, definitions, &mut bindings)?;
        for join in &mut item.joins {
            rewrite_greenplum_table_factor(&mut join.relation, definitions, &mut bindings)?;
            match &mut join.join_operator {
                JoinOperator::Join(c)
                | JoinOperator::Inner(c)
                | JoinOperator::Left(c)
                | JoinOperator::LeftOuter(c)
                | JoinOperator::Right(c)
                | JoinOperator::RightOuter(c)
                | JoinOperator::FullOuter(c)
                | JoinOperator::LeftSemi(c)
                | JoinOperator::RightSemi(c)
                | JoinOperator::LeftAnti(c)
                | JoinOperator::RightAnti(c) => {
                    if let JoinConstraint::On(on_expr) = c {
                        rewrite_greenplum_expr_subqueries(on_expr, definitions)?;
                    }
                }
                _ => {}
            }
        }
    }
    for item in &mut select.projection {
        match item {
            SelectItem::UnnamedExpr(e) | SelectItem::ExprWithAlias { expr: e, .. } => {
                rewrite_greenplum_expr_subqueries(e, definitions)?;
            }
            _ => {}
        }
    }
    if let Some(sel) = select.selection.as_mut() {
        rewrite_greenplum_expr_subqueries(sel, definitions)?;
    }
    if let Some(having) = select.having.as_mut() {
        rewrite_greenplum_expr_subqueries(having, definitions)?;
    }
    if bindings.is_empty() {
        return Ok(bindings);
    }
    let _ = visit_expressions_mut(select, |expr| {
        rewrite_greenplum_compound_refs(expr, &bindings);
        ControlFlow::<()>::Continue(())
    });
    Ok(bindings)
}

fn rewrite_greenplum_table_factor(
    factor: &mut TableFactor,
    definitions: &[DataSourceDefinition],
    bindings: &mut Vec<GreenplumBinding>,
) -> Result<()> {
    match factor {
        TableFactor::Table {
            name,
            alias,
            args: None,
            ..
        } => {
            if let Some(parts) = object_parts(name)
                && parts.len() == 3
                && definitions.iter().any(|d| {
                    d.kind == DataSourceKind::Greenplum
                        && d.catalog_alias.eq_ignore_ascii_case(&parts[0])
                })
            {
                let effective_alias = alias
                    .as_ref()
                    .map(|a| a.name.value.clone())
                    .unwrap_or_else(|| parts[2].clone());
                let remote_sql = format!(
                    "SELECT * FROM {}.{}",
                    quote_identifier(&parts[1]),
                    quote_identifier(&parts[2])
                );
                let replacement = format!(
                    "SELECT * FROM postgres_query({}, {}) AS {}",
                    quote_literal(&parts[0]),
                    quote_literal(&remote_sql),
                    quote_identifier(&effective_alias)
                );
                bindings.push(GreenplumBinding {
                    catalog: parts[0].clone(),
                    schema: parts[1].clone(),
                    table: parts[2].clone(),
                    alias: effective_alias,
                });
                *factor = parse_table_factor(&replacement)?;
            }
            Ok(())
        }
        TableFactor::Derived { subquery, .. } => {
            rewrite_greenplum_cross_scans(subquery, definitions)
        }
        TableFactor::NestedJoin {
            table_with_joins, ..
        } => {
            rewrite_greenplum_table_factor(&mut table_with_joins.relation, definitions, bindings)?;
            for join in &mut table_with_joins.joins {
                rewrite_greenplum_table_factor(&mut join.relation, definitions, bindings)?;
            }
            Ok(())
        }
        _ => Ok(()),
    }
}

fn all_set_expr_branches_have_from(body: &SetExpr, allow_set_op: bool) -> bool {
    match body {
        SetExpr::Select(s) => !s.from.is_empty(),
        SetExpr::SetOperation { left, right, .. } if allow_set_op => {
            all_set_expr_branches_have_from(left, true)
                && all_set_expr_branches_have_from(right, true)
        }
        _ => false,
    }
}

fn first_select_mut(body: &mut SetExpr) -> Option<&mut Select> {
    match body {
        SetExpr::Select(s) => Some(s),
        SetExpr::SetOperation { left, .. } => first_select_mut(left),
        _ => None,
    }
}

fn try_single_source_pushdown(
    query: &mut Query,
    source: &DataSourceDefinition,
) -> Result<Option<String>> {
    if !all_set_expr_branches_have_from(query.body.as_ref(), source.kind.is_mysql_family()) {
        return Ok(None);
    }
    let mut ctes = BTreeSet::new();
    let mut table_count = 0usize;
    let mut eligible = true;
    let mut star_present = false;
    collect_single_source_info(
        query,
        &source.catalog_alias,
        source.kind.is_mysql_family(),
        &mut ctes,
        &mut table_count,
        &mut star_present,
        &mut eligible,
    );
    if !eligible || table_count == 0 || (table_count > 1 && star_present) {
        return Ok(None);
    }
    if source.kind.is_mysql_family() {
        if !mysql_family_remote_compatible(query) {
            return Ok(None);
        }
        if source.kind == DataSourceKind::Starrocks && !rewrite_starrocks_query(query)? {
            return Ok(None);
        }
    }
    let Some(select) = first_select_mut(query.body.as_mut()) else {
        return Ok(None);
    };
    let outer_projection = match unique_pushdown_projection(select, query.order_by.as_ref()) {
        Some(proj) => proj,
        None => return Ok(None),
    };
    strip_catalog_prefix(query, &source.catalog_alias, source.kind.is_mysql_family());
    let mut remote_sql = query.to_string();
    if source.kind.is_mysql_family() {
        remote_sql = mysql_backtick_identifiers(&remote_sql);
    }
    Ok(Some(format!(
        "SELECT {outer_projection} FROM {}_query({}, {})",
        source.kind.extension(),
        quote_literal(&source.catalog_alias),
        quote_literal(&remote_sql)
    )))
}

fn collect_set_expr_info(
    body: &SetExpr,
    catalog: &str,
    allow_set_op: bool,
    local_ctes: &mut BTreeSet<String>,
    table_count: &mut usize,
    star_present: &mut bool,
    eligible: &mut bool,
) {
    match body {
        SetExpr::Select(select) => {
            for item in &select.projection {
                if matches!(
                    item,
                    SelectItem::Wildcard(_) | SelectItem::QualifiedWildcard(_, _)
                ) {
                    *star_present = true;
                }
            }
            let _ = visit_relations(select.as_ref(), |name| {
                if let Some(parts) = object_parts(name) {
                    match parts.as_slice() {
                        [single] if local_ctes.contains(&single.to_ascii_lowercase()) => {}
                        [cat, _, _] if cat.eq_ignore_ascii_case(catalog) => {
                            *table_count += 1;
                        }
                        _ => {
                            *eligible = false;
                            return ControlFlow::Break(());
                        }
                    }
                } else {
                    *eligible = false;
                    return ControlFlow::Break(());
                }
                ControlFlow::Continue(())
            });
            let _ = visit_expressions(select.as_ref(), |expr| {
                match expr {
                    Expr::Subquery(sub)
                    | Expr::Exists { subquery: sub, .. }
                    | Expr::InSubquery { subquery: sub, .. } => {
                        collect_single_source_info(
                            sub,
                            catalog,
                            allow_set_op,
                            local_ctes,
                            table_count,
                            star_present,
                            eligible,
                        );
                    }
                    _ => {}
                }
                ControlFlow::<()>::Continue(())
            });
        }
        SetExpr::SetOperation { left, right, .. } if allow_set_op => {
            collect_set_expr_info(
                left,
                catalog,
                true,
                local_ctes,
                table_count,
                star_present,
                eligible,
            );
            collect_set_expr_info(
                right,
                catalog,
                true,
                local_ctes,
                table_count,
                star_present,
                eligible,
            );
        }
        _ => {
            *eligible = false;
        }
    }
}

fn collect_single_source_info(
    query: &Query,
    catalog: &str,
    allow_set_op: bool,
    outer_ctes: &mut BTreeSet<String>,
    table_count: &mut usize,
    star_present: &mut bool,
    eligible: &mut bool,
) {
    let mut local_ctes = outer_ctes.clone();
    if let Some(with) = &query.with {
        for cte in &with.cte_tables {
            local_ctes.insert(cte.alias.name.value.to_ascii_lowercase());
            collect_single_source_info(
                &cte.query,
                catalog,
                allow_set_op,
                &mut local_ctes,
                table_count,
                star_present,
                eligible,
            );
        }
    }
    collect_set_expr_info(
        query.body.as_ref(),
        catalog,
        allow_set_op,
        &mut local_ctes,
        table_count,
        star_present,
        eligible,
    );
    if let Some(order_by) = &query.order_by {
        let _ = visit_expressions(order_by, |expr| {
            match expr {
                Expr::Subquery(sub)
                | Expr::Exists { subquery: sub, .. }
                | Expr::InSubquery { subquery: sub, .. } => {
                    collect_single_source_info(
                        sub,
                        catalog,
                        allow_set_op,
                        &mut local_ctes,
                        table_count,
                        star_present,
                        eligible,
                    );
                }
                _ => {}
            }
            ControlFlow::<()>::Continue(())
        });
    }
    if let Some(limit_clause) = &query.limit_clause {
        let _ = visit_expressions(limit_clause, |expr| {
            match expr {
                Expr::Subquery(sub)
                | Expr::Exists { subquery: sub, .. }
                | Expr::InSubquery { subquery: sub, .. } => {
                    collect_single_source_info(
                        sub,
                        catalog,
                        allow_set_op,
                        &mut local_ctes,
                        table_count,
                        star_present,
                        eligible,
                    );
                }
                _ => {}
            }
            ControlFlow::<()>::Continue(())
        });
    }
}

fn mysql_family_remote_compatible(query: &Query) -> bool {
    fn wildcard_options_modified(opts: &WildcardAdditionalOptions) -> bool {
        opts.opt_ilike.is_some()
            || opts.opt_exclude.is_some()
            || opts.opt_except.is_some()
            || opts.opt_replace.is_some()
            || opts.opt_rename.is_some()
    }
    fn join_operator_allowed(op: &JoinOperator) -> bool {
        matches!(
            op,
            JoinOperator::Join(JoinConstraint::On(_) | JoinConstraint::Using(_))
                | JoinOperator::Inner(JoinConstraint::On(_) | JoinConstraint::Using(_))
                | JoinOperator::Left(JoinConstraint::On(_) | JoinConstraint::Using(_))
                | JoinOperator::LeftOuter(JoinConstraint::On(_) | JoinConstraint::Using(_))
                | JoinOperator::Right(JoinConstraint::On(_) | JoinConstraint::Using(_))
                | JoinOperator::RightOuter(JoinConstraint::On(_) | JoinConstraint::Using(_))
        )
    }
    struct Checker {
        ok: bool,
    }
    impl Visitor for Checker {
        type Break = ();
        fn pre_visit_query(&mut self, q: &Query) -> ControlFlow<()> {
            let offset_without_limit = matches!(
                &q.limit_clause,
                Some(LimitClause::LimitOffset {
                    limit: None,
                    offset: Some(_),
                    ..
                })
            );
            let body_ok = matches!(
                q.body.as_ref(),
                SetExpr::Select(_)
                    | SetExpr::Query(_)
                    | SetExpr::SetOperation {
                        op: SetOperator::Union | SetOperator::Intersect | SetOperator::Except,
                        set_quantifier: SetQuantifier::None
                            | SetQuantifier::All
                            | SetQuantifier::Distinct,
                        ..
                    }
            );
            if q.with.as_ref().is_some_and(|w| w.recursive)
                || q.order_by.is_some()
                || q.fetch.is_some()
                || offset_without_limit
                || !q.locks.is_empty()
                || q.for_clause.is_some()
                || q.settings.is_some()
                || q.format_clause.is_some()
                || !q.pipe_operators.is_empty()
                || !body_ok
            {
                self.ok = false;
                return ControlFlow::Break(());
            }
            ControlFlow::Continue(())
        }
        fn pre_visit_select(&mut self, s: &Select) -> ControlFlow<()> {
            if matches!(s.distinct, Some(Distinct::On(_)))
                || s.into.is_some()
                || !s.named_window.is_empty()
                || s.qualify.is_some()
                || !s.lateral_views.is_empty()
                || s.top.is_some()
                || !s.sort_by.is_empty()
            {
                self.ok = false;
                return ControlFlow::Break(());
            }
            match &s.group_by {
                GroupByExpr::All(_) => {
                    self.ok = false;
                    return ControlFlow::Break(());
                }
                GroupByExpr::Expressions(_, modifiers) if !modifiers.is_empty() => {
                    self.ok = false;
                    return ControlFlow::Break(());
                }
                _ => {}
            }
            for item in &s.projection {
                match item {
                    SelectItem::Wildcard(opts) | SelectItem::QualifiedWildcard(_, opts)
                        if wildcard_options_modified(opts) =>
                    {
                        self.ok = false;
                        return ControlFlow::Break(());
                    }
                    _ => {}
                }
            }
            for twj in &s.from {
                for join in &twj.joins {
                    if !join_operator_allowed(&join.join_operator) {
                        self.ok = false;
                        return ControlFlow::Break(());
                    }
                }
            }
            ControlFlow::Continue(())
        }
        fn pre_visit_table_factor(&mut self, factor: &TableFactor) -> ControlFlow<()> {
            match factor {
                TableFactor::Table {
                    args: None,
                    version: None,
                    partitions,
                    ..
                } if partitions.is_empty() => {}
                TableFactor::Derived { lateral: false, .. } => {}
                TableFactor::NestedJoin {
                    table_with_joins, ..
                } => {
                    for join in &table_with_joins.joins {
                        if !join_operator_allowed(&join.join_operator) {
                            self.ok = false;
                            return ControlFlow::Break(());
                        }
                    }
                }
                _ => {
                    self.ok = false;
                    return ControlFlow::Break(());
                }
            }
            ControlFlow::Continue(())
        }
        fn pre_visit_expr(&mut self, expr: &Expr) -> ControlFlow<()> {
            match expr {
                Expr::Identifier(_)
                | Expr::CompoundIdentifier(_)
                | Expr::Nested(_)
                | Expr::IsNull(_)
                | Expr::IsNotNull(_)
                | Expr::InList { .. }
                | Expr::Between { .. }
                | Expr::Case { .. }
                | Expr::Exists { .. } => {}
                Expr::Value(v) => {
                    let ok_val = match &v.value {
                        Value::Number(_, _) | Value::Boolean(_) | Value::Null => true,
                        Value::SingleQuotedString(s) => !s.contains('\\'),
                        _ => false,
                    };
                    if !ok_val {
                        self.ok = false;
                        return ControlFlow::Break(());
                    }
                }
                Expr::UnaryOp { op, .. } => {
                    if !matches!(
                        op,
                        UnaryOperator::Not | UnaryOperator::Plus | UnaryOperator::Minus
                    ) {
                        self.ok = false;
                        return ControlFlow::Break(());
                    }
                }
                Expr::BinaryOp { op, .. } => {
                    if !matches!(
                        op,
                        BinaryOperator::Eq
                            | BinaryOperator::NotEq
                            | BinaryOperator::Lt
                            | BinaryOperator::LtEq
                            | BinaryOperator::Gt
                            | BinaryOperator::GtEq
                            | BinaryOperator::And
                            | BinaryOperator::Or
                    ) {
                        self.ok = false;
                        return ControlFlow::Break(());
                    }
                }
                Expr::Function(f) => {
                    let has_arg_clauses = match &f.args {
                        FunctionArguments::List(l) => !l.clauses.is_empty(),
                        FunctionArguments::None => false,
                        FunctionArguments::Subquery(_) => true,
                    };
                    let allowed_name = Analyzer::parts(&f.name).is_ok_and(|parts| {
                        parts.len() == 1
                            && matches!(
                                parts[0].to_ascii_lowercase().as_str(),
                                "count"
                                    | "sum"
                                    | "avg"
                                    | "min"
                                    | "max"
                                    | "coalesce"
                                    | "nullif"
                                    | "abs"
                                    | "lower"
                                    | "upper"
                            )
                    });
                    if f.over.is_some()
                        || f.filter.is_some()
                        || !f.within_group.is_empty()
                        || has_arg_clauses
                        || !allowed_name
                    {
                        self.ok = false;
                        return ControlFlow::Break(());
                    }
                }
                _ => {
                    self.ok = false;
                    return ControlFlow::Break(());
                }
            }
            ControlFlow::Continue(())
        }
    }
    let mut checker = Checker { ok: true };
    let _ = Visit::visit(query, &mut checker);
    checker.ok
}

fn rewrite_starrocks_query(query: &mut Query) -> Result<bool> {
    struct StarRocksJoinRewriter {
        ok: bool,
    }
    impl VisitorMut for StarRocksJoinRewriter {
        type Break = ();
        fn pre_visit_select(&mut self, select: &mut Select) -> ControlFlow<()> {
            for twj in &mut select.from {
                if !rewrite_starrocks_joins(twj) {
                    self.ok = false;
                    return ControlFlow::Break(());
                }
            }
            ControlFlow::Continue(())
        }
    }
    let mut visitor = StarRocksJoinRewriter { ok: true };
    let _ = VisitMut::visit(query, &mut visitor);
    Ok(visitor.ok)
}

fn rewrite_starrocks_joins(twj: &mut TableWithJoins) -> bool {
    if let TableFactor::NestedJoin {
        table_with_joins, ..
    } = &mut twj.relation
        && !rewrite_starrocks_joins(table_with_joins)
    {
        return false;
    }
    let mut left_ref = factor_qualifier(&twj.relation);
    for join in &mut twj.joins {
        if let TableFactor::NestedJoin {
            table_with_joins, ..
        } = &mut join.relation
            && !rewrite_starrocks_joins(table_with_joins)
        {
            return false;
        }
        let right_ref = factor_qualifier(&join.relation);
        let using_cols = match &join.join_operator {
            JoinOperator::Join(JoinConstraint::Using(cols))
            | JoinOperator::Inner(JoinConstraint::Using(cols))
            | JoinOperator::Left(JoinConstraint::Using(cols))
            | JoinOperator::LeftOuter(JoinConstraint::Using(cols))
            | JoinOperator::Right(JoinConstraint::Using(cols))
            | JoinOperator::RightOuter(JoinConstraint::Using(cols))
            | JoinOperator::FullOuter(JoinConstraint::Using(cols)) => Some(cols.clone()),
            _ => None,
        };
        if let Some(cols) = using_cols {
            let (Some(l), Some(r)) = (&left_ref, &right_ref) else {
                return false;
            };
            let mut predicate: Option<Expr> = None;
            for col in cols {
                let Some(col_name) = col.0.last().and_then(|p| match p {
                    ObjectNamePart::Identifier(i) => Some(i.value.clone()),
                    _ => None,
                }) else {
                    return false;
                };
                let eq = Expr::BinaryOp {
                    left: Box::new(Expr::CompoundIdentifier(vec![
                        Ident::new(l),
                        Ident::new(&col_name),
                    ])),
                    op: BinaryOperator::Eq,
                    right: Box::new(Expr::CompoundIdentifier(vec![
                        Ident::new(r),
                        Ident::new(&col_name),
                    ])),
                };
                predicate = Some(match predicate {
                    None => eq,
                    Some(prev) => Expr::BinaryOp {
                        left: Box::new(prev),
                        op: BinaryOperator::And,
                        right: Box::new(eq),
                    },
                });
            }
            let Some(on_expr) = predicate else {
                return false;
            };
            let constraint = JoinConstraint::On(on_expr);
            join.join_operator = match &join.join_operator {
                JoinOperator::Join(_) => JoinOperator::Join(constraint),
                JoinOperator::Inner(_) => JoinOperator::Inner(constraint),
                JoinOperator::Left(_) => JoinOperator::Left(constraint),
                JoinOperator::LeftOuter(_) => JoinOperator::LeftOuter(constraint),
                JoinOperator::Right(_) => JoinOperator::Right(constraint),
                JoinOperator::RightOuter(_) => JoinOperator::RightOuter(constraint),
                JoinOperator::FullOuter(_) => JoinOperator::FullOuter(constraint),
                other => other.clone(),
            };
        }
        left_ref = right_ref.or(left_ref);
    }
    true
}

fn factor_qualifier(factor: &TableFactor) -> Option<String> {
    if let TableFactor::Table { name, alias, .. } = factor {
        if let Some(a) = alias {
            return Some(a.name.value.clone());
        }
        return object_parts(name)?.pop();
    }
    None
}

fn pg_expr_default_label(expr: &Expr) -> Option<String> {
    match expr {
        Expr::Identifier(i) => Some(i.value.clone()),
        Expr::CompoundIdentifier(parts) => parts.last().map(|i| i.value.clone()),
        Expr::Function(f) => object_parts(&f.name)
            .and_then(|mut p| p.pop())
            .map(|s| s.to_ascii_lowercase()),
        Expr::Case { .. } => Some("case".into()),
        Expr::Cast { data_type, .. } => {
            let s = data_type.to_string().to_ascii_lowercase();
            let base = s.split('(').next().unwrap_or(&s).trim();
            let base = base.strip_prefix("pg_catalog.").unwrap_or(base);
            Some(base.to_string())
        }
        Expr::Nested(inner) => pg_expr_default_label(inner),
        Expr::Value(_)
        | Expr::UnaryOp { .. }
        | Expr::BinaryOp { .. }
        | Expr::IsNull(_)
        | Expr::IsNotNull(_)
        | Expr::Between { .. }
        | Expr::InList { .. }
        | Expr::Like { .. }
        | Expr::ILike { .. } => Some("?column?".into()),
        _ => None,
    }
}

fn unique_pushdown_projection(select: &mut Select, order_by: Option<&OrderBy>) -> Option<String> {
    let has_star = select.projection.iter().any(|p| {
        matches!(
            p,
            SelectItem::Wildcard(_) | SelectItem::QualifiedWildcard(_, _)
        )
    });
    if has_star {
        return if select.projection.len() > 1 {
            None
        } else {
            Some("*".into())
        };
    }
    let mut labels = Vec::with_capacity(select.projection.len());
    let mut counts: BTreeMap<String, usize> = BTreeMap::new();
    let mut unknown = false;
    for item in &select.projection {
        let label = match item {
            SelectItem::ExprWithAlias { alias, .. } => Some(alias.value.clone()),
            SelectItem::UnnamedExpr(expr) => pg_expr_default_label(expr),
            _ => None,
        };
        if let Some(l) = label {
            *counts.entry(l.to_ascii_lowercase()).or_default() += 1;
            labels.push(Some(l));
        } else {
            unknown = true;
            labels.push(None);
        }
    }
    let duplicates: BTreeSet<String> = counts
        .iter()
        .filter(|(_, c)| **c > 1)
        .map(|(k, _)| k.clone())
        .collect();
    if duplicates.is_empty() {
        return Some("*".into());
    }
    if unknown {
        return None;
    }
    fn has_ambiguous_ref<V: Visit>(node: &V, duplicates: &BTreeSet<String>) -> bool {
        visit_expressions(node, |expr| {
            if let Expr::Identifier(i) = expr
                && duplicates.contains(&i.value.to_ascii_lowercase())
            {
                ControlFlow::Break(())
            } else {
                ControlFlow::Continue(())
            }
        })
        .is_break()
    }
    let alias_referenced = select
        .selection
        .as_ref()
        .is_some_and(|e| has_ambiguous_ref(e, &duplicates))
        || has_ambiguous_ref(&select.group_by, &duplicates)
        || select
            .having
            .as_ref()
            .is_some_and(|e| has_ambiguous_ref(e, &duplicates))
        || order_by.is_some_and(|o| has_ambiguous_ref(o, &duplicates));
    if alias_referenced {
        return None;
    }
    let mut used: BTreeSet<String> = counts.keys().cloned().collect();
    let mut out_parts = Vec::with_capacity(labels.len());
    for (i, (item, label)) in select.projection.iter_mut().zip(labels).enumerate() {
        let label = label.unwrap();
        let mut internal = label.clone();
        if duplicates.contains(&label.to_ascii_lowercase()) {
            internal = format!("__fed_output_{i}");
            while used.contains(&internal) {
                internal.push('_');
            }
            used.insert(internal.clone());
            let inner_expr = match item {
                SelectItem::ExprWithAlias { expr, .. } | SelectItem::UnnamedExpr(expr) => {
                    expr.clone()
                }
                _ => unreachable!(),
            };
            *item = SelectItem::ExprWithAlias {
                expr: inner_expr,
                alias: Ident::with_quote('"', &internal),
            };
        }
        out_parts.push(format!(
            "{} AS {}",
            quote_identifier(&internal),
            quote_identifier(&label)
        ));
    }
    Some(out_parts.join(", "))
}

fn strip_catalog_prefix(query: &mut Query, catalog: &str, quote_idents: bool) {
    let _ = visit_relations_mut(query, |name| {
        if name.0.len() == 3
            && let Some(ObjectNamePart::Identifier(first)) = name.0.first()
            && first.value.eq_ignore_ascii_case(catalog)
        {
            name.0.remove(0);
        }
        if quote_idents {
            for part in &mut name.0 {
                if let ObjectNamePart::Identifier(i) = part {
                    i.quote_style = Some('"');
                }
            }
        }
        ControlFlow::<()>::Continue(())
    });
    if quote_idents {
        struct Quoter;
        impl VisitorMut for Quoter {
            type Break = ();
            fn pre_visit_table_factor(&mut self, factor: &mut TableFactor) -> ControlFlow<()> {
                if let Some(alias) = match factor {
                    TableFactor::Table { alias, .. }
                    | TableFactor::Derived { alias, .. }
                    | TableFactor::Function { alias, .. } => alias.as_mut(),
                    _ => None,
                } {
                    alias.name.quote_style = Some('"');
                    for col in &mut alias.columns {
                        col.name.quote_style = Some('"');
                    }
                }
                ControlFlow::Continue(())
            }
            fn pre_visit_query(&mut self, q: &mut Query) -> ControlFlow<()> {
                if let Some(with) = &mut q.with {
                    for cte in &mut with.cte_tables {
                        cte.alias.name.quote_style = Some('"');
                        for col in &mut cte.alias.columns {
                            col.name.quote_style = Some('"');
                        }
                    }
                }
                if let SetExpr::Select(select) = q.body.as_mut() {
                    for item in &mut select.projection {
                        match item {
                            SelectItem::ExprWithAlias { alias, .. } => {
                                alias.quote_style = Some('"');
                            }
                            SelectItem::QualifiedWildcard(
                                SelectItemQualifiedWildcardKind::ObjectName(name),
                                _,
                            ) => {
                                for part in &mut name.0 {
                                    if let ObjectNamePart::Identifier(i) = part {
                                        i.quote_style = Some('"');
                                    }
                                }
                            }
                            _ => {}
                        }
                    }
                }
                ControlFlow::Continue(())
            }
        }
        let _ = VisitMut::visit(query, &mut Quoter);
        struct WildcardCatalogStripper<'a> {
            catalog: &'a str,
            quote_idents: bool,
        }
        impl VisitorMut for WildcardCatalogStripper<'_> {
            type Break = ();
            fn pre_visit_query(&mut self, q: &mut Query) -> ControlFlow<()> {
                if let SetExpr::Select(select) = q.body.as_mut() {
                    for item in &mut select.projection {
                        if let SelectItem::QualifiedWildcard(
                            SelectItemQualifiedWildcardKind::ObjectName(name),
                            _,
                        ) = item
                        {
                            if name.0.len() == 3
                                && let Some(ObjectNamePart::Identifier(first)) = name.0.first()
                                && first.value.eq_ignore_ascii_case(self.catalog)
                            {
                                name.0.remove(0);
                            }
                            if self.quote_idents {
                                for part in &mut name.0 {
                                    if let ObjectNamePart::Identifier(i) = part {
                                        i.quote_style = Some('"');
                                    }
                                }
                            }
                        }
                    }
                }
                ControlFlow::Continue(())
            }
        }
        let _ = VisitMut::visit(
            query,
            &mut WildcardCatalogStripper {
                catalog,
                quote_idents,
            },
        );
    }
    let _ = visit_expressions_mut(query, |expr| {
        match expr {
            Expr::CompoundIdentifier(parts) => {
                if parts.len() == 4 && parts[0].value.eq_ignore_ascii_case(catalog) {
                    parts.remove(0);
                }
                if quote_idents {
                    for part in parts {
                        part.quote_style = Some('"');
                    }
                }
            }
            Expr::Identifier(ident) if quote_idents => {
                ident.quote_style = Some('"');
            }
            _ => {}
        }
        ControlFlow::<()>::Continue(())
    });
}

/// Convert double-quoted SQL identifiers outside single-quoted string literals to MySQL backticks.
fn mysql_backtick_identifiers(sql: &str) -> String {
    let bytes = sql.as_bytes();
    let mut out = String::with_capacity(sql.len());
    let mut i = 0usize;
    while i < bytes.len() {
        match bytes[i] {
            b'\'' => {
                let start = i;
                i += 1;
                while i < bytes.len() {
                    if bytes[i] == b'\'' {
                        i += 1;
                        if i < bytes.len() && bytes[i] == b'\'' {
                            i += 1;
                            continue;
                        }
                        break;
                    }
                    i += 1;
                }
                out.push_str(&sql[start..i]);
            }
            b'"' => {
                i += 1;
                let mut ident = String::new();
                while i < bytes.len() {
                    if bytes[i] == b'"' {
                        i += 1;
                        if i < bytes.len() && bytes[i] == b'"' {
                            ident.push('"');
                            i += 1;
                            continue;
                        }
                        break;
                    }
                    let ch = sql[i..].chars().next().unwrap();
                    ident.push(ch);
                    i += ch.len_utf8();
                }
                out.push('`');
                out.push_str(&ident.replace('`', "``"));
                out.push('`');
            }
            _ => {
                let ch = sql[i..].chars().next().unwrap();
                out.push(ch);
                i += ch.len_utf8();
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn source(id: &str, kind: DataSourceKind, alias: &str) -> DataSourceDefinition {
        DataSourceDefinition {
            id: DataSourceId(id.into()),
            kind,
            catalog_alias: alias.into(),
            namespace: None,
            secret_ref: "unused".into(),
            organization: None,
            default_schema: "public".into(),
            read_only: true,
            ddl_enabled: false,
            allowed_schemas: vec!["public".into(), "sales".into()],
            enabled: true,
        }
    }

    #[test]
    fn mysql_and_starrocks_single_source_pushdown_handles_aliases_and_dedup() {
        let defs = vec![
            source("m1", DataSourceKind::Mysql, "my_src"),
            source("s1", DataSourceKind::Starrocks, "sr_src"),
        ];
        let mut s = BTreeSet::new();
        s.insert(DataSourceId("m1".into()));
        let rewritten = rewrite(
            "SELECT my_src.sales.a.id, my_src.sales.b.id FROM my_src.sales.a JOIN my_src.sales.b ON my_src.sales.a.id = my_src.sales.b.id",
            &s,
            &defs,
        )
        .unwrap();
        assert!(rewritten.contains("mysql_query('my_src',"), "{rewritten}");
        assert!(
            rewritten.contains("\"__fed_output_0\" AS \"id\""),
            "{rewritten}"
        );
        assert!(
            rewritten.contains("\"__fed_output_1\" AS \"id\""),
            "{rewritten}"
        );
        assert!(rewritten.contains("`sales`.`a`"), "{rewritten}");

        let mut sr = BTreeSet::new();
        sr.insert(DataSourceId("s1".into()));
        let sr_local = "SELECT CAST(sr_src.sales.orders.id AS BIGINT) FROM sr_src.sales.orders ORDER BY 1 NULLS LAST";
        let sr_sql = rewrite(sr_local, &sr, &defs).unwrap();
        assert_eq!(sr_sql, sr_local, "{sr_sql}");
        assert!(sr_sql.contains("NULLS LAST"), "{sr_sql}");

        let sr_join = rewrite(
            "SELECT a.id FROM sr_src.sales.a JOIN sr_src.sales.b USING (id)",
            &sr,
            &defs,
        )
        .unwrap();
        assert!(sr_join.contains("mysql_query('sr_src',"), "{sr_join}");
        assert!(sr_join.contains("ON `a`.`id` = `b`.`id`"), "{sr_join}");
    }

    #[test]
    fn greenplum_cross_source_rewrites_to_postgres_query_table_function() {
        let defs = vec![
            source("gp1", DataSourceKind::Greenplum, "gp_src"),
            source("pg1", DataSourceKind::Postgres, "pg_src"),
        ];
        let mut s = BTreeSet::new();
        s.insert(DataSourceId("gp1".into()));
        s.insert(DataSourceId("pg1".into()));
        let rewritten = rewrite(
            "SELECT gp_src.public.t1.id, pg_src.public.t2.id FROM gp_src.public.t1 JOIN pg_src.public.t2 ON gp_src.public.t1.id = pg_src.public.t2.id",
            &s,
            &defs,
        )
        .unwrap();
        assert!(
            rewritten.contains("postgres_query('gp_src', 'SELECT * FROM \"public\".\"t1\"')"),
            "{rewritten}"
        );
        assert!(rewritten.contains("\"t1\".id"), "{rewritten}");
        assert!(rewritten.contains("pg_src.public.t2"), "{rewritten}");
    }

    #[test]
    fn starrocks_and_mysql_route_casts_and_pg_exprs_local_while_preserving_parameterized_local() {
        let defs = vec![
            source("s1", DataSourceKind::Starrocks, "sr_src"),
            source("m1", DataSourceKind::Mysql, "my_src"),
        ];
        let mut sr = BTreeSet::new();
        sr.insert(DataSourceId("s1".into()));
        let mut my = BTreeSet::new();
        my.insert(DataSourceId("m1".into()));

        for sql in [
            "SELECT CAST('1 day' AS INTERVAL) FROM sr_src.sales.t",
            "SELECT CAST(sr_src.sales.t.ts AS TIMESTAMPTZ) FROM sr_src.sales.t",
            "SELECT CAST(sr_src.sales.t.v AS JSON), CAST('1 day' AS INTERVAL) FROM sr_src.sales.t",
        ] {
            assert_eq!(rewrite(sql, &sr, &defs).unwrap(), sql);
        }

        let param_sql = "SELECT sr_src.sales.t.id FROM sr_src.sales.t WHERE sr_src.sales.t.id = $1";
        assert_eq!(rewrite(param_sql, &sr, &defs).unwrap(), param_sql);

        for local_sql in [
            "SELECT my_src.sales.t.a + 1 FROM my_src.sales.t",
            "SELECT my_src.sales.t.name FROM my_src.sales.t WHERE my_src.sales.t.name ILIKE '%a%'",
            "SELECT my_src.sales.t.id FROM my_src.sales.t ORDER BY 1 DESC",
            "SELECT DISTINCT ON (my_src.sales.t.a) my_src.sales.t.b FROM my_src.sales.t",
            "SELECT sum(my_src.sales.t.a) OVER (PARTITION BY my_src.sales.t.b) FROM my_src.sales.t",
        ] {
            assert_eq!(rewrite(local_sql, &my, &defs).unwrap(), local_sql);
        }
    }

    #[test]
    fn starrocks_keeps_json_cast_local() {
        let defs = vec![source("s1", DataSourceKind::Starrocks, "sr_src")];
        let mut sr = BTreeSet::new();
        sr.insert(DataSourceId("s1".into()));

        for json_sql in [
            "SELECT CAST(sr_src.sales.t.v AS JSON) FROM sr_src.sales.t",
            "SELECT CAST(sr_src.sales.t.v AS pg_catalog.json) FROM sr_src.sales.t",
        ] {
            assert_eq!(rewrite(json_sql, &sr, &defs).unwrap(), json_sql);
        }
    }

    #[test]
    fn non_utc_session_or_at_time_zone_bypasses_single_source_pushdown() {
        let defs = vec![
            source("gp1", DataSourceKind::Greenplum, "gp_src"),
            source("my1", DataSourceKind::Mysql, "my_src"),
        ];
        let mut gp = BTreeSet::new();
        gp.insert(DataSourceId("gp1".into()));
        let mut my = BTreeSet::new();
        my.insert(DataSourceId("my1".into()));

        let gp_plain =
            "SELECT gp_src.public.t.ts AT TIME ZONE 'Asia/Shanghai' FROM gp_src.public.t";
        let gp_utc = rewrite_with_timezone(
            "SELECT gp_src.public.t.id FROM gp_src.public.t",
            &gp,
            &defs,
            "UTC",
        )
        .unwrap();
        assert!(
            gp_utc.starts_with("SELECT * FROM postgres_query('gp_src',"),
            "{gp_utc}"
        );
        let bypassed_gp = rewrite_with_timezone(gp_plain, &gp, &defs, "Asia/Shanghai").unwrap();
        assert!(
            bypassed_gp.contains("postgres_query('gp_src', 'SELECT * FROM \"public\".\"t\"')")
                && bypassed_gp.contains("AT TIME ZONE 'Asia/Shanghai'"),
            "{bypassed_gp}"
        );

        let my_plain = "SELECT my_src.app.t.id FROM my_src.app.t";
        assert!(
            rewrite_with_timezone(my_plain, &my, &defs, "UTC")
                .unwrap()
                .contains("mysql_query('my_src'")
        );
        assert_eq!(
            rewrite_with_timezone(my_plain, &my, &defs, "Asia/Shanghai").unwrap(),
            my_plain
        );

        let tz_sql = "SELECT timezone('Etc/GMT-8', my_src.app.t.ts) FROM my_src.app.t";
        assert_eq!(
            rewrite_with_timezone(tz_sql, &my, &defs, "UTC").unwrap(),
            tz_sql
        );

        let at_sql = "SELECT my_src.app.t.ts AT TIME ZONE 'Etc/GMT-8' FROM my_src.app.t";
        assert_eq!(
            rewrite_with_timezone(at_sql, &my, &defs, "UTC").unwrap(),
            at_sql
        );

        let union_sql = "SELECT my_src.app.t.id FROM my_src.app.t UNION ALL SELECT my_src.app.t.id FROM my_src.app.t";
        let union_out = rewrite_with_timezone(union_sql, &my, &defs, "UTC").unwrap();
        assert!(
            union_out.contains("mysql_query('my_src'") && union_out.contains("UNION ALL"),
            "{union_out}"
        );

        // SELECT *, col falls back locally instead of risking duplicate output labels.
        let star_plus = "SELECT *, my_src.app.t.id FROM my_src.app.t";
        assert_eq!(
            rewrite_with_timezone(star_plus, &my, &defs, "UTC").unwrap(),
            star_plus
        );

        // Duplicate unaliased expressions (SELECT 1, 2 -> ?column?, ?column?) get disambiguated.
        let dup_lit = "SELECT 1, 2 FROM my_src.app.t";
        let dup_out = rewrite_with_timezone(dup_lit, &my, &defs, "UTC").unwrap();
        assert!(
            dup_out.contains("__fed_output_0") && dup_out.contains("__fed_output_1"),
            "{dup_out}"
        );

        // Greenplum cross-source rewriting covers subqueries in WHERE/HAVING/JOIN ON and ORDER BY 4-part refs.
        let gp_cross_sources =
            BTreeSet::from([DataSourceId("gp1".into()), DataSourceId("my1".into())]);
        let gp_sub = "SELECT gp_src.public.t.id FROM gp_src.public.t JOIN my_src.app.t ON gp_src.public.t.id = my_src.app.t.id AND EXISTS (SELECT 1 FROM gp_src.public.t2) WHERE gp_src.public.t.id IN (SELECT id FROM gp_src.public.t3) ORDER BY gp_src.public.t.id";
        let gp_sub_out = rewrite_with_timezone(gp_sub, &gp_cross_sources, &defs, "UTC").unwrap();
        assert!(
            gp_sub_out.contains("SELECT * FROM \"public\".\"t2\"")
                && gp_sub_out.contains("SELECT * FROM \"public\".\"t3\"")
                && gp_sub_out.contains("ORDER BY \"t\".id"),
            "{gp_sub_out}"
        );
    }
}
