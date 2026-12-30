//! Execution-side PG arithmetic and read compatibility rewrites.
//! Applied only after user SQL has passed policy/binding.
use modorch_fedengine_core::{EngineError, Result};
use sqlparser::{ast::*, dialect::DuckDbDialect, parser::Parser};
use std::ops::ControlFlow;

/// Connection settings are not inherited by DuckDB clones. Keep all admitted sessions in UTC
/// with PostgreSQL NULLS LAST / NULLS FIRST default ordering.
/// The private macro uses bound operand types: integer // truncates, floating // divides.
/// DuckDB decimal division loses precision, so reject it when pg_adapter is unavailable.
pub const EXECUTION_SETTINGS: &str = "SET default_null_order='NULLS_LAST_ON_ASC_FIRST_ON_DESC';
SET TimeZone='UTC';
CREATE OR REPLACE TEMP MACRO __fed_pg_divide(a,b) AS
CASE WHEN b=0 AND a IS NOT NULL THEN error('__fed_pg_division_by_zero')
WHEN (typeof(a) LIKE 'DECIMAL%' OR typeof(b) LIKE 'DECIMAL%'
OR typeof(a) IN ('HUGEINT','UHUGEINT','UBIGINT') OR typeof(b) IN ('HUGEINT','UHUGEINT','UBIGINT'))
AND typeof(a) NOT IN ('FLOAT','DOUBLE') AND typeof(b) NOT IN ('FLOAT','DOUBLE')
THEN error('__fed_pg_numeric_division') ELSE a // b END";

