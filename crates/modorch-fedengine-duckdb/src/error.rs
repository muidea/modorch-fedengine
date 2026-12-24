use modorch::FrameworkError;
use modorch_fedengine_core::EngineError;
pub(super) fn fw(e: EngineError) -> FrameworkError {
    FrameworkError::InvalidConfig(e.to_string())
}
fn is_duckdb_line_footer(line: &str) -> bool {
    let trimmed = line.trim_start();
    if let Some(rest) = trimmed.strip_prefix("LINE ") {
        let digits = rest.bytes().take_while(|b| b.is_ascii_digit()).count();
        digits > 0 && rest.as_bytes().get(digits) == Some(&b':')
    } else {
        false
    }
}

fn diagnostic_body(msg: &str) -> String {
    let mut parts = Vec::new();
    for line in msg.lines() {
        if is_duckdb_line_footer(line) {
            break;
        }
        let trimmed = line.trim();
        if !trimmed.is_empty() {
            parts.push(trimmed);
        }
    }
    parts.join(" ")
}

fn parse_string_conversion_error(line: &str) -> Option<(&str, &str)> {
    let idx = line.find("could not convert string ")?;
    let rest = &line[idx + "could not convert string ".len()..];
    let quote = rest.chars().next().filter(|c| *c == '\'' || *c == '"')?;
    let inner = &rest[quote.len_utf8()..];
    let sep_token = format!("{quote} to ");
    let sep = inner.rfind(&sep_token)?;
    let raw_val = inner[..sep].trim();
    let dest_type = inner[sep + sep_token.len()..].trim();
    if dest_type.is_empty() {
        return None;
    }
    Some((raw_val, dest_type))
}

fn is_signed_integer_syntax(s: &str) -> bool {
    let s = s.strip_prefix(['+', '-']).unwrap_or(s);
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit())
}

fn is_decimal_number_syntax(s: &str) -> bool {
    let s = s.strip_prefix(['+', '-']).unwrap_or(s);
    if s.is_empty() {
        return false;
    }
    let (mantissa, exp) = match s.find(['e', 'E']) {
        Some(pos) => (&s[..pos], Some(&s[pos + 1..])),
        None => (s, None),
    };
    if let Some(exp) = exp
        && !is_signed_integer_syntax(exp)
    {
        return false;
    }
    let mut parts = mantissa.split('.');
    let int_part = parts.next().unwrap_or("");
    let frac_part = parts.next();
    if parts.next().is_some() {
        return false;
    }
    match frac_part {
        None => !int_part.is_empty() && int_part.bytes().all(|b| b.is_ascii_digit()),
        Some(frac) => {
            (!int_part.is_empty() || !frac.is_empty())
                && int_part.bytes().all(|b| b.is_ascii_digit())
                && frac.bytes().all(|b| b.is_ascii_digit())
        }
    }
}

fn is_string_numeric_overflow(line: &str) -> bool {
    let Some((raw_val, dest_type)) = parse_string_conversion_error(line) else {
        return false;
    };
    let base = dest_type
        .split('(')
        .next()
        .unwrap_or(dest_type)
        .trim()
        .to_ascii_uppercase();
    match base.as_str() {
        "INT8" | "TINYINT" | "INT16" | "SMALLINT" | "INT32" | "INTEGER" | "INT64" | "BIGINT"
        | "INT128" | "HUGEINT" | "UINT8" | "UTINYINT" | "UINT16" | "USMALLINT" | "UINT32"
        | "UINTEGER" | "UINT64" | "UBIGINT" | "UINT128" | "UHUGEINT" => {
            is_signed_integer_syntax(raw_val)
        }
        "FLOAT" | "DOUBLE" | "DECIMAL" | "NUMERIC" => is_decimal_number_syntax(raw_val),
        _ => false,
    }
}

fn is_cast_out_of_range(line: &str) -> bool {
    (line.contains("can't be cast because the value is out of range")
        || (line.starts_with("conversion error: casting value ")
            && line.contains("value is out of range"))
        || (line.starts_with("invalid input error: casting value ")
            && line.contains("value is out of range"))
        || line.starts_with("out of range error:")
        || is_string_numeric_overflow(line))
        && !line.is_empty()
}

