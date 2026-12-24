//! DuckDB-backed pre-execution typing helpers:
//! 1) Lossless fixed-width integer bare `::numeric` / `::decimal` resolution.
//! 2) PostgreSQL set-operation (`UNION`/`INTERSECT`/`EXCEPT`) branch type checking (`42804`)
//!    and untyped string literal alignment.
use crate::error::engine_error;
use duckdb::Connection;
use modorch_fedengine_core::{EngineError, Result};
use sqlparser::{ast::*, dialect::DuckDbDialect, parser::Parser};
use std::ops::ControlFlow;

pub(super) fn prepare_query_sql(
    conn: &Connection,
    sql: &str,
    pg_adapter_loaded: bool,
) -> Result<String> {
    let lower = sql.to_ascii_lowercase();
    let check_numeric = lower.contains("numeric") || lower.contains("decimal");
    let check_setop =
        lower.contains("union") || lower.contains("intersect") || lower.contains("except");
    if !check_numeric && !check_setop {
        return Ok(sql.to_string());
    }
    let Ok(mut stmts) = Parser::parse_sql(&DuckDbDialect {}, sql) else {
        return Ok(sql.to_string());
    };
    if stmts.len() != 1 {
        return Ok(sql.to_string());
    }
    let query: &mut Query = match &mut stmts[0] {
        Statement::Query(q) => q.as_mut(),
        Statement::Explain { statement, .. } => {
            let Statement::Query(q) = statement.as_mut() else {
                return Ok(sql.to_string());
            };
            q.as_mut()
        }
        _ => return Ok(sql.to_string()),
    };

    let mut changed = false;
    if check_numeric && ast_contains_bare_numeric_cast(query) {
        let mut resolver = BareNumericResolver {
            conn,
            pg_adapter_loaded,
            changed: false,
            error: None,
        };
        resolver.walk_query(query, &[], false);
        if let Some(err) = resolver.error {
            return Err(err);
        }
        changed |= resolver.changed;
    }
    if check_setop && ast_contains_set_op(query) {
        let mut checker = SetOpChecker {
            conn,
            pg_adapter_loaded,
            changed: false,
        };
        checker.walk_query(query, &[], false, false)?;
        changed |= checker.changed;
    }

    if changed {
        Ok(stmts.remove(0).to_string())
    } else {
        Ok(sql.to_string())
    }
}

fn is_bare_numeric_cast(expr: &Expr, ty: &DataType) -> bool {
    if matches!(expr, Expr::Value(v) if matches!(v.value, Value::Null | Value::Placeholder(_))) {
        return false;
    }
    match ty {
        DataType::Numeric(ExactNumberInfo::None)
        | DataType::Decimal(ExactNumberInfo::None)
        | DataType::Dec(ExactNumberInfo::None) => true,
        DataType::Custom(name, mods) if mods.is_empty() => {
            let lower = name.to_string().to_ascii_lowercase();
            matches!(
                lower.as_str(),
                "numeric" | "decimal" | "dec" | "pg_catalog.numeric" | "pg_catalog.decimal"
            )
        }
        _ => false,
    }
}

fn ast_contains_bare_numeric_cast(query: &Query) -> bool {
    visit_expressions(query, |e| {
        if let Expr::Cast {
            expr, data_type, ..
        } = e
            && is_bare_numeric_cast(expr, data_type)
        {
            ControlFlow::Break(())
        } else {
            ControlFlow::Continue(())
        }
    })
    .is_break()
}

fn ast_contains_set_op(query: &Query) -> bool {
    let mut found = false;
    fn walk_q(q: &Query, found: &mut bool) {
        if *found {
            return;
        }
        if let Some(with) = &q.with {
            for cte in &with.cte_tables {
                walk_q(&cte.query, found);
            }
        }
        walk_se(&q.body, found);
        if let Some(order_by) = &q.order_by {
            let _ = visit_expressions(order_by, |e| {
                match e {
                    Expr::Subquery(sub)
                    | Expr::InSubquery { subquery: sub, .. }
                    | Expr::Exists { subquery: sub, .. } => walk_q(sub, found),
                    _ => {}
                }
                if *found {
                    ControlFlow::Break(())
                } else {
                    ControlFlow::Continue(())
                }
            });
        }
    }
    fn walk_se(se: &SetExpr, found: &mut bool) {
        if *found {
            return;
        }
        match se {
            SetExpr::SetOperation { .. } => {
                *found = true;
            }
            SetExpr::Query(q) => walk_q(q, found),
            SetExpr::Select(s) => {
                for twj in &s.from {
                    walk_tf(&twj.relation, found);
                    for j in &twj.joins {
                        walk_tf(&j.relation, found);
                    }
                }
                let _ = visit_expressions(s.as_ref(), |e| {
                    match e {
                        Expr::Subquery(sub)
                        | Expr::InSubquery { subquery: sub, .. }
                        | Expr::Exists { subquery: sub, .. } => walk_q(sub, found),
                        _ => {}
                    }
                    if *found {
                        ControlFlow::Break(())
                    } else {
                        ControlFlow::Continue(())
                    }
                });
            }
            _ => {}
        }
    }
    fn walk_tf(tf: &TableFactor, found: &mut bool) {
        match tf {
            TableFactor::Derived { subquery, .. } => walk_q(subquery, found),
            TableFactor::NestedJoin {
                table_with_joins, ..
            } => {
                walk_tf(&table_with_joins.relation, found);
                for j in &table_with_joins.joins {
                    walk_tf(&j.relation, found);
                }
            }
            _ => {}
        }
    }
    walk_q(query, &mut found);
    found
}

fn bare_numeric_target_precision(duck_type: &str) -> Option<u64> {
    match normalize_duckdb_base_type(duck_type).as_str() {
        "TINYINT" | "INT1" | "UTINYINT" | "UINT8" => Some(3),
        "SMALLINT" | "INT2" | "SHORT" | "USMALLINT" | "UINT16" => Some(5),
        "INTEGER" | "INT" | "INT4" | "SIGNED" | "UINTEGER" | "UINT32" => Some(10),
        "BIGINT" | "INT8" | "LONG" => Some(19),
        "UBIGINT" | "UINT64" => Some(20),
        "HUGEINT" | "INT128" | "UHUGEINT" | "UINT128" => Some(38),
        _ => None,
    }
}