fn parse_single_expr(sql: &str) -> Result<Expr> {
    let mut parsed = Parser::parse_sql(&DuckDbDialect {}, &format!("SELECT {sql}"))
        .map_err(|_| EngineError::new("XX000", "generated execution expression is invalid"))?;
    let Statement::Query(q) = parsed.remove(0) else {
        unreachable!()
    };
    let SetExpr::Select(mut s) = *q.body else {
        unreachable!()
    };
    let SelectItem::UnnamedExpr(e) = s.projection.remove(0) else {
        unreachable!()
    };
    Ok(e)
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

fn positional_args_mut(f: &mut Function) -> Option<&mut Vec<FunctionArg>> {
    match &mut f.args {
        FunctionArguments::List(l) => Some(&mut l.args),
        _ => None,
    }
}

fn positional_args_len(f: &Function) -> Option<usize> {
    let FunctionArguments::List(l) = &f.args else {
        return None;
    };
    if l.args
        .iter()
        .all(|a| matches!(a, FunctionArg::Unnamed(FunctionArgExpr::Expr(_))))
    {
        Some(l.args.len())
    } else {
        None
    }
}

fn single_expr_arg(f: &Function) -> Option<&Expr> {
    let FunctionArguments::List(l) = &f.args else {
        return None;
    };
    if l.args.len() != 1 {
        return None;
    }
    match &l.args[0] {
        FunctionArg::Unnamed(FunctionArgExpr::Expr(e)) => Some(e),
        _ => None,
    }
}

fn has_aggregate_clauses(f: &Function) -> bool {
    let clauses = match &f.args {
        FunctionArguments::List(l) => !l.clauses.is_empty(),
        _ => false,
    };
    f.over.is_some()
        || f.filter.is_some()
        || !f.within_group.is_empty()
        || clauses
        || f.null_treatment.is_some()
}

fn is_known_aggregate_name(name: &str) -> bool {
    matches!(
        name,
        "array_agg"
            | "string_agg"
            | "bool_and"
            | "bool_or"
            | "count"
            | "sum"
            | "avg"
            | "min"
            | "max"
            | "json_agg"
            | "jsonb_agg"
            | "stddev"
            | "stddev_samp"
            | "stddev_pop"
            | "variance"
            | "var_samp"
            | "var_pop"
            | "pg_sum"
            | "pg_avg"
            | "pg_stddev_samp"
            | "pg_stddev_pop"
            | "pg_var_samp"
            | "pg_var_pop"
    )
}

fn string_literal(e: &Expr) -> Option<&str> {
    match e {
        Expr::Value(v) => match &v.value {
            Value::SingleQuotedString(s) => Some(s.as_str()),
            _ => None,
        },
        _ => None,
    }
}

fn is_null_literal_expr(e: &Expr) -> bool {
    match e {
        Expr::Nested(inner) | Expr::Cast { expr: inner, .. } => is_null_literal_expr(inner),
        Expr::Value(v) => matches!(v.value, Value::Null),
        _ => false,
    }
}

fn int_literal(e: &Expr) -> Option<i64> {
    match e {
        Expr::Value(v) => match &v.value {
            Value::Number(s, _) => s.parse::<i64>().ok(),
            _ => None,
        },
        Expr::UnaryOp {
            op: UnaryOperator::Minus,
            expr,
        } => int_literal(expr).and_then(|v| v.checked_neg()),
        Expr::UnaryOp {
            op: UnaryOperator::Plus,
            expr,
        } => int_literal(expr),
        Expr::Nested(inner) => int_literal(inner),
        _ => None,
    }
}

fn is_string_typed_expr(e: &Expr) -> bool {
    if string_literal(e).is_some() {
        return true;
    }
    if let Expr::Cast { data_type, .. } = e {
        let lower = data_type.to_string().to_ascii_lowercase();
        let base = lower.split('(').next().unwrap_or(&lower).trim();
        let base = base.strip_prefix("pg_catalog.").unwrap_or(base);
        return matches!(
            base,
            "varchar" | "text" | "bpchar" | "char" | "character" | "character varying"
        );
    }
    false
}

fn translate_pg_datetime_format_to_strftime(pg_fmt: &str) -> Option<String> {
    if pg_fmt.is_empty() {
        return None;
    }
    const RULES: &[(&str, bool, &str)] = &[
        ("YYYY", false, "%Y"),
        ("HH24", false, "%H"),
        ("HH12", false, "%I"),
        ("Mon", true, "%b"),
        ("Dy", true, "%a"),
        ("DDD", false, "%j"),
        ("YY", false, "%y"),
        ("MM", false, "%m"),
        ("DD", false, "%d"),
        ("HH", false, "%I"),
        ("MI", false, "%M"),
        ("SS", false, "%S"),
        ("MS", false, "%g"),
        ("US", false, "%f"),
        ("AM", true, "%p"),
        ("PM", true, "%p"),
        ("ID", false, "%u"),
        ("IW", false, "%V"),
    ];
    let bytes = pg_fmt.as_bytes();
    let mut out = String::new();
    let mut matched_token = false;
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'"' {
            i += 1;
            let mut closed = false;
            while i < bytes.len() {
                if bytes[i] == b'\\' && i + 1 < bytes.len() {
                    let ch = pg_fmt[i + 1..].chars().next()?;
                    if ch == '%' {
                        out.push_str("%%");
                    } else {
                        out.push(ch);
                    }
                    i += 1 + ch.len_utf8();
                    continue;
                }
                if bytes[i] == b'"' {
                    if i + 1 < bytes.len() && bytes[i + 1] == b'"' {
                        out.push('"');
                        i += 2;
                        continue;
                    }
                    i += 1;
                    closed = true;
                    break;
                }
                if bytes[i] == b'%' {
                    out.push_str("%%");
                    i += 1;
                } else {
                    let ch = pg_fmt[i..].chars().next()?;
                    out.push(ch);
                    i += ch.len_utf8();
                }
            }
            if !closed {
                return None;
            }
            continue;
        }
        if bytes[i] == b'T'
            && (i + 1 >= bytes.len()
                || pg_fmt[i + 1..].to_ascii_uppercase().starts_with("HH")
                || !bytes[i + 1].is_ascii_alphabetic())
        {
            out.push('T');
            i += 1;
            continue;
        }
        let upper_rest = pg_fmt[i..].to_ascii_uppercase();
        for prefix in ["FM", "FX", "TM", "TH", "TZ", "OF", "RN", "PR"] {
            if upper_rest.starts_with(prefix) {
                return None;
            }
        }
        let mut matched = false;
        for (pg_tok, exact, duck_tok) in RULES {
            if i + pg_tok.len() <= pg_fmt.len() {
                let sub = &pg_fmt[i..i + pg_tok.len()];
                let eq = if *exact {
                    sub == *pg_tok
                } else {
                    sub.eq_ignore_ascii_case(pg_tok)
                };
                if eq {
                    out.push_str(duck_tok);
                    i += pg_tok.len();
                    matched_token = true;
                    matched = true;
                    break;
                }
            }
        }
        if matched {
            continue;
        }
        let ch = pg_fmt[i..].chars().next()?;
        if ch.is_ascii_alphanumeric() || ch == '$' {
            return None;
        }
        if ch == '%' {
            out.push_str("%%");
        } else {
            out.push(ch);
        }
        i += ch.len_utf8();
    }
    matched_token.then_some(out)
}