pub(super) fn engine_error(e: duckdb::Error) -> EngineError {
    // DuckDB errors can embed SQL, ATTACH credentials or remote diagnostics. Never expose them verbatim.
    match &e {
        duckdb::Error::IntegralValueOutOfRange(_, _)
        | duckdb::Error::UnsignedIntegralValueOutOfRange(_, _) => {
            return EngineError::new("22003", "numeric value out of range");
        }
        duckdb::Error::InvalidParameterCount(_, _) => {
            return EngineError::new("08P01", "Bind parameter count mismatch");
        }
        duckdb::Error::Utf8Error(_) => {
            return EngineError::new("22021", "result text is not valid UTF-8");
        }
        _ => {}
    }
    let raw = e.to_string();
    if let Some(env) = parse_fqe_source_error(&raw) {
        let sqlstate = classify_source_error(
            &env.source_error.product,
            &env.source_error.code,
            &env.source_error.state,
        );
        return EngineError::new(
            sqlstate,
            format!(
                "remote {} source error during {}",
                if env.source_error.product.is_empty() {
                    "database"
                } else {
                    &env.source_error.product
                },
                env.stage
            ),
        );
    }
    let text = diagnostic_body(&raw).to_lowercase();
    let (code, message) = if text.starts_with("out of range error: fqe_pg_temporal_out_of_range:") {
        ("22008", "date/time field value out of range")
    } else if text.starts_with("conversion error: fqe_pg_temporal_invalid_datetime:") {
        ("22007", "invalid input syntax for type timestamp")
    } else if text.starts_with("not implemented error: fqe_pg_temporal_unsupported_format:") {
        ("0A000", "datetime format is not supported")
    } else if text.starts_with("invalid input error: __fed_pg_division_by_zero")
        || text.starts_with("divide by zero error:")
    {
        ("22012", "division by zero")
    } else if text.starts_with("invalid input error: __fed_neg_substr_len__") {
        ("22011", "negative substring length not allowed")
    } else if text.starts_with("invalid input error: __fed_pg_relation_missing") {
        (
            "42P01",
            "referenced relation does not exist in the visible database",
        )
    } else if text.starts_with("invalid input error: __fed_pg_oid_range") {
        ("22003", "value is out of range for type oid")
    } else if text.starts_with("invalid input error: __fed_pg_database_missing") {
        ("3D000", "database does not exist")
    } else if text.starts_with("invalid input error: __fed_pg_schema_missing") {
        ("3F000", "schema does not exist")
    } else if text.starts_with("invalid input error: __fed_pg_invalid_privilege") {
        ("22023", "unrecognized privilege type")
    } else if text.starts_with("invalid input error: __fed_pg_invalid_fork") {
        ("22023", "invalid fork name")
    } else if text.starts_with("invalid input error: __fed_pg_relation_name") {
        ("42602", "invalid relation identifier")
    } else if text.starts_with("invalid input error: __fed_pg_cross_database") {
        ("0A000", "cross-database references are not implemented")
    } else if text.starts_with(
        "binder error: no function matches the given name and argument types '__fed_pg_decode",
    ) {
        (
            "42883",
            "function decode(text, text) does not match the supplied arguments",
        )
    } else if text.starts_with("invalid input error: __fed_pg_decode_escape") {
        ("22P02", "invalid input syntax for type bytea")
    } else if text.starts_with("invalid input error: __fed_pg_decode") {
        ("22023", "invalid data or encoding name for decode")
    } else if text.starts_with("invalid input error: __fed_pg_numeric_division") {
        (
            "0A000",
            "exact PostgreSQL numeric division is not implemented",
        )
    } else if text.starts_with(
        "invalid input error: more than one row returned by a subquery used as an expression",
    ) {
        (
            "21000",
            "more than one row returned by a subquery used as an expression",
        )
    } else if text.starts_with("binder error:") && text.contains("ambiguous reference to column") {
        ("42702", "column reference is ambiguous")
    } else if text.starts_with("binder error:") && text.contains("cannot compare values of type ") {
        ("42883", "operator does not exist for the supplied types")
    } else if text.starts_with("binder error:") && text.contains("cannot combine types of ") {
        ("42804", "types cannot be matched")
    } else if (text.starts_with("conversion error:") || text.starts_with("invalid input error:"))
        && parse_string_conversion_error(&text).is_some()
    {
        if is_string_numeric_overflow(&text) {
            ("22003", "numeric value out of range")
        } else {
            ("22P02", "invalid input syntax for the requested type")
        }
    } else if is_cast_out_of_range(&text) {
        ("22003", "numeric value out of range")
    } else if text.starts_with("conversion error:")
        || (text.starts_with("invalid input error:")
            && (text.contains("could not convert")
                || text.contains("unimplemented type for cast")
                || text.contains("type error:")))
    {
        ("22000", "data conversion failed during execution")
    } else if text.contains("interrupt") {
        ("57014", "query canceled")
    } else if text.contains("password authentication failed")
        || text.contains("authentication failed")
    {
        ("28P01", "source authentication failed")
    } else if text.starts_with("connection error:")
        || text.starts_with("network error:")
        || (text.starts_with("io error:")
            && (text.contains("connect")
                || text.contains("connection")
                || text.contains("network")
                || text.contains("timed out")
                || text.contains("timeout")
                || text.contains("refused")
                || text.contains("reset")
                || text.contains("broken pipe")
                || text.contains("closed")))
    {
        ("08006", "source connection or network communication failed")
    } else if text.contains("permission denied")
        || text.contains("access denied")
        || text.contains("command denied")
    {
        ("42501", "source denied the requested metadata or operation")
    } else if text.contains("parser error") {
        ("42601", "DuckDB rejected SQL syntax")
    } else if text.contains("does not exist") {
        ("42P01", "referenced object does not exist")
    } else if text.contains("constraint error:")
        || text.contains("violates")
        || text.contains("constraint failed")
        || text.contains("duplicate key")
        || text.contains("unique constraint")
        || text.contains("foreign key constraint")
        || text.contains("check constraint")
        || text.contains("not null constraint")
    {
        ("23000", "remote or DuckDB constraint violation")
    } else if text.contains("memory") {
        ("53200", "DuckDB memory limit exceeded")
    } else if text.contains("libodbc.so.2") {
        (
            "0A000",
            "required ODBC runtime library (libodbc.so.2) is unavailable on this host",
        )
    } else if text.contains("not implemented") || text.contains("not supported") {
        (
            "0A000",
            "operation not supported by the locked engine/extension",
        )
    } else {
        (
            "XX000",
            "DuckDB execution failed; inspect the source state before retrying writes",
        )
    };
    EngineError::new(code, message)
}
pub(super) fn framework_error(e: FrameworkError) -> EngineError {
    EngineError::new("53300", format!("execution admission failed: {e}"))
}