fn infer_ast_lossless_integer_precision(arg: &Expr) -> Option<u64> {
    match arg {
        Expr::Nested(inner) => infer_ast_lossless_integer_precision(inner),
        Expr::Value(v) => match &v.value {
            Value::Number(s, _) if !s.contains(['.', 'e', 'E']) => {
                if s.parse::<i32>().is_ok() {
                    Some(10)
                } else if s.parse::<i64>().is_ok() {
                    Some(19)
                } else if s.parse::<u64>().is_ok() {
                    Some(20)
                } else if s.parse::<i128>().is_ok() {
                    Some(38)
                } else {
                    None
                }
            }
            _ => None,
        },
        Expr::UnaryOp {
            op: UnaryOperator::Minus | UnaryOperator::Plus,
            expr,
        } => {
            if let Expr::Value(v) = expr.as_ref()
                && let Value::Number(s, _) = &v.value
                && !s.contains(['.', 'e', 'E'])
            {
                let lit = if matches!(
                    arg,
                    Expr::UnaryOp {
                        op: UnaryOperator::Minus,
                        ..
                    }
                ) {
                    format!("-{s}")
                } else {
                    s.clone()
                };
                if lit.parse::<i32>().is_ok() {
                    Some(10)
                } else if lit.parse::<i64>().is_ok() {
                    Some(19)
                } else if lit.parse::<i128>().is_ok() {
                    Some(38)
                } else {
                    None
                }
            } else {
                None
            }
        }
        Expr::Cast { data_type, .. } => {
            let lower = data_type.to_string().to_ascii_lowercase();
            let base = lower.strip_prefix("pg_catalog.").unwrap_or(&lower);
            match base {
                "tinyint" | "int1" | "utinyint" => Some(3),
                "smallint" | "int2" | "usmallint" => Some(5),
                "integer" | "int" | "int4" | "uinteger" => Some(10),
                "bigint" | "int8" => Some(19),
                "ubigint" => Some(20),
                "hugeint" | "int128" | "uhugeint" => Some(38),
                _ => None,
            }
        }
        _ => None,
    }
}

struct BareNumericResolver<'a> {
    conn: &'a Connection,
    pg_adapter_loaded: bool,
    changed: bool,
    error: Option<EngineError>,
}

impl<'a> BareNumericResolver<'a> {
    fn walk_query(&mut self, query: &mut Query, enclosing_ctes: &[Cte], enclosing_rec: bool) {
        if self.error.is_some() {
            return;
        }
        let mut combined_ctes: Vec<Cte> = enclosing_ctes.to_vec();
        let mut combined_rec = enclosing_rec;
        if let Some(with) = &mut query.with {
            combined_rec |= with.recursive;
            for cte in &mut with.cte_tables {
                self.walk_query(&mut cte.query, &combined_ctes, combined_rec);
                combined_ctes.push(cte.clone());
            }
        }
        let with_for_probe = if combined_ctes.is_empty() {
            None
        } else {
            Some(With {
                with_token: sqlparser::ast::helpers::attached_token::AttachedToken::empty(),
                recursive: combined_rec,
                cte_tables: combined_ctes.clone(),
            })
        };
        let order_by_clone = query.order_by.clone();
        self.walk_set_expr(&mut query.body, &combined_ctes, combined_rec);
        if let Some(order_by) = &mut query.order_by {
            let _ = visit_expressions_mut(order_by, |e| {
                if let Expr::Subquery(sub)
                | Expr::InSubquery { subquery: sub, .. }
                | Expr::Exists { subquery: sub, .. } = e
                {
                    self.walk_query(sub, &combined_ctes, combined_rec);
                }
                ControlFlow::<()>::Continue(())
            });
            self.rewrite_direct_casts_in_node(
                order_by,
                None,
                with_for_probe.as_ref(),
                Some(query.body.as_ref()),
                order_by_clone.as_ref(),
            );
        }
        if let Some(limit_clause) = &mut query.limit_clause {
            self.rewrite_direct_casts_in_node(
                limit_clause,
                None,
                with_for_probe.as_ref(),
                None,
                None,
            );
        }
    }

    fn walk_set_expr(&mut self, se: &mut SetExpr, ctes: &[Cte], rec: bool) {
        match se {
            SetExpr::Select(select) => self.walk_select(select, ctes, rec),
            SetExpr::Query(q) => self.walk_query(q, ctes, rec),
            SetExpr::SetOperation { left, right, .. } => {
                self.walk_set_expr(left, ctes, rec);
                self.walk_set_expr(right, ctes, rec);
            }
            _ => {}
        }
    }

    fn walk_select(&mut self, select: &mut Select, ctes: &[Cte], rec: bool) {
        let mut outer_subquery_depth = 0usize;
        struct SelectSubqueryWalker<'a, 'b> {
            resolver: &'a mut BareNumericResolver<'b>,
            ctes: &'a [Cte],
            rec: bool,
            depth: &'a mut usize,
        }
        impl VisitorMut for SelectSubqueryWalker<'_, '_> {
            type Break = ();
            fn pre_visit_query(&mut self, q: &mut Query) -> ControlFlow<()> {
                if *self.depth == 0 {
                    self.resolver.walk_query(q, self.ctes, self.rec);
                }
                *self.depth += 1;
                ControlFlow::Continue(())
            }
            fn post_visit_query(&mut self, _: &mut Query) -> ControlFlow<()> {
                *self.depth = self.depth.saturating_sub(1);
                ControlFlow::Continue(())
            }
        }
        let mut walker = SelectSubqueryWalker {
            resolver: self,
            ctes,
            rec,
            depth: &mut outer_subquery_depth,
        };
        let _ = VisitMut::visit(select, &mut walker);

        let with_for_probe = if ctes.is_empty() {
            None
        } else {
            Some(With {
                with_token: sqlparser::ast::helpers::attached_token::AttachedToken::empty(),
                recursive: rec,
                cte_tables: ctes.to_vec(),
            })
        };
        let select_snapshot = select.clone();
        self.rewrite_direct_casts_in_node(
            select,
            Some(&select_snapshot),
            with_for_probe.as_ref(),
            None,
            None,
        );
    }