fn is_demonstrably_numeric_expr(e: &Expr) -> bool {
    match e {
        Expr::Nested(inner) => is_demonstrably_numeric_expr(inner),
        Expr::Value(v) => matches!(v.value, Value::Number(_, _)),
        Expr::UnaryOp {
            op: UnaryOperator::Plus | UnaryOperator::Minus,
            expr,
        } => is_demonstrably_numeric_expr(expr),
        Expr::Cast { data_type, .. } => {
            let lower = data_type.to_string().to_ascii_lowercase();
            let base = lower.split('(').next().unwrap_or(&lower).trim();
            let base = base.strip_prefix("pg_catalog.").unwrap_or(base);
            matches!(
                base,
                "tinyint"
                    | "int1"
                    | "utinyint"
                    | "smallint"
                    | "int2"
                    | "usmallint"
                    | "integer"
                    | "int"
                    | "int4"
                    | "uinteger"
                    | "bigint"
                    | "int8"
                    | "ubigint"
                    | "hugeint"
                    | "numeric"
                    | "decimal"
                    | "dec"
            )
        }
        Expr::BinaryOp {
            left,
            op:
                BinaryOperator::Plus
                | BinaryOperator::Minus
                | BinaryOperator::Multiply
                | BinaryOperator::Divide
                | BinaryOperator::Modulo,
            right,
        } => is_demonstrably_numeric_expr(left) && is_demonstrably_numeric_expr(right),
        Expr::Function(f) => matches!(
            unqualified_lower(&f.name).as_deref(),
            Some(
                "length"
                    | "char_length"
                    | "character_length"
                    | "octet_length"
                    | "bit_length"
                    | "strpos"
                    | "abs"
                    | "ceil"
                    | "ceiling"
                    | "floor"
            )
        ),
        _ => false,
    }
}

fn pg_substring_clamp_args(
    fn_name: &str,
    start: &mut Expr,
    len_opt: Option<&mut Expr>,
) -> Result<Option<String>> {
    if fn_name == "substring" {
        if is_string_typed_expr(start) || len_opt.as_ref().is_some_and(|l| is_string_typed_expr(l))
        {
            return Ok(None);
        }
        if len_opt.is_none() && !is_demonstrably_numeric_expr(start) {
            return Ok(None);
        }
    }
    let start_const = int_literal(start);
    match len_opt {
        None => {
            if let Some(sv) = start_const {
                if sv >= 1 {
                    return Ok(None);
                }
                *start = parse_single_expr("1")?;
                return Ok(None);
            }
            let s_sql = start.to_string();
            *start = parse_single_expr(&format!(
                "CASE WHEN CAST(({s_sql}) AS BIGINT) < 1 THEN 1::BIGINT ELSE CAST(({s_sql}) AS BIGINT) END"
            ))?;
            Ok(None)
        }
        Some(len_expr) => {
            let len_const = int_literal(len_expr);
            let neg_guard = if fn_name == "substring" {
                match len_const {
                    Some(lv) if lv < 0 => {
                        return Err(EngineError::new(
                            "22011",
                            "negative substring length not allowed",
                        ));
                    }
                    Some(_) => None,
                    None => Some(len_expr.to_string()),
                }
            } else {
                None
            };
            if let Some(sv) = start_const
                && sv >= 1
            {
                return Ok(neg_guard);
            }
            if let (Some(sv), Some(lv)) = (start_const, len_const)
                && lv >= 0
            {
                let adj = if lv > 0 && sv <= 0 {
                    lv.saturating_add(sv).saturating_sub(1).max(0)
                } else {
                    lv
                };
                *start = parse_single_expr("1")?;
                *len_expr = parse_single_expr(&adj.to_string())?;
                return Ok(None);
            }
            let s_sql = start.to_string();
            let l_sql = len_expr.to_string();
            let new_start = if start_const.is_some() {
                parse_single_expr("1")?
            } else {
                parse_single_expr(&format!(
                    "CASE WHEN CAST(({s_sql}) AS BIGINT) < 1 THEN 1::BIGINT ELSE CAST(({s_sql}) AS BIGINT) END"
                ))?
            };
            let new_len = if start_const.is_some() {
                parse_single_expr(&format!(
                    "CASE WHEN CAST(({s_sql}) AS BIGINT) + CAST(({l_sql}) AS BIGINT) - 1 < 0 THEN 0::BIGINT ELSE CAST(({s_sql}) AS BIGINT) + CAST(({l_sql}) AS BIGINT) - 1 END"
                ))?
            } else {
                parse_single_expr(&format!(
                    "CASE WHEN CAST(({s_sql}) AS BIGINT) < 1 THEN CASE WHEN CAST(({s_sql}) AS BIGINT) + CAST(({l_sql}) AS BIGINT) - 1 < 0 THEN 0::BIGINT ELSE CAST(({s_sql}) AS BIGINT) + CAST(({l_sql}) AS BIGINT) - 1 END ELSE CAST(({l_sql}) AS BIGINT) END"
                ))?
            };
            *start = new_start;
            *len_expr = new_len;
            Ok(neg_guard)
        }
    }
}

fn wrap_negative_substring_guard(expr: &mut Expr, raw_len_sql: &str) -> Result<()> {
    let inner_sql = expr.to_string();
    *expr = parse_single_expr(&format!(
        "CASE WHEN CAST(({raw_len_sql}) AS BIGINT) < 0 THEN error('__fed_neg_substr_len__') ELSE ({inner_sql}) END"
    ))?;
    Ok(())
}