pub(super) fn map_sqlstate(code: &str) -> &'static str {
    match code {
        "01000" => "01000",
        "08001" => "08001",
        "08006" => "08006",
        "08P01" => "08P01",
        "0A000" => "0A000",
        "21000" => "21000",
        "22000" => "22000",
        "22001" => "22001",
        "22003" => "22003",
        "22007" => "22007",
        "22008" => "22008",
        "22011" => "22011",
        "22012" => "22012",
        "22021" => "22021",
        "22023" => "22023",
        "22P02" => "22P02",
        "22P03" => "22P03",
        "23000" => "23000",
        "23502" => "23502",
        "23503" => "23503",
        "23505" => "23505",
        "23514" => "23514",
        "25006" => "25006",
        "28000" => "28000",
        "28P01" => "28P01",
        "3D000" => "3D000",
        "3F000" => "3F000",
        "40001" => "40001",
        "42501" => "42501",
        "42601" => "42601",
        "42602" => "42602",
        "42701" => "42701",
        "42702" => "42702",
        "42703" => "42703",
        "42704" => "42704",
        "42804" => "42804",
        "42883" => "42883",
        "42P01" => "42P01",
        "42P07" => "42P07",
        "42P18" => "42P18",
        "42S01" => "42P07",
        "42S02" => "42P01",
        "42S22" => "42703",
        "53200" => "53200",
        "53300" => "53300",
        "54000" => "54000",
        "55000" => "55000",
        "55P03" => "55P03",
        "57014" => "57014",
        "57P01" => "57P01",
        "58000" => "58000",
        "HY008" => "57014",
        _ => "XX000",
    }
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct FqeSourceEnvelope {
    pub(super) source_error: FqeSourceErrorBody,
    pub(super) stage: String,
    #[serde(default)]
    #[allow(dead_code)]
    pub(super) query: String,
    #[serde(default)]
    #[allow(dead_code)]
    pub(super) query_omitted: bool,
}