    fn rewrite_direct_casts_in_node<V: VisitMut>(
        &mut self,
        node: &mut V,
        select_ctx: Option<&Select>,
        with_ctx: Option<&With>,
        body_for_sort: Option<&SetExpr>,
        _order: Option<&OrderBy>,
    ) {
        let mut skip_subquery_depth = 0usize;
        struct DirectCaster<'a, 'b> {
            outer: &'a mut BareNumericResolver<'b>,
            select_ctx: Option<&'a Select>,
            with_ctx: Option<&'a With>,
            body_for_sort: Option<&'a SetExpr>,
            subquery_depth: &'a mut usize,
        }
        impl VisitorMut for DirectCaster<'_, '_> {
            type Break = ();
            fn pre_visit_query(&mut self, _: &mut Query) -> ControlFlow<()> {
                *self.subquery_depth += 1;
                ControlFlow::Continue(())
            }
            fn post_visit_query(&mut self, _: &mut Query) -> ControlFlow<()> {
                *self.subquery_depth = self.subquery_depth.saturating_sub(1);
                ControlFlow::Continue(())
            }
            fn post_visit_expr(&mut self, expr: &mut Expr) -> ControlFlow<()> {
                if self.outer.error.is_some() {
                    return ControlFlow::Break(());
                }
                if *self.subquery_depth > 0 {
                    return ControlFlow::Continue(());
                }
                if let Expr::Cast {
                    expr: inner,
                    data_type,
                    ..
                } = expr
                    && is_bare_numeric_cast(inner, data_type)
                {
                    let precision = infer_ast_lossless_integer_precision(inner).or_else(|| {
                        self.outer.probe_integer_precision(
                            inner,
                            self.select_ctx,
                            self.with_ctx,
                            self.body_for_sort,
                        )
                    });
                    if let Some(p) = precision
                        && (1..=38).contains(&p)
                    {
                        *data_type = DataType::Numeric(ExactNumberInfo::PrecisionAndScale(p, 0));
                        self.outer.changed = true;
                    } else {
                        self.outer.error = Some(EngineError::unsupported(
                            "bare numeric cast requires integer input or explicit numeric(p, s)",
                        ));
                        return ControlFlow::Break(());
                    }
                }
                ControlFlow::Continue(())
            }
        }
        let mut caster = DirectCaster {
            outer: self,
            select_ctx,
            with_ctx,
            body_for_sort,
            subquery_depth: &mut skip_subquery_depth,
        };
        let _ = VisitMut::visit(node, &mut caster);
    }

    fn probe_integer_precision(
        &self,
        arg: &Expr,
        select_ctx: Option<&Select>,
        with_ctx: Option<&With>,
        body_for_sort: Option<&SetExpr>,
    ) -> Option<u64> {
        if let Some(sel) = select_ctx {
            let mut probe = sel.clone();
            probe.distinct = None;
            probe.into = None;
            probe.projection = vec![SelectItem::UnnamedExpr(arg.clone())];
            probe.selection = None;
            if !expr_contains_aggregate(arg) {
                probe.group_by = GroupByExpr::Expressions(vec![], vec![]);
            }
            probe.having = None;
            probe.qualify = None;
            if !expr_contains_window(arg) {
                probe.named_window = vec![];
            }
            probe.sort_by = vec![];
            let probe_query = Query {
                with: with_ctx.cloned(),
                body: Box::new(SetExpr::Select(Box::new(probe))),
                order_by: None,
                limit_clause: None,
                fetch: None,
                locks: vec![],
                for_clause: None,
                settings: None,
                format_clause: None,
                pipe_operators: vec![],
            };
            if let Some(p) = self.describe_single_col_precision(&probe_query.to_string()) {
                return Some(p);
            }
            let has_nonempty_group_by = matches!(
                probe_query.body.as_ref(),
                SetExpr::Select(s)
                    if !matches!(&s.group_by, GroupByExpr::Expressions(e, _) if e.is_empty())
            );
            if has_nonempty_group_by {
                let mut retry = probe_query;
                if let SetExpr::Select(ref mut s) = *retry.body {
                    s.group_by = GroupByExpr::Expressions(vec![], vec![]);
                }
                if let Some(p) = self.describe_single_col_precision(&retry.to_string()) {
                    return Some(p);
                }
            }
        }
        if let Some(body) = body_for_sort {
            let sub_q = Query {
                with: None,
                body: Box::new(body.clone()),
                order_by: None,
                limit_clause: None,
                fetch: None,
                locks: vec![],
                for_clause: None,
                settings: None,
                format_clause: None,
                pipe_operators: vec![],
            };
            let sql = if let Some(with) = with_ctx {
                format!("{with} SELECT ({arg}) FROM ({sub_q}) AS __fed_bare_num_probe")
            } else {
                format!("SELECT ({arg}) FROM ({sub_q}) AS __fed_bare_num_probe")
            };
            return self.describe_single_col_precision(&sql);
        }
        None
    }

    fn describe_single_col_precision(&self, probe_sql: &str) -> Option<u64> {
        let exec_sql = modorch_fedengine_pg_compat::execution_sql_with_pg_adapter(
            probe_sql,
            self.pg_adapter_loaded,
        )
        .unwrap_or_else(|_| probe_sql.to_string());
        let cols = describe_branch_columns(self.conn, &exec_sql).ok()?;
        if cols.len() != 1 {
            return None;
        }
        bare_numeric_target_precision(&cols[0])
    }
}