fn rewrite_target_list_srf(expr: &mut Expr) -> bool {
    let mut changed = false;
    match expr {
        Expr::Function(f) => {
            if let Some(name) = unqualified_lower(&f.name) {
                if name == "generate_series" && !has_aggregate_clauses(f) {
                    f.name = ObjectName(vec![ObjectNamePart::Identifier(Ident::new(
                        "generate_series",
                    ))]);
                    if let Ok(wrapped) =
                        parse_single_expr(&format!("unnest({})", Expr::Function(f.clone())))
                    {
                        *expr = wrapped;
                        return true;
                    }
                    return false;
                }
                if name == "unnest" || has_aggregate_clauses(f) || is_known_aggregate_name(&name) {
                    return false;
                }
            }
            if let FunctionArguments::List(l) = &mut f.args {
                for arg in &mut l.args {
                    if let FunctionArg::Unnamed(FunctionArgExpr::Expr(e))
                    | FunctionArg::Named {
                        arg: FunctionArgExpr::Expr(e),
                        ..
                    } = arg
                    {
                        changed |= rewrite_target_list_srf(e);
                    }
                }
            }
        }
        Expr::BinaryOp { left, right, .. } => {
            changed |= rewrite_target_list_srf(left);
            changed |= rewrite_target_list_srf(right);
        }
        Expr::UnaryOp { expr: inner, .. }
        | Expr::Nested(inner)
        | Expr::Cast { expr: inner, .. } => {
            changed |= rewrite_target_list_srf(inner);
        }
        Expr::Case {
            operand,
            conditions,
            else_result,
            ..
        } => {
            if let Some(op) = operand {
                changed |= rewrite_target_list_srf(op);
            }
            for w in conditions {
                changed |= rewrite_target_list_srf(&mut w.condition);
                changed |= rewrite_target_list_srf(&mut w.result);
            }
            if let Some(el) = else_result {
                changed |= rewrite_target_list_srf(el);
            }
        }
        _ => {}
    }
    changed
}

/// Per-function capability flags probed from the loaded `pg_adapter` DuckDB extension.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PgAdapterFunctions {
    pub core: bool,
    pub pg_mul: bool,
    pub pg_to_date: bool,
    pub pg_to_timestamp: bool,
}

impl PgAdapterFunctions {
    pub fn from_loaded(loaded: bool) -> Self {
        if loaded {
            Self {
                core: true,
                pg_mul: false,
                pg_to_date: true,
                pg_to_timestamp: true,
            }
        } else {
            Self::default()
        }
    }
}

/// Rewrite division nodes and PG compatibility expressions without touching literals or comments.
/// The private functions are injected after authorization; clients cannot invoke them directly.
pub fn execution_sql(sql: &str) -> Result<String> {
    execution_sql_with_pg_adapter(sql, false)
}

/// Execution-side PG arithmetic and read compatibility rewrites, aware of whether `pg_adapter` is loaded.
pub fn execution_sql_with_pg_adapter(sql: &str, pg_adapter_loaded: bool) -> Result<String> {
    execution_sql_with_pg_adapter_caps(sql, PgAdapterFunctions::from_loaded(pg_adapter_loaded))
}