#[derive(Default, serde::Deserialize)]
#[serde(default)]
pub(super) struct FqeSourceErrorBody {
    #[allow(dead_code)]
    pub(super) version: u32,
    pub(super) product: String,
    pub(super) state: String,
    pub(super) code: String,
    pub(super) message: String,
    #[allow(dead_code)]
    pub(super) constraint: String,
}

pub(super) fn parse_fqe_source_error(raw: &str) -> Option<FqeSourceEnvelope> {
    let mut message = raw.trim();
    for _ in 0..3 {
        let prior = message;
        for prefix in ["IO Error: ", "Binder Error: "] {
            if let Some(rest) = message.strip_prefix(prefix) {
                message = rest;
            }
        }
        if message == prior {
            break;
        }
    }
    let rest = message.strip_prefix("FQE_SOURCE_ERROR ")?;
    let document = rest.split('\n').next().unwrap_or("");
    if document.is_empty() || document.len() > (1 << 20) {
        return None;
    }
    let envelope: FqeSourceEnvelope = serde_json::from_str(document).ok()?;
    if !matches!(
        envelope.stage.as_str(),
        "source_connect"
            | "source_prepare"
            | "source_describe"
            | "source_execute"
            | "source_bind"
            | "source_fetch"
            | "source_result"
    ) {
        return None;
    }
    let s = &envelope.source_error;
    if s.product.is_empty() && s.state.is_empty() && s.code.is_empty() && s.message.is_empty() {
        return None;
    }
    Some(envelope)
}

pub(super) fn classify_source_error(product: &str, code: &str, state: &str) -> &'static str {
    let product = product.to_ascii_lowercase();
    let mapped = match product.as_str() {
        "mysql" | "mariadb" => match code {
            "1242" => Some("21000"),
            "1050" => Some("42P07"),
            "1052" => Some("42702"),
            "1054" => Some("42703"),
            "1146" => Some("42P01"),
            "1142" | "1143" | "1370" => Some("42501"),
            "1045" => Some("28P01"),
            "1064" => Some("42601"),
            "1062" => Some("23505"),
            "1451" | "1452" => Some("23503"),
            "1048" | "1364" => Some("23502"),
            "3819" | "4025" => Some("23514"),
            "1205" | "3572" => Some("55P03"),
            "1317" | "3024" => Some("57014"),
            "2002" | "2003" | "2006" | "2013" | "2055" => Some("08006"),
            "1265" => Some("22P02"),
            "1406" => Some("22001"),
            _ => None,
        },
        "oracle" => match code {
            "1839" | "1841" | "1843" | "1847" | "1848" | "1849" | "1850" | "1851" | "1852"
            | "1865" => Some("22008"),
            "1830" | "1840" | "1858" | "1861" => Some("22007"),
            "942" => Some("42P01"),
            "904" => Some("42703"),
            "918" => Some("42702"),
            "1031" => Some("42501"),
            "1017" => Some("28P01"),
            "1427" => Some("21000"),
            "1476" => Some("22012"),
            "1722" => Some("22P02"),
            "1" => Some("23505"),
            "1400" => Some("23502"),
            "2290" => Some("23514"),
            "2291" | "2292" => Some("23503"),
            "54" => Some("55P03"),
            "1013" => Some("57014"),
            "3113" | "3114" | "3135" | "12541" => Some("08006"),
            _ => None,
        },
        "sqlserver" => match code {
            "242" | "296" => Some("22008"),
            "241" | "295" => Some("22007"),
            "207" => Some("42703"),
            "208" => Some("42P01"),
            "209" => Some("42702"),
            "229" => Some("42501"),
            "512" => Some("21000"),
            "2627" | "2601" => Some("23505"),
            "515" => Some("23502"),
            "1222" => Some("55P03"),
            "18456" => Some("28P01"),
            _ => None,
        },
        "db2" => match code {
            "-181" => Some("22008"),
            "-180" | "-20448" => Some("22007"),
            _ => None,
        },
        "dameng" => match code {
            "-6602" => Some("23505"),
            "-6609" => Some("23502"),
            "-6604" | "-6605" => Some("23514"),
            "-6606" | "-6607" => Some("23503"),
            "-6102" | "-6108" | "-6111" | "-6116" | "-6119" => Some("22003"),
            "-6169" | "-6170" => Some("22001"),
            "-6112" | "-6114" | "-6118" | "-6121" => Some("22007"),
            "-6105" => Some("22P02"),
            _ => None,
        },
        "hana" => match code {
            "301" => Some("23505"),
            "287" => Some("23502"),
            "461" | "462" => Some("23503"),
            "456" | "457" | "677" => Some("23514"),
            "293" | "314" | "339" => Some("22003"),
            "274" => Some("22001"),
            "303" => Some("22007"),
            "131" | "146" => Some("55P03"),
            "258" => Some("42501"),
            "259" => Some("42P01"),
            "260" => Some("42703"),
            "268" => Some("42702"),
            "304" => Some("22012"),
            "305" => Some("21000"),
            "10" => Some("28P01"),
            _ => None,
        },
        _ => None,
    };
    mapped.unwrap_or_else(|| map_sqlstate(state))
}