fn expr_contains_aggregate(expr: &Expr) -> bool {
    visit_expressions(expr, |e| {
        if let Expr::Function(f) = e
            && f.over.is_none()
            && (f.filter.is_some()
                || !f.within_group.is_empty()
                || matches!(
                    f.name.to_string().to_ascii_lowercase().as_str(),
                    "count"
                        | "sum"
                        | "avg"
                        | "min"
                        | "max"
                        | "string_agg"
                        | "array_agg"
                        | "bool_and"
                        | "bool_or"
                        | "stddev"
                        | "stddev_samp"
                        | "stddev_pop"
                        | "variance"
                        | "var_samp"
                        | "var_pop"
                ))
        {
            ControlFlow::Break(())
        } else {
            ControlFlow::Continue(())
        }
    })
    .is_break()
}

fn expr_contains_window(expr: &Expr) -> bool {
    visit_expressions(expr, |e| {
        if let Expr::Function(f) = e
            && f.over.is_some()
        {
            ControlFlow::Break(())
        } else {
            ControlFlow::Continue(())
        }
    })
    .is_break()
}

struct SetOpChecker<'a> {
    conn: &'a Connection,
    pg_adapter_loaded: bool,
    changed: bool,
}

impl<'a> SetOpChecker<'a> {
    fn walk_query(
        &mut self,
        query: &mut Query,
        enclosing_ctes: &[Cte],
        enclosing_rec: bool,
        in_recursive_body: bool,
    ) -> Result<()> {
        let mut combined_ctes: Vec<Cte> = enclosing_ctes.to_vec();
        let mut combined_rec = enclosing_rec;
        if let Some(with) = &mut query.with {
            let cte_body_rec = in_recursive_body || with.recursive;
            combined_rec |= with.recursive;
            for cte in &mut with.cte_tables {
                self.walk_query(&mut cte.query, &combined_ctes, combined_rec, cte_body_rec)?;
                combined_ctes.push(cte.clone());
            }
        }
        self.walk_set_expr(
            &mut query.body,
            &combined_ctes,
            combined_rec,
            in_recursive_body,
        )?;
        if let Some(order_by) = &mut query.order_by {
            let mut sub_err: Option<EngineError> = None;
            let _ = visit_expressions_mut(order_by, |e| {
                if let Expr::Subquery(sub)
                | Expr::InSubquery { subquery: sub, .. }
                | Expr::Exists { subquery: sub, .. } = e
                    && let Err(err) =
                        self.walk_query(sub, &combined_ctes, combined_rec, in_recursive_body)
                {
                    sub_err = Some(err);
                    return ControlFlow::Break(());
                }
                ControlFlow::Continue(())
            });
            if let Some(err) = sub_err {
                return Err(err);
            }
        }
        Ok(())
    }

    fn walk_set_expr(
        &mut self,
        se: &mut SetExpr,
        ctes: &[Cte],
        rec: bool,
        in_recursive_body: bool,
    ) -> Result<()> {
        match se {
            SetExpr::SetOperation {
                op,
                set_quantifier: _,
                left: _,
                right: _,
            } => {
                let op_copy = *op;
                let mut branches: Vec<&mut SetExpr> = Vec::new();
                collect_set_op_branches_mut(op_copy, se, &mut branches);
                for branch in &mut branches {
                    self.walk_set_expr(branch, ctes, rec, in_recursive_body)?;
                }
                if !in_recursive_body {
                    self.check_branches(op_copy, &mut branches, ctes, rec)?;
                }
                Ok(())
            }
            SetExpr::Select(select) => self.walk_select(select, ctes, rec, in_recursive_body),
            SetExpr::Query(inner) => self.walk_query(inner, ctes, rec, in_recursive_body),
            _ => Ok(()),
        }
    }

    fn walk_select(
        &mut self,
        select: &mut Select,
        ctes: &[Cte],
        rec: bool,
        in_recursive_body: bool,
    ) -> Result<()> {
        let mut depth = 0usize;
        let mut sub_err: Option<EngineError> = None;
        struct SelectSubqueryChecker<'a, 'b> {
            checker: &'a mut SetOpChecker<'b>,
            ctes: &'a [Cte],
            rec: bool,
            in_recursive_body: bool,
            depth: &'a mut usize,
            err: &'a mut Option<EngineError>,
        }
        impl VisitorMut for SelectSubqueryChecker<'_, '_> {
            type Break = ();
            fn pre_visit_query(&mut self, q: &mut Query) -> ControlFlow<()> {
                if *self.depth == 0
                    && let Err(e) =
                        self.checker
                            .walk_query(q, self.ctes, self.rec, self.in_recursive_body)
                {
                    *self.err = Some(e);
                    return ControlFlow::Break(());
                }
                *self.depth += 1;
                ControlFlow::Continue(())
            }
            fn post_visit_query(&mut self, _: &mut Query) -> ControlFlow<()> {
                *self.depth = self.depth.saturating_sub(1);
                ControlFlow::Continue(())
            }
        }
        let mut walker = SelectSubqueryChecker {
            checker: self,
            ctes,
            rec,
            in_recursive_body,
            depth: &mut depth,
            err: &mut sub_err,
        };
        let _ = VisitMut::visit(select, &mut walker);
        if let Some(err) = sub_err {
            return Err(err);
        }
        Ok(())
    }