/// Execution-side PG arithmetic and read compatibility rewrites driven by probed `pg_adapter` exports.
pub fn execution_sql_with_pg_adapter_caps(sql: &str, caps: PgAdapterFunctions) -> Result<String> {
    let mut statements = Parser::parse_sql(&DuckDbDialect {}, sql)
        .map_err(|_| EngineError::new("42601", "execution SQL syntax is unsupported"))?;
    if statements.len() != 1 {
        return Err(EngineError::unsupported(
            "one execution statement is required",
        ));
    }
    struct Arithmetic {
        caps: PgAdapterFunctions,
    }
    impl Arithmetic {
        fn has_rewritten_descendant(expr: &Expr, caps: PgAdapterFunctions) -> bool {
            visit_expressions(expr, |e| {
                let matches = match e {
                    Expr::BinaryOp { op, .. } => {
                        matches!(
                            op,
                            BinaryOperator::Divide
                                | BinaryOperator::PGRegexMatch
                                | BinaryOperator::PGRegexIMatch
                                | BinaryOperator::PGRegexNotMatch
                                | BinaryOperator::PGRegexNotIMatch
                        ) || (caps.pg_mul && *op == BinaryOperator::Multiply)
                    }
                    Expr::Substring { .. } => true,
                    Expr::Function(f) => {
                        let lname = unqualified_lower(&f.name);
                        matches!(
                            lname.as_deref(),
                            Some(
                                "decode"
                                    | "json_build_object"
                                    | "btrim"
                                    | "to_char"
                                    | "pg_typeof"
                                    | "substring"
                                    | "substr"
                                    | "unnest"
                            )
                        ) || (caps.pg_to_date && lname.as_deref() == Some("to_date"))
                            || (caps.pg_to_timestamp && lname.as_deref() == Some("to_timestamp"))
                            || (caps.core
                                && matches!(
                                    lname.as_deref(),
                                    Some(
                                        "round"
                                            | "sum"
                                            | "avg"
                                            | "stddev"
                                            | "stddev_samp"
                                            | "stddev_pop"
                                            | "variance"
                                            | "var_samp"
                                            | "var_pop"
                                    )
                                ))
                    }
                    _ => false,
                };
                if matches {
                    ControlFlow::Break(())
                } else {
                    ControlFlow::Continue(())
                }
            })
            .is_break()
        }

        fn projection_alias_for_expr(
            expr: &Expr,
            caps: PgAdapterFunctions,
            srf_changed: bool,
        ) -> Option<String> {
            match expr {
                Expr::Function(f) => {
                    let lname = unqualified_lower(&f.name)?;
                    match lname.as_str() {
                        "decode" => Some("decode".into()),
                        "json_build_object" => Some("json_build_object".into()),
                        "btrim" => Some("btrim".into()),
                        "to_char" => Some("to_char".into()),
                        "to_date"
                            if caps.pg_to_date
                                && !has_aggregate_clauses(f)
                                && positional_args_len(f) == Some(2) =>
                        {
                            Some("to_date".into())
                        }
                        "to_timestamp"
                            if caps.pg_to_timestamp
                                && !has_aggregate_clauses(f)
                                && positional_args_len(f) == Some(2) =>
                        {
                            Some("to_timestamp".into())
                        }
                        "pg_typeof"
                            if single_expr_arg(f).is_some() && !has_aggregate_clauses(f) =>
                        {
                            Some("pg_typeof".into())
                        }
                        "round"
                            if caps.core
                                && single_expr_arg(f).is_some()
                                && !has_aggregate_clauses(f) =>
                        {
                            Some("round".into())
                        }
                        "sum" if caps.core && single_expr_arg(f).is_some() => Some("sum".into()),
                        "avg" if caps.core && single_expr_arg(f).is_some() => Some("avg".into()),
                        "stddev" if caps.core && single_expr_arg(f).is_some() => {
                            Some("stddev".into())
                        }
                        "stddev_samp" if caps.core && single_expr_arg(f).is_some() => {
                            Some("stddev_samp".into())
                        }
                        "stddev_pop" if caps.core && single_expr_arg(f).is_some() => {
                            Some("stddev_pop".into())
                        }
                        "variance" if caps.core && single_expr_arg(f).is_some() => {
                            Some("variance".into())
                        }
                        "var_samp" if caps.core && single_expr_arg(f).is_some() => {
                            Some("var_samp".into())
                        }
                        "var_pop" if caps.core && single_expr_arg(f).is_some() => {
                            Some("var_pop".into())
                        }
                        "substring" => Some("substring".into()),
                        "substr" => Some("substr".into()),
                        "unnest" if srf_changed => Some("generate_series".into()),
                        _ if srf_changed || Self::has_rewritten_descendant(expr, caps) => {
                            Some(lname)
                        }
                        _ => None,
                    }
                }
                Expr::Substring { shorthand, .. } => {
                    Some(if *shorthand { "substr" } else { "substring" }.into())
                }
                Expr::BinaryOp { .. }
                | Expr::UnaryOp { .. }
                | Expr::Case { .. }
                | Expr::Nested(_)
                | Expr::Cast { .. } => (srf_changed || Self::has_rewritten_descendant(expr, caps))
                    .then(|| "?column?".into()),
                _ => None,
            }
        }
    }
    impl VisitorMut for Arithmetic {
        type Break = EngineError;
        fn pre_visit_table_factor(&mut self, tf: &mut TableFactor) -> ControlFlow<Self::Break> {
            if let TableFactor::Table { name, .. } = tf
                && unqualified_lower(name).as_deref() == Some("generate_series")
                && name.0.len() == 2
            {
                name.0 = vec![ObjectNamePart::Identifier(Ident::new("generate_series"))];
            }
            ControlFlow::Continue(())
        }
        fn pre_visit_select(&mut self, select: &mut Select) -> ControlFlow<Self::Break> {
            for item in &mut select.projection {
                match item {
                    SelectItem::UnnamedExpr(expr) => {
                        let srf_changed = rewrite_target_list_srf(expr);
                        let alias_name =
                            Self::projection_alias_for_expr(expr, self.caps, srf_changed);
                        if let Some(name) = alias_name {
                            *item = SelectItem::ExprWithAlias {
                                expr: expr.clone(),
                                alias: Ident::with_quote('"', &name),
                            };
                        }
                    }
                    SelectItem::ExprWithAlias { expr, .. } => {
                        let _ = rewrite_target_list_srf(expr);
                    }
                    _ => {}
                }
            }
            ControlFlow::Continue(())
        }
        fn post_visit_expr(&mut self, expr: &mut Expr) -> ControlFlow<Self::Break> {
            if let Expr::Cast { data_type, .. } = expr
                && let DataType::Custom(name, mods) = data_type
                && mods.is_empty()
                && unqualified_lower(name).as_deref() == Some("interval")
            {
                *data_type = DataType::Interval {
                    fields: None,
                    precision: None,
                };
            }
            if let Expr::Interval(iv) = expr
                && iv.leading_precision.is_none()
                && iv.fractional_seconds_precision.is_none()
                && let Some(field) = &iv.leading_field
                && iv.last_field.is_none()
                && let Expr::Value(v) = iv.value.as_mut()
                && let Value::SingleQuotedString(s) = &mut v.value
                && !s.bytes().any(|b| b.is_ascii_alphabetic())
                && !s.contains(':')
            {
                *s = format!("{} {}", s.trim(), field.to_string().to_ascii_lowercase());
                iv.leading_field = None;
            }
            if let Expr::Substring {
                substring_from: Some(start),
                substring_for,
                shorthand,
                ..
            } = expr
            {
                let fn_name = if *shorthand { "substr" } else { "substring" };
                match pg_substring_clamp_args(fn_name, start.as_mut(), substring_for.as_deref_mut())
                {
                    Ok(Some(raw_len_sql)) => {
                        if let Err(e) = wrap_negative_substring_guard(expr, &raw_len_sql) {
                            return ControlFlow::Break(e);
                        }
                        return ControlFlow::Continue(());
                    }
                    Ok(None) => {}
                    Err(e) => return ControlFlow::Break(e),
                }
            }
            if let Expr::Function(f) = expr
                && let Some(name) = unqualified_lower(&f.name)
            {
                match name.as_str() {
                    "decode" => {
                        f.name = ObjectName(vec![ObjectNamePart::Identifier(Ident::new(
                            "__fed_pg_decode",
                        ))]);
                    }
                    "json_build_object" if !has_aggregate_clauses(f) => {
                        f.name =
                            ObjectName(vec![ObjectNamePart::Identifier(Ident::new("json_object"))]);
                    }
                    "btrim" if !has_aggregate_clauses(f) => {
                        f.name = ObjectName(vec![ObjectNamePart::Identifier(Ident::new("trim"))]);
                    }
                    "to_date" | "to_timestamp"
                        if ((name == "to_date" && self.caps.pg_to_date)
                            || (name == "to_timestamp" && self.caps.pg_to_timestamp))
                            && !has_aggregate_clauses(f)
                            && positional_args_len(f) == Some(2) =>
                    {
                        let target = if name == "to_date" {
                            "pg_to_date"
                        } else {
                            "pg_to_timestamp"
                        };
                        f.name = ObjectName(vec![ObjectNamePart::Identifier(Ident::new(target))]);
                    }
                    "to_char" if !has_aggregate_clauses(f) => {
                        let FunctionArguments::List(l) = &mut f.args else {
                            return ControlFlow::Break(EngineError::unsupported(
                                "PostgreSQL to_char requires two arguments and a constant date/time format",
                            ));
                        };
                        if l.args.len() != 2 {
                            return ControlFlow::Break(EngineError::unsupported(
                                "PostgreSQL to_char requires two arguments and a constant date/time format",
                            ));
                        }
                        let (
                            FunctionArg::Unnamed(FunctionArgExpr::Expr(val_expr)),
                            FunctionArg::Unnamed(FunctionArgExpr::Expr(fmt_expr)),
                        ) = (&l.args[0], &l.args[1])
                        else {
                            return ControlFlow::Break(EngineError::unsupported(
                                "PostgreSQL to_char requires two arguments and a constant date/time format",
                            ));
                        };
                        if is_null_literal_expr(fmt_expr) {
                            match parse_single_expr("NULL::VARCHAR") {
                                Ok(null_expr) => {
                                    *expr = null_expr;
                                    return ControlFlow::Continue(());
                                }
                                Err(e) => return ControlFlow::Break(e),
                            }
                        }
                        let Some(fmt_lit) = string_literal(fmt_expr) else {
                            return ControlFlow::Break(EngineError::unsupported(
                                "PostgreSQL to_char requires a constant date/time format string",
                            ));
                        };
                        let Some(duck_fmt) = translate_pg_datetime_format_to_strftime(fmt_lit)
                        else {
                            return ControlFlow::Break(EngineError::unsupported(format!(
                                "PostgreSQL to_char format {fmt_lit:?} is not supported with compatible semantics"
                            )));
                        };
                        let arg0 = val_expr.clone();
                        f.name =
                            ObjectName(vec![ObjectNamePart::Identifier(Ident::new("strftime"))]);
                        l.args = vec![
                            FunctionArg::Unnamed(FunctionArgExpr::Expr(arg0)),
                            FunctionArg::Unnamed(FunctionArgExpr::Expr(Expr::Value(
                                Value::SingleQuotedString(duck_fmt).into(),
                            ))),
                        ];
                    }
                    "substring" | "substr" if !has_aggregate_clauses(f) => {
                        let mut neg_guard: Option<String> = None;
                        if let Some(args) = positional_args_mut(f)
                            && (args.len() == 2 || args.len() == 3)
                        {
                            let mut ok = true;
                            for a in args.iter() {
                                if !matches!(a, FunctionArg::Unnamed(FunctionArgExpr::Expr(_))) {
                                    ok = false;
                                }
                            }
                            if ok {
                                let (head, rest) = args.split_at_mut(2);
                                let FunctionArg::Unnamed(FunctionArgExpr::Expr(start_expr)) =
                                    &mut head[1]
                                else {
                                    unreachable!()
                                };
                                let len_opt = rest.first_mut().and_then(|a| {
                                    if let FunctionArg::Unnamed(FunctionArgExpr::Expr(e)) = a {
                                        Some(e)
                                    } else {
                                        None
                                    }
                                });
                                match pg_substring_clamp_args(&name, start_expr, len_opt) {
                                    Ok(guard) => neg_guard = guard,
                                    Err(e) => return ControlFlow::Break(e),
                                }
                            }
                        }
                        if let Some(raw_len_sql) = neg_guard {
                            if let Err(e) = wrap_negative_substring_guard(expr, &raw_len_sql) {
                                return ControlFlow::Break(e);
                            }
                            return ControlFlow::Continue(());
                        }
                    }
                    "round"
                        if self.caps.core
                            && single_expr_arg(f).is_some()
                            && !has_aggregate_clauses(f) =>
                    {
                        f.name =
                            ObjectName(vec![ObjectNamePart::Identifier(Ident::new("pg_round"))]);
                    }
                    "pg_typeof" if single_expr_arg(f).is_some() && !has_aggregate_clauses(f) => {
                        if self.caps.core {
                            f.name = ObjectName(vec![ObjectNamePart::Identifier(Ident::new(
                                "pg_compat_typeof",
                            ))]);
                        } else if let Some(arg) = single_expr_arg(f) {
                            let arg_sql = arg.to_string();
                            let fallback = match parse_single_expr(&format!(
                                "CASE WHEN typeof({arg_sql}) LIKE 'DECIMAL%' OR typeof({arg_sql}) IN ('HUGEINT','UHUGEINT','UBIGINT') THEN 'numeric' WHEN typeof({arg_sql}) = 'VARCHAR' THEN 'text' WHEN typeof({arg_sql}) = 'INTEGER' THEN 'integer' WHEN typeof({arg_sql}) = 'BIGINT' THEN 'bigint' WHEN typeof({arg_sql}) IN ('SMALLINT','TINYINT') THEN 'smallint' WHEN typeof({arg_sql}) = 'DOUBLE' THEN 'double precision' WHEN typeof({arg_sql}) = 'FLOAT' THEN 'real' WHEN typeof({arg_sql}) = 'BOOLEAN' THEN 'boolean' WHEN typeof({arg_sql}) = 'BLOB' THEN 'bytea' ELSE lower(typeof({arg_sql})) END"
                            )) {
                                Ok(e) => e,
                                Err(e) => return ControlFlow::Break(e),
                            };
                            *expr = fallback;
                            return ControlFlow::Continue(());
                        }
                    }
                    "sum" | "avg" | "stddev" | "stddev_samp" | "stddev_pop" | "variance"
                    | "var_samp" | "var_pop"
                        if self.caps.core && single_expr_arg(f).is_some() =>
                    {
                        let target = match name.as_str() {
                            "sum" => "pg_sum",
                            "avg" => "pg_avg",
                            "stddev" | "stddev_samp" => "pg_stddev_samp",
                            "stddev_pop" => "pg_stddev_pop",
                            "variance" | "var_samp" => "pg_var_samp",
                            "var_pop" => "pg_var_pop",
                            _ => unreachable!(),
                        };
                        f.name = ObjectName(vec![ObjectNamePart::Identifier(Ident::new(target))]);
                    }
                    _ => {}
                }
            }
            if let Expr::BinaryOp { left, op, right } = expr {
                match op {
                    BinaryOperator::Multiply if self.caps.pg_mul => {
                        let Ok(mut template) = parse_single_expr("pg_mul(0, 0)") else {
                            return ControlFlow::Break(EngineError::new(
                                "XX000",
                                "invalid multiply rewrite template",
                            ));
                        };
                        let Expr::Function(ref mut f) = template else {
                            unreachable!()
                        };
                        let FunctionArguments::List(args) = &mut f.args else {
                            unreachable!()
                        };
                        args.args = vec![
                            FunctionArg::Unnamed(FunctionArgExpr::Expr(*left.clone())),
                            FunctionArg::Unnamed(FunctionArgExpr::Expr(*right.clone())),
                        ];
                        *expr = template;
                    }
                    BinaryOperator::Divide => {
                        // DuckDB's positional macro overload binding rejects explicit casts
                        // after remote catalogs are attached. Keep named args for __fed_pg_divide,
                        // and positional args for C++ pg_div when pg_adapter is loaded.
                        let Ok(mut template) = parse_single_expr(if self.caps.core {
                            "pg_div(0, 0)"
                        } else {
                            "__fed_pg_divide(0, 0)"
                        }) else {
                            return ControlFlow::Break(EngineError::new(
                                "XX000",
                                "invalid divide rewrite template",
                            ));
                        };
                        let Expr::Function(ref mut f) = template else {
                            unreachable!()
                        };
                        let FunctionArguments::List(args) = &mut f.args else {
                            unreachable!()
                        };
                        args.args = if self.caps.core {
                            vec![
                                FunctionArg::Unnamed(FunctionArgExpr::Expr(*left.clone())),
                                FunctionArg::Unnamed(FunctionArgExpr::Expr(*right.clone())),
                            ]
                        } else {
                            [("a", left), ("b", right)]
                                .into_iter()
                                .map(|(name, operand)| FunctionArg::Named {
                                    name: Ident::new(name),
                                    arg: FunctionArgExpr::Expr(*operand.clone()),
                                    operator: FunctionArgOperator::Assignment,
                                })
                                .collect()
                        };
                        *expr = template;
                    }
                    BinaryOperator::PGRegexMatch
                    | BinaryOperator::PGRegexIMatch
                    | BinaryOperator::PGRegexNotMatch
                    | BinaryOperator::PGRegexNotIMatch => {
                        let case_insensitive = matches!(
                            op,
                            BinaryOperator::PGRegexIMatch | BinaryOperator::PGRegexNotIMatch
                        );
                        let negated = matches!(
                            op,
                            BinaryOperator::PGRegexNotMatch | BinaryOperator::PGRegexNotIMatch
                        );
                        let l_sql = left.to_string();
                        let r_sql = right.to_string();
                        let call_sql = if case_insensitive {
                            format!("regexp_matches({l_sql}, {r_sql}, 'i')")
                        } else {
                            format!("regexp_matches({l_sql}, {r_sql})")
                        };
                        let full_sql = if negated {
                            format!("(NOT ({call_sql}))")
                        } else {
                            call_sql
                        };
                        match parse_single_expr(&full_sql) {
                            Ok(rewritten) => *expr = rewritten,
                            Err(e) => return ControlFlow::Break(e),
                        }
                    }
                    _ => {}
                }
            }
            ControlFlow::Continue(())
        }
    }
    let mut visitor = Arithmetic { caps };
    if let ControlFlow::Break(error) = VisitMut::visit(&mut statements[0], &mut visitor) {
        return Err(error);
    }
    Ok(statements.remove(0).to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn substring_does_not_clamp_untyped_column_pattern_or_text_start() {
        let sql =
            execution_sql("SELECT substring(col, pattern_col), substring(col, '^[0-9]+')").unwrap();
        assert!(
            !sql.contains("CASE WHEN") && !sql.contains("BIGINT"),
            "unexpected numeric clamping on pattern substring: {sql}"
        );
        let numeric =
            execution_sql("SELECT substring(col, 0), substring(col, length(col) - 1)").unwrap();
        assert!(
            numeric.to_ascii_lowercase().contains("substring(col, 1)")
                && numeric.contains("CASE WHEN"),
            "{numeric}"
        );
    }

    #[test]
    fn rewrites_two_arg_pg_temporal_functions_preserving_one_arg_epoch() {
        let two_arg = execution_sql_with_pg_adapter(
            "SELECT to_date('2026-01-02', 'YYYY-MM-DD'), to_timestamp('2026-01-02 03:04:05', 'YYYY-MM-DD HH24:MI:SS'), to_timestamp(1700000000)",
            true,
        )
        .unwrap();
        assert!(two_arg.contains("pg_to_date("), "{two_arg}");
        assert!(
            two_arg.contains("pg_to_timestamp('2026-01-02 03:04:05'"),
            "{two_arg}"
        );
        assert!(two_arg.contains("to_timestamp(1700000000)"), "{two_arg}");
    }

    #[test]
    fn rewrites_multiply_only_when_pg_mul_capability_probed() {
        let caps = PgAdapterFunctions {
            core: true,
            pg_mul: true,
            pg_to_date: false,
            pg_to_timestamp: false,
        };
        let rewritten = execution_sql_with_pg_adapter_caps("SELECT a * b", caps).unwrap();
        assert!(rewritten.contains("pg_mul(a, b)"), "{rewritten}");
        assert!(rewritten.contains("AS \"?column?\""), "{rewritten}");

        let without_mul = execution_sql_with_pg_adapter("SELECT a * b", true).unwrap();
        assert!(!without_mul.contains("pg_mul("), "{without_mul}");
    }
}