pub(super) fn duckdb_fatal_header(msg: &str) -> &str {
    let lower = msg.to_ascii_lowercase();
    if let Some(pos) = lower.find("\nchunk:") {
        msg[..pos].trim()
    } else {
        msg.trim()
    }
}

pub(super) fn is_duckdb_instance_fatal(e: &duckdb::Error) -> bool {
    let raw = e.to_string();
    let header = duckdb_fatal_header(&raw).to_ascii_lowercase();
    if header.contains("fqe_source_error") {
        return false;
    }
    header.starts_with("fatal error:") || header.contains("database has been invalidated")
}

pub(super) fn check_not_invalidated(
    flag: &std::sync::atomic::AtomicBool,
) -> modorch_fedengine_core::Result<()> {
    if flag.load(std::sync::atomic::Ordering::SeqCst) {
        return Err(EngineError::new(
            "57P01",
            "DuckDB instance has been fatally invalidated; restart required",
        ));
    }
    Ok(())
}

pub(super) fn observe_duckdb_error(
    e: duckdb::Error,
    flag: &std::sync::atomic::AtomicBool,
    operation: &str,
) -> EngineError {
    if is_duckdb_instance_fatal(&e) && !flag.swap(true, std::sync::atomic::Ordering::SeqCst) {
        tracing::error!(
            operation = operation,
            "DuckDB instance fatally invalidated; manual restart required (local database file preserved)"
        );
    }
    engine_error(e)
}