    fn check_branches(
        &mut self,
        op: SetOperator,
        branches: &mut [&mut SetExpr],
        ctes: &[Cte],
        rec: bool,
    ) -> Result<()> {
        if branches.len() < 2 {
            return Ok(());
        }
        let op_name = match op {
            SetOperator::Union => "UNION",
            SetOperator::Intersect => "INTERSECT",
            SetOperator::Except => "EXCEPT",
            _ => return Ok(()),
        };
        let mut branch_cols: Vec<Vec<String>> = Vec::with_capacity(branches.len());
        let mut col_count: Option<usize> = None;
        for branch in branches.iter() {
            let branch_sql = deparse_set_op_branch(branch, ctes, rec);
            let exec_sql = modorch_fedengine_pg_compat::execution_sql_with_pg_adapter(
                &branch_sql,
                self.pg_adapter_loaded,
            )
            .unwrap_or(branch_sql);
            let Ok(cols) = describe_branch_columns(self.conn, &exec_sql) else {
                return Ok(());
            };
            if cols.is_empty() {
                return Ok(());
            }
            match col_count {
                None => col_count = Some(cols.len()),
                Some(n) if n != cols.len() => return Ok(()),
                Some(_) => {}
            }
            branch_cols.push(cols);
        }
        let Some(col_count) = col_count else {
            return Ok(());
        };
        for col_idx in 0..col_count {
            let mut first_cat: Option<PgTypeCategory> = None;
            let mut first_type = String::new();
            let mut concrete_types: Vec<String> = Vec::with_capacity(branches.len());
            for (branch, cols) in branches.iter().zip(&branch_cols) {
                let col_type = &cols[col_idx];
                if is_unknown_leaf_column(branch, col_idx) {
                    continue;
                }
                let cat = pg_set_op_type_category(col_type);
                if cat.is_unknown() {
                    continue;
                }
                concrete_types.push(col_type.clone());
                match &first_cat {
                    None => {
                        first_cat = Some(cat);
                        first_type = col_type.clone();
                    }
                    Some(prev) if !cats_compatible(prev, &cat) => {
                        return Err(EngineError::new(
                            "42804",
                            format!(
                                "{op_name} types {} and {} cannot be matched",
                                format_duckdb_type_as_pg(&first_type),
                                format_duckdb_type_as_pg(col_type)
                            ),
                        ));
                    }
                    _ => {}
                }
            }
            if let Some(cat) = &first_cat
                && !matches!(
                    cat,
                    PgTypeCategory::Unknown | PgTypeCategory::Scalar(PgScalarCategory::String)
                )
                && let Some(target_type) =
                    choose_common_cast_type(cat, &concrete_types, branches, col_idx)
            {
                let cat_matches_concrete =
                    !matches!(cat, PgTypeCategory::Scalar(PgScalarCategory::String));
                if cat_matches_concrete {
                    for (branch, cols) in branches.iter_mut().zip(&branch_cols) {
                        let allow_values_mixed =
                            matches!(unwrap_set_query(branch), SetExpr::Values(_))
                                && !matches!(
                                    pg_set_op_type_category(&cols[col_idx]),
                                    PgTypeCategory::Scalar(PgScalarCategory::String)
                                );
                        if cast_unknown_leaf_strings(
                            branch,
                            col_idx,
                            &target_type,
                            allow_values_mixed,
                        ) {
                            self.changed = true;
                        }
                    }
                }
            }
        }
        Ok(())
    }
}

fn collect_set_op_branches_mut<'a>(
    op: SetOperator,
    expr: &'a mut SetExpr,
    out: &mut Vec<&'a mut SetExpr>,
) {
    let matches_same = matches!(
        expr,
        SetExpr::SetOperation { op: cur_op, .. } if *cur_op == op
    );
    if matches_same {
        let SetExpr::SetOperation { left, right, .. } = expr else {
            unreachable!()
        };
        collect_set_op_branches_mut(op, left, out);
        collect_set_op_branches_mut(op, right, out);
    } else {
        out.push(expr);
    }
}

fn deparse_set_op_branch(branch: &SetExpr, ctes: &[Cte], rec: bool) -> String {
    let mut inner = match branch {
        SetExpr::Query(q) => {
            let mut cloned = q.as_ref().clone();
            cloned.order_by = None;
            cloned.limit_clause = None;
            cloned.fetch = None;
            cloned.locks = vec![];
            cloned
        }
        other => Query {
            with: None,
            body: Box::new(other.clone()),
            order_by: None,
            limit_clause: None,
            fetch: None,
            locks: vec![],
            for_clause: None,
            settings: None,
            format_clause: None,
            pipe_operators: vec![],
        },
    };
    if !ctes.is_empty() {
        let mut merged_ctes = ctes.to_vec();
        let mut merged_rec = rec;
        if let Some(existing_with) = inner.with.take() {
            merged_rec |= existing_with.recursive;
            merged_ctes.extend(existing_with.cte_tables);
        }
        inner.with = Some(With {
            with_token: sqlparser::ast::helpers::attached_token::AttachedToken::empty(),
            recursive: merged_rec,
            cte_tables: merged_ctes,
        });
    }
    inner.to_string()
}

fn describe_branch_columns(conn: &Connection, sql: &str) -> Result<Vec<String>> {
    let mut stmt = conn
        .prepare(&format!("DESCRIBE {sql}"))
        .map_err(engine_error)?;
    let nulls = vec![duckdb::types::Value::Null; stmt.parameter_count()];
    let mut rows = stmt
        .query(duckdb::params_from_iter(nulls.iter()))
        .map_err(engine_error)?;
    let mut types = Vec::new();
    while let Some(row) = rows.next().map_err(engine_error)? {
        let data_type: String = row.get(1).map_err(engine_error)?;
        types.push(data_type);
    }
    Ok(types)
}

fn unwrap_set_query(branch: &SetExpr) -> &SetExpr {
    let mut cur = branch;
    while let SetExpr::Query(q) = cur
        && q.with.is_none()
    {
        cur = &q.body;
    }
    cur
}

fn unwrap_set_query_mut(branch: &mut SetExpr) -> &mut SetExpr {
    let mut cur = branch;
    while matches!(cur, SetExpr::Query(q) if q.with.is_none()) {
        let SetExpr::Query(q) = cur else {
            unreachable!()
        };
        cur = &mut q.body;
    }
    cur
}

fn is_unknown_literal_expr(expr: &Expr) -> bool {
    match expr {
        Expr::Nested(inner) => is_unknown_literal_expr(inner),
        Expr::Value(v) => matches!(v.value, Value::Null | Value::SingleQuotedString(_)),
        _ => false,
    }
}