/// MySQL 8 information_schema strings can arrive with a binary collation.
/// Decode UTF-8 bytes explicitly instead of DuckDB's escaped BLOB-to-VARCHAR cast.
pub(super) fn metadata_text(
    row: &duckdb::Row<'_>,
    index: usize,
) -> modorch_fedengine_core::Result<String> {
    use duckdb::types::ValueRef;
    match row.get_ref(index).map_err(engine_error)? {
        ValueRef::Text(bytes) | ValueRef::Blob(bytes) => String::from_utf8(bytes.to_vec())
            .map_err(|_| EngineError::new("22021", "metadata text is not valid UTF-8")),
        _ => Err(EngineError::new(
            "55000",
            "metadata text has an unexpected source type",
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn duckdb_errors_map_sqlstates_and_redact_credentials() {
        assert_eq!(
            engine_error(duckdb::Error::IntegralValueOutOfRange(0, 999)).sqlstate,
            "22003"
        );
        assert_eq!(
            engine_error(duckdb::Error::InvalidParameterCount(1, 2)).sqlstate,
            "08P01"
        );
        let secret = "postgres://admin:supersecret@db.internal:5432/prod";
        let conn_err = duckdb::Error::DuckDBFailure(
            duckdb::ffi::Error::new(1),
            Some(format!("Connection Error: failed connecting to {secret}")),
        );
        let mapped = engine_error(conn_err);
        assert_eq!(mapped.sqlstate, "08006");
        assert!(!mapped.message.contains("supersecret"));
        assert!(!mapped.message.contains("db.internal"));

        let fqe_syntax = duckdb::Error::DuckDBFailure(
            duckdb::ffi::Error::new(1),
            Some(
                r#"IO Error: FQE_SOURCE_ERROR {"source_error":{"version":1,"product":"mysql","state":"HY000","code":"1064","message":"Getting syntax error","constraint":""},"stage":"source_execute"}"#
                    .into(),
            ),
        );
        assert_eq!(engine_error(fqe_syntax).sqlstate, "42601");

        // Complete vendor SQLSTATE and temporal sentinel checks.
        for (product, code, state, want) in [
            ("mysql", "1451", "23000", "23503"),
            ("mysql", "4025", "HY000", "23514"),
            ("oracle", "1", "23000", "23505"),
            ("oracle", "1843", "HY000", "22008"),
            ("sqlserver", "2627", "23000", "23505"),
            ("db2", "-180", "22007", "22007"),
            ("dameng", "-6602", "HY000", "23505"),
            ("hana", "131", "HY000", "55P03"),
        ] {
            assert_eq!(
                classify_source_error(product, code, state),
                want,
                "{product}/{code}"
            );
        }
        assert_eq!(map_sqlstate("25006"), "25006");
        for (msg, want) in [
            (
                "Out of Range Error: FQE_PG_TEMPORAL_OUT_OF_RANGE: year overflow",
                "22008",
            ),
            (
                "Conversion Error: FQE_PG_TEMPORAL_INVALID_DATETIME: bad date",
                "22007",
            ),
            (
                "Not implemented Error: FQE_PG_TEMPORAL_UNSUPPORTED_FORMAT: J",
                "0A000",
            ),
        ] {
            let err = duckdb::Error::DuckDBFailure(duckdb::ffi::Error::new(1), Some(msg.into()));
            assert_eq!(engine_error(err).sqlstate, want, "{msg}");
        }
        assert!(is_duckdb_instance_fatal(&duckdb::Error::DuckDBFailure(
            duckdb::ffi::Error::new(1),
            Some(
                "FATAL Error: database has been invalidated because of a previous fatal error"
                    .into()
            )
        )));
        assert!(!is_duckdb_instance_fatal(&duckdb::Error::DuckDBFailure(
            duckdb::ffi::Error::new(1),
            Some(
                "FATAL Error: FQE_SOURCE_ERROR {\"source_error\":{\"message\":\"remote\"}}".into()
            )
        )));
        assert!(is_duckdb_instance_fatal(&duckdb::Error::DuckDBFailure(
            duckdb::ffi::Error::new(1),
            Some(
                "Invalid Input Error: database has been invalidated\nChunk: FQE_SOURCE_ERROR"
                    .into()
            )
        )));

        for (msg, expected_state) in [
            (
                "Invalid Input Error: More than one row returned by a subquery used as an expression - scalar subqueries can only return a single row",
                "21000",
            ),
            (
                "Binder Error: Ambiguous reference to column name \"id\" (use: \"t1.id\" or \"t2.id\")",
                "42702",
            ),
            (
                "Binder Error: Cannot compare values of type INTEGER and VARCHAR",
                "42883",
            ),
            (
                "Binder Error: Cannot combine types of BIGINT and BOOLEAN",
                "42804",
            ),
            (
                "Conversion Error: Could not convert string '99999999999999999999' to INT32",
                "22003",
            ),
            (
                "Conversion Error: Could not convert string 'abc' to INT32",
                "22P02",
            ),
            (
                "Invalid Input Error: Could not convert string '99999999999999999999' to DECIMAL(10,2)",
                "22003",
            ),
            ("Out of Range Error: numeric field overflow", "22003"),
            (
                "Conversion Error: Could not convert string 'out of range error' to INT32",
                "22P02",
            ),
            ("Invalid Input Error: __fed_neg_substr_len__", "22011"),
            (
                "Conversion Error: Could not convert string '__fed_neg_substr_len__' to INTEGER",
                "22P02",
            ),
            (
                "IO Error: remote error\nDETAIL: permission denied for relation secret\nLINE 1: SELECT 1",
                "42501",
            ),
            (
                "Binder Error: Some unrelated binder failure\nLINE 1: SELECT 'permission denied'",
                "XX000",
            ),
        ] {
            let err = duckdb::Error::DuckDBFailure(duckdb::ffi::Error::new(1), Some(msg.into()));
            assert_eq!(engine_error(err).sqlstate, expected_state, "{msg}");
        }
        assert_eq!(map_sqlstate("22011"), "22011");
        assert_eq!(map_sqlstate("53200"), "53200");
        assert_eq!(map_sqlstate("08001"), "08001");
        assert_eq!(map_sqlstate("28P01"), "28P01");
        assert_eq!(map_sqlstate("42S01"), "42P07");
        assert_eq!(map_sqlstate("42S02"), "42P01");
        assert_eq!(map_sqlstate("42S22"), "42703");
        assert_eq!(map_sqlstate("HY008"), "57014");
        assert_eq!(classify_source_error("mysql", "1050", "42S01"), "42P07");
        assert_eq!(classify_source_error("odbc", "", "42S01"), "42P07");
    }
}