fn is_unknown_leaf_column(branch: &SetExpr, col_idx: usize) -> bool {
    match unwrap_set_query(branch) {
        SetExpr::Select(s) => {
            if s.projection.iter().any(|p| {
                matches!(
                    p,
                    SelectItem::Wildcard(_) | SelectItem::QualifiedWildcard(_, _)
                )
            }) {
                return false;
            }
            match s.projection.get(col_idx) {
                Some(SelectItem::UnnamedExpr(e) | SelectItem::ExprWithAlias { expr: e, .. }) => {
                    is_unknown_literal_expr(e)
                }
                _ => false,
            }
        }
        SetExpr::Values(v) => {
            !v.rows.is_empty()
                && v.rows
                    .iter()
                    .all(|row| row.get(col_idx).is_some_and(is_unknown_literal_expr))
        }
        _ => false,
    }
}

fn cast_string_literal(expr: &mut Expr, target_type: &DataType) -> bool {
    match expr {
        Expr::Nested(inner) => cast_string_literal(inner, target_type),
        Expr::Value(v) if matches!(v.value, Value::SingleQuotedString(_)) => {
            *expr = Expr::Cast {
                kind: CastKind::Cast,
                expr: Box::new(expr.clone()),
                data_type: target_type.clone(),
                array: false,
                format: None,
            };
            true
        }
        _ => false,
    }
}

fn cast_unknown_leaf_strings(
    branch: &mut SetExpr,
    col_idx: usize,
    target_type: &DataType,
    allow_values_mixed: bool,
) -> bool {
    let is_all_unknown = is_unknown_leaf_column(branch, col_idx);
    if !is_all_unknown && !allow_values_mixed {
        return false;
    }
    let mut changed = false;
    match unwrap_set_query_mut(branch) {
        SetExpr::Select(s) if is_all_unknown => {
            if let Some(SelectItem::UnnamedExpr(e) | SelectItem::ExprWithAlias { expr: e, .. }) =
                s.projection.get_mut(col_idx)
            {
                changed |= cast_string_literal(e, target_type);
            }
        }
        SetExpr::Values(v) => {
            for row in &mut v.rows {
                if let Some(e) = row.get_mut(col_idx) {
                    changed |= cast_string_literal(e, target_type);
                }
            }
        }
        _ => {}
    }
    changed
}

fn normalize_duckdb_base_type(duck_type: &str) -> String {
    let norm = duck_type.trim().to_ascii_uppercase();
    if let Some(open) = norm.find('(') {
        if let Some(rel_close) = norm[open..].find(')') {
            let combined = format!("{} {}", &norm[..open], &norm[open + rel_close + 1..]);
            combined.split_whitespace().collect::<Vec<_>>().join(" ")
        } else {
            norm[..open]
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ")
        }
    } else {
        norm.split_whitespace().collect::<Vec<_>>().join(" ")
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PgScalarCategory {
    Numeric,
    String,
    Boolean,
    Binary,
    Timestamp,
    Time,
    Interval,
    Uuid,
    Json,
}

#[derive(Clone, PartialEq, Eq)]
enum PgTypeCategory {
    Unknown,
    Scalar(PgScalarCategory),
    Array(Box<PgTypeCategory>),
    Other(String),
}

impl PgTypeCategory {
    fn is_unknown(&self) -> bool {
        matches!(self, Self::Unknown)
    }
}

fn cats_compatible(a: &PgTypeCategory, b: &PgTypeCategory) -> bool {
    match (a, b) {
        (PgTypeCategory::Unknown, _) | (_, PgTypeCategory::Unknown) => true,
        (PgTypeCategory::Array(ea), PgTypeCategory::Array(eb)) => cats_compatible(ea, eb),
        _ => a == b,
    }
}

fn pg_set_op_type_category(duck_type: &str) -> PgTypeCategory {
    let norm = normalize_duckdb_base_type(duck_type);
    if let Some(inner) = norm.strip_suffix("[]") {
        return PgTypeCategory::Array(Box::new(pg_set_op_type_category(inner.trim())));
    }
    match norm.as_str() {
        "" | "SQLNULL" | "UNKNOWN" | "ANY" | "NULL" | "\"NULL\"" => PgTypeCategory::Unknown,
        "TINYINT" | "SMALLINT" | "INTEGER" | "BIGINT" | "HUGEINT" | "UTINYINT" | "USMALLINT"
        | "UINTEGER" | "UBIGINT" | "UHUGEINT" | "INT1" | "INT2" | "INT4" | "INT8" | "INT"
        | "INT128" | "UINT4" | "UINT64" | "FLOAT" | "FLOAT4" | "REAL" | "DOUBLE" | "FLOAT8"
        | "DOUBLE PRECISION" | "DECIMAL" | "NUMERIC" => {
            PgTypeCategory::Scalar(PgScalarCategory::Numeric)
        }
        "VARCHAR" | "TEXT" | "STRING" | "CHAR" | "BPCHAR" | "NVARCHAR" | "CHARACTER VARYING" => {
            PgTypeCategory::Scalar(PgScalarCategory::String)
        }
        "BOOLEAN" | "BOOL" => PgTypeCategory::Scalar(PgScalarCategory::Boolean),
        "BLOB" | "BYTEA" | "VARBINARY" | "BINARY" => {
            PgTypeCategory::Scalar(PgScalarCategory::Binary)
        }
        "DATE"
        | "TIMESTAMP"
        | "TIMESTAMP WITHOUT TIME ZONE"
        | "TIMESTAMP_S"
        | "TIMESTAMP_MS"
        | "TIMESTAMP_NS"
        | "TIMESTAMP WITH TIME ZONE"
        | "TIMESTAMPTZ" => PgTypeCategory::Scalar(PgScalarCategory::Timestamp),
        "TIME" | "TIME WITHOUT TIME ZONE" | "TIME WITH TIME ZONE" | "TIMETZ" => {
            PgTypeCategory::Scalar(PgScalarCategory::Time)
        }
        "INTERVAL" => PgTypeCategory::Scalar(PgScalarCategory::Interval),
        "UUID" => PgTypeCategory::Scalar(PgScalarCategory::Uuid),
        "JSON" | "JSONB" => PgTypeCategory::Scalar(PgScalarCategory::Json),
        _ => PgTypeCategory::Other(norm),
    }
}

fn string_literal_value(expr: &Expr) -> Option<&str> {
    match expr {
        Expr::Nested(inner) => string_literal_value(inner),
        Expr::Value(v) => match &v.value {
            Value::SingleQuotedString(s) => Some(s.as_str()),
            _ => None,
        },
        _ => None,
    }
}

fn parse_decimal_string_dims(s: &str) -> Option<(i64, i64)> {
    let t = s.trim();
    let t = t.strip_prefix(['+', '-']).unwrap_or(t);
    if t.is_empty() || t.contains(['e', 'E']) {
        return None;
    }
    let mut parts = t.split('.');
    let int_raw = parts.next().unwrap_or("");
    let frac_raw = parts.next();
    if parts.next().is_some() {
        return None;
    }
    if !int_raw.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let frac_len = match frac_raw {
        None => {
            if int_raw.is_empty() {
                return None;
            }
            0i64
        }
        Some(f) => {
            if (int_raw.is_empty() && f.is_empty()) || !f.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            f.len() as i64
        }
    };
    let int_trimmed = int_raw.trim_start_matches('0');
    let int_len = int_trimmed.len().max(1) as i64;
    Some((int_len, frac_len))
}

fn collect_branch_decimal_dims(
    branches: &[&mut SetExpr],
    col_idx: usize,
    max_int_digits: &mut i64,
    max_scale: &mut i64,
) {
    for branch in branches {
        let mut inspect_expr = |e: &Expr| {
            if let Some(s) = string_literal_value(e)
                && let Some((int_d, scale)) = parse_decimal_string_dims(s)
            {
                *max_int_digits = (*max_int_digits).max(int_d);
                *max_scale = (*max_scale).max(scale);
            }
        };
        match unwrap_set_query(branch) {
            SetExpr::Select(s) => {
                if let Some(
                    SelectItem::UnnamedExpr(e) | SelectItem::ExprWithAlias { expr: e, .. },
                ) = s.projection.get(col_idx)
                {
                    inspect_expr(e);
                }
            }
            SetExpr::Values(v) => {
                for row in &v.rows {
                    if let Some(e) = row.get(col_idx) {
                        inspect_expr(e);
                    }
                }
            }
            _ => {}
        }
    }
}

fn parse_decimal_dims(duck_type: &str) -> Option<(u64, i64)> {
    let upper = duck_type.trim().to_ascii_uppercase();
    let inner = upper
        .strip_prefix("DECIMAL(")
        .or_else(|| upper.strip_prefix("NUMERIC("))?
        .strip_suffix(')')?;
    let mut parts = inner.split(',');
    let p = parts.next()?.trim().parse::<u64>().ok()?;
    let s = parts
        .next()
        .map(|v| v.trim().parse::<i64>())
        .transpose()
        .ok()?
        .unwrap_or(0);
    if (1..=38).contains(&p) && s >= 0 && s <= p as i64 {
        Some((p, s))
    } else {
        None
    }
}

fn choose_common_cast_type(
    cat: &PgTypeCategory,
    concrete_types: &[String],
    branches: &[&mut SetExpr],
    col_idx: usize,
) -> Option<DataType> {
    if concrete_types.is_empty() {
        return None;
    }
    let PgTypeCategory::Scalar(scalar) = cat else {
        return None;
    };
    match scalar {
        PgScalarCategory::Numeric => {
            let mut best_rank = 0u8;
            let mut best_type: Option<DataType> = None;
            let mut max_int_digits: i64 = 0;
            let mut max_scale: i64 = 0;
            for dt in concrete_types {
                match normalize_duckdb_base_type(dt).as_str() {
                    "TINYINT" | "INT1" | "SMALLINT" | "INT2" => {
                        if best_rank < 1 {
                            best_rank = 1;
                            best_type = Some(DataType::SmallInt(None));
                        }
                        max_int_digits = max_int_digits.max(5);
                    }
                    "INTEGER" | "INT4" | "INT" | "UTINYINT" | "USMALLINT" => {
                        if best_rank < 2 {
                            best_rank = 2;
                            best_type = Some(DataType::Integer(None));
                        }
                        max_int_digits = max_int_digits.max(10);
                    }
                    "BIGINT" | "INT8" | "UINTEGER" | "UINT4" => {
                        if best_rank < 3 {
                            best_rank = 3;
                            best_type = Some(DataType::BigInt(None));
                        }
                        max_int_digits = max_int_digits.max(19);
                    }
                    "DECIMAL" | "NUMERIC" => {
                        best_rank = best_rank.max(4);
                        if let Some((p, s)) = parse_decimal_dims(dt) {
                            max_int_digits = max_int_digits.max(p as i64 - s);
                            max_scale = max_scale.max(s);
                        } else {
                            max_int_digits = max_int_digits.max(18);
                        }
                    }
                    "HUGEINT" | "INT128" | "UBIGINT" | "UINT64" | "UHUGEINT" => {
                        best_rank = best_rank.max(4);
                        max_int_digits = max_int_digits.max(38);
                    }
                    "FLOAT" | "FLOAT4" | "REAL" => {
                        if best_rank < 5 {
                            best_rank = 5;
                            best_type = Some(DataType::Float4);
                        }
                    }
                    "DOUBLE" | "FLOAT8" | "DOUBLE PRECISION" => {
                        if best_rank < 6 {
                            best_rank = 6;
                            best_type = Some(DataType::Float8);
                        }
                    }
                    _ => {}
                }
            }
            if best_rank == 4 {
                collect_branch_decimal_dims(branches, col_idx, &mut max_int_digits, &mut max_scale);
                let scale = max_scale.clamp(0, 38);
                let prec = (max_int_digits + scale).clamp(scale.max(1), 38) as u64;
                let final_scale = scale.min(prec as i64);
                return Some(DataType::Numeric(ExactNumberInfo::PrecisionAndScale(
                    prec,
                    final_scale,
                )));
            }
            best_type
        }
        PgScalarCategory::Timestamp => {
            let mut rank = 0u8;
            for dt in concrete_types {
                match normalize_duckdb_base_type(dt).as_str() {
                    "DATE" => rank = rank.max(1),
                    "TIMESTAMP"
                    | "TIMESTAMP WITHOUT TIME ZONE"
                    | "TIMESTAMP_S"
                    | "TIMESTAMP_MS"
                    | "TIMESTAMP_NS" => rank = rank.max(2),
                    "TIMESTAMPTZ" | "TIMESTAMP WITH TIME ZONE" => rank = rank.max(3),
                    _ => {}
                }
            }
            match rank {
                1 => Some(DataType::Date),
                2 => Some(DataType::Timestamp(None, TimezoneInfo::None)),
                3 => Some(DataType::Timestamp(None, TimezoneInfo::WithTimeZone)),
                _ => None,
            }
        }
        PgScalarCategory::Time => {
            for dt in concrete_types {
                let base = normalize_duckdb_base_type(dt);
                if base == "TIMETZ" || base == "TIME WITH TIME ZONE" {
                    return Some(DataType::Time(None, TimezoneInfo::WithTimeZone));
                }
            }
            Some(DataType::Time(None, TimezoneInfo::None))
        }
        PgScalarCategory::Boolean => Some(DataType::Boolean),
        PgScalarCategory::Interval => Some(DataType::Interval {
            fields: None,
            precision: None,
        }),
        PgScalarCategory::Uuid => Some(DataType::Uuid),
        PgScalarCategory::Json => Some(DataType::JSON),
        PgScalarCategory::Binary => Some(DataType::Bytea),
        PgScalarCategory::String => None,
    }
}

fn format_duckdb_type_as_pg(duck_type: &str) -> String {
    match normalize_duckdb_base_type(duck_type).as_str() {
        "VARCHAR" | "TEXT" | "STRING" | "CHAR" | "BPCHAR" | "NVARCHAR" | "CHARACTER VARYING" => {
            "character varying".into()
        }
        "INTEGER" | "INT4" | "INT" => "integer".into(),
        "BIGINT" | "INT8" => "bigint".into(),
        "SMALLINT" | "INT2" => "smallint".into(),
        "FLOAT" | "FLOAT4" | "REAL" => "real".into(),
        "DOUBLE" | "FLOAT8" | "DOUBLE PRECISION" => "double precision".into(),
        "DECIMAL" | "NUMERIC" => "numeric".into(),
        "BOOLEAN" | "BOOL" => "boolean".into(),
        "DATE" => "date".into(),
        "TIME" | "TIME WITHOUT TIME ZONE" => "time without time zone".into(),
        "TIMETZ" | "TIME WITH TIME ZONE" => "time with time zone".into(),
        "TIMESTAMP"
        | "TIMESTAMP WITHOUT TIME ZONE"
        | "TIMESTAMP_S"
        | "TIMESTAMP_MS"
        | "TIMESTAMP_NS" => "timestamp without time zone".into(),
        "TIMESTAMPTZ" | "TIMESTAMP WITH TIME ZONE" => "timestamp with time zone".into(),
        "INTERVAL" => "interval".into(),
        "BLOB" | "BYTEA" | "VARBINARY" | "BINARY" => "bytea".into(),
        "UUID" => "uuid".into(),
        _ => duck_type.trim().to_ascii_lowercase(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bare_numeric_precision_and_setop_checks_behave_like_postgres() {
        let conn = Connection::open_in_memory().unwrap();

        let widen = prepare_query_sql(
            &conn,
            "SELECT CAST(9223372036854775807 AS DECIMAL(18,3))",
            true,
        )
        .unwrap();
        assert_eq!(widen, "SELECT CAST(9223372036854775807 AS DECIMAL(18,3))");

        let bare_i64 = prepare_query_sql(
            &conn,
            "SELECT CAST(9223372036854775807::BIGINT AS DECIMAL)",
            true,
        )
        .unwrap();
        assert!(
            bare_i64.contains("(19,0)"),
            "expected precision (19,0), got {bare_i64}"
        );

        let mismatched =
            prepare_query_sql(&conn, "SELECT 1 UNION SELECT 'abc'::text", false).unwrap_err();
        assert_eq!(mismatched.sqlstate, "42804");

        let literal_aligned = prepare_query_sql(&conn, "SELECT 1 UNION SELECT '2'", false).unwrap();
        assert!(
            literal_aligned
                .to_ascii_uppercase()
                .contains("CAST('2' AS INT"),
            "expected untyped literal cast in {literal_aligned}"
        );

        let arr_mismatch = prepare_query_sql(
            &conn,
            "SELECT ARRAY[1] UNION SELECT ARRAY['a'::text]",
            false,
        )
        .unwrap_err();
        assert_eq!(arr_mismatch.sqlstate, "42804");

        let param_union =
            prepare_query_sql(&conn, "SELECT $1::int UNION SELECT '2'", false).unwrap();
        assert!(param_union.to_ascii_uppercase().contains("CAST('2' AS INT"));

        let widened_decimal = prepare_query_sql(
            &conn,
            "SELECT 1.25::NUMERIC(5,2) UNION SELECT '123456.789'",
            false,
        )
        .unwrap();
        assert!(
            widened_decimal.contains("(9,3)") || widened_decimal.contains("(9, 3)"),
            "expected widened decimal(9,3) cast in {widened_decimal}"
        );

        let group_bare = prepare_query_sql(
            &conn,
            "WITH v(x) AS (VALUES (1::bigint), (2::bigint)) SELECT count(x)::numeric AS c FROM v GROUP BY 1",
            false,
        )
        .unwrap();
        assert!(
            group_bare.contains("(19,0)")
                || group_bare.contains("(20,0)")
                || group_bare.contains("(38,0)"),
            "expected resolved bare numeric in {group_bare}"
        );

        let non_int_bare =
            prepare_query_sql(&conn, "SELECT CAST('12.34' AS NUMERIC)", false).unwrap_err();
        assert_eq!(non_int_bare.sqlstate, "0A000");
        let float_bare =
            prepare_query_sql(&conn, "SELECT CAST(1.25::DOUBLE AS DECIMAL)", false).unwrap_err();
        assert_eq!(float_bare.sqlstate, "0A000");
    }
}
