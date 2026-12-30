use duckdb::{
    arrow::{
        array::*,
        datatypes::{DataType, IntervalUnit, TimeUnit},
    },
    types::{OrderedMap, Value},
};
use modorch_fedengine_contract::{Cell, PgType};
use modorch_fedengine_core::*;
pub(super) fn type_modifier(t: &str) -> i32 {
    let args = t
        .strip_prefix("DECIMAL(")
        .or_else(|| t.strip_prefix("MYSQL_DECIMAL("))
        .and_then(|s| s.strip_suffix(')'));
    if let Some(args) = args
        && let Some((p, s)) = args.split_once(',')
        && let (Ok(p), Ok(s)) = (p.trim().parse::<i32>(), s.trim().parse::<i32>())
        && (1..=1000).contains(&p)
        && (0..=p).contains(&s)
    {
        return ((p << 16) | s) + 4;
    }
    -1
}
fn is_point_struct_type(t: &str) -> bool {
    let trimmed = t.trim();
    if trimmed.eq_ignore_ascii_case("POINT") {
        return true;
    }
    let Some(inner) = trimmed
        .strip_prefix("STRUCT(")
        .or_else(|| trimmed.strip_prefix("struct("))
        .and_then(|s| s.strip_suffix(')'))
    else {
        return false;
    };
    let mut parts = inner.split(',');
    let (Some(first), Some(second), None) = (parts.next(), parts.next(), parts.next()) else {
        return false;
    };
    let parse_field = |part: &str| -> Option<(String, String)> {
        let mut tokens = part.split_whitespace();
        let name = tokens.next()?.trim_matches('"').to_string();
        let ty = tokens.next()?.to_ascii_uppercase();
        if tokens.next().is_some() {
            return None;
        }
        Some((name, ty))
    };
    matches!(
        (parse_field(first), parse_field(second)),
        (Some((n1, t1)), Some((n2, t2))) if n1 == "x" && t1 == "DOUBLE" && n2 == "y" && t2 == "DOUBLE"
    )
}
fn normalize_scalar_duckdb_type(t: &str) -> String {
    if t.starts_with("STRUCT(") || t.starts_with("DECIMAL") || t.starts_with("MYSQL_DECIMAL(") {
        return t.to_string();
    }
    if let (Some(open), Some(close)) = (t.find('('), t.find(')'))
        && open < close
    {
        let left = t[..open].trim();
        let right = t[close + 1..].trim();
        if right.is_empty() {
            left.to_string()
        } else {
            format!("{left} {right}")
        }
    } else {
        t.to_string()
    }
}
pub(super) fn type_name(t: &str) -> Result<PgType> {
    if let Some(elem) = t.strip_suffix("[]") {
        if elem.contains("[]") {
            return Err(EngineError::unsupported(
                "multi-dimensional arrays are not implemented",
            ));
        }
        let elem_norm = normalize_scalar_duckdb_type(elem);
        let oid = match elem_norm.as_str() {
            "BOOLEAN" => 1000,
            "BLOB" => 1001,
            "TINYINT" | "SMALLINT" => 1005,
            "INTEGER" | "UTINYINT" | "USMALLINT" => 1007,
            "BIGINT" | "UINTEGER" => 1016,
            "FLOAT" => 1021,
            "DOUBLE" => 1022,
            "VARCHAR" | "STRING" => 1009,
            "DATE" => 1182,
            "TIME" | "TIME WITHOUT TIME ZONE" => 1183,
            "TIMETZ" | "TIME WITH TIME ZONE" => 1270,
            "TIMESTAMP"
            | "TIMESTAMP WITHOUT TIME ZONE"
            | "TIMESTAMP_NS"
            | "TIMESTAMP_MS"
            | "TIMESTAMP_S" => 1115,
            "TIMESTAMPTZ" | "TIMESTAMP WITH TIME ZONE" => 1185,
            "INTERVAL" => 1187,
            "UUID" => 2951,
            "JSON" => 199,
            "BIT" | "BIT VARYING" | "VARBIT" => 1561,
            v if is_point_struct_type(v) => 1017,
            v if v.starts_with("DECIMAL")
                || v.starts_with("MYSQL_DECIMAL(")
                || ["HUGEINT", "UHUGEINT", "UBIGINT"].contains(&v) =>
            {
                1231
            }
            _ => {
                return Err(EngineError::unsupported(
                    "result array type has no verified PG encoding",
                ));
            }
        };
        return Ok(PgType::Catalog(oid));
    }
    let norm = normalize_scalar_duckdb_type(t);
    Ok(match norm.as_str() {
        "BOOLEAN" => PgType::Bool,
        "TINYINT" | "SMALLINT" => PgType::Int2,
        "INTEGER" | "UTINYINT" | "USMALLINT" => PgType::Int4,
        "BIGINT" | "UINTEGER" => PgType::Int8,
        "FLOAT" => PgType::Float4,
        "DOUBLE" => PgType::Float8,
        "VARCHAR" | "STRING" | "NULL" | "\"NULL\"" => PgType::Text,
        "BLOB" => PgType::Bytea,
        "DATE" => PgType::Date,
        "TIME" | "TIME WITHOUT TIME ZONE" => PgType::Time,
        "TIMETZ" | "TIME WITH TIME ZONE" => PgType::Timetz,
        "TIMESTAMP"
        | "TIMESTAMP WITHOUT TIME ZONE"
        | "TIMESTAMP_NS"
        | "TIMESTAMP_MS"
        | "TIMESTAMP_S" => PgType::Timestamp,
        "TIMESTAMPTZ" | "TIMESTAMP WITH TIME ZONE" => PgType::Timestamptz,
        "INTERVAL" => PgType::Interval,
        "UUID" => PgType::Uuid,
        "JSON" => PgType::Json,
        "BIT" => PgType::Catalog(1560),
        "BIT VARYING" | "VARBIT" => PgType::Catalog(1562),
        v if is_point_struct_type(v) => PgType::Point,
        v if v.starts_with("DECIMAL")
            || v.starts_with("MYSQL_DECIMAL(")
            || ["HUGEINT", "UHUGEINT", "UBIGINT"].contains(&v) =>
        {
            PgType::Numeric
        }
        _ => {
            return Err(EngineError::unsupported(
                "result type has no verified PG encoding",
            ));
        }
    })
}
pub(super) fn cell(a: &dyn Array, i: usize) -> Result<Cell> {
    if matches!(a.data_type(), DataType::Null) || a.is_null(i) {
        return Ok(Cell::Null);
    }
    macro_rules! value {
        ($ty:ty,$variant:ident) => {
            Cell::$variant(a.as_any().downcast_ref::<$ty>().unwrap().value(i).into())
        };
    }
    Ok(match a.data_type() {
        DataType::Boolean => value!(BooleanArray, Bool),
        DataType::Int8 => value!(Int8Array, I16),
        DataType::Int16 => value!(Int16Array, I16),
        DataType::UInt8 => value!(UInt8Array, I32),
        DataType::UInt16 => value!(UInt16Array, I32),
        DataType::Int32 => value!(Int32Array, I32),
        DataType::UInt32 => value!(UInt32Array, I64),
        DataType::Int64 => value!(Int64Array, I64),
        DataType::Float32 => value!(Float32Array, F32),
        DataType::Float64 => value!(Float64Array, F64),
        DataType::Utf8 => value!(StringArray, Text),
        DataType::LargeUtf8 => value!(LargeStringArray, Text),
        DataType::Binary => value!(BinaryArray, Bytes),
        DataType::LargeBinary => value!(LargeBinaryArray, Bytes),
        DataType::Date32 => value!(Date32Array, Date),
        DataType::UInt64 => Cell::Numeric(
            a.as_any()
                .downcast_ref::<UInt64Array>()
                .unwrap()
                .value(i)
                .to_string(),
        ),
        DataType::Decimal128(_, scale) => Cell::Numeric(decimal(
            a.as_any()
                .downcast_ref::<Decimal128Array>()
                .unwrap()
                .value(i)
                .to_string(),
            *scale,
        )),
        DataType::Decimal256(_, scale) => Cell::Numeric(decimal(
            a.as_any()
                .downcast_ref::<Decimal256Array>()
                .unwrap()
                .value(i)
                .to_string(),
            *scale,
        )),
        DataType::Time64(TimeUnit::Microsecond) => value!(Time64MicrosecondArray, Time),
        DataType::Time64(TimeUnit::Nanosecond) => Cell::Time(
            a.as_any()
                .downcast_ref::<Time64NanosecondArray>()
                .unwrap()
                .value(i)
                / 1000,
        ),
        DataType::Timestamp(unit, _) => Cell::Timestamp(
            match unit {
                TimeUnit::Second => a
                    .as_any()
                    .downcast_ref::<TimestampSecondArray>()
                    .unwrap()
                    .value(i)
                    .checked_mul(1_000_000),
                TimeUnit::Millisecond => a
                    .as_any()
                    .downcast_ref::<TimestampMillisecondArray>()
                    .unwrap()
                    .value(i)
                    .checked_mul(1000),
                TimeUnit::Microsecond => Some(
                    a.as_any()
                        .downcast_ref::<TimestampMicrosecondArray>()
                        .unwrap()
                        .value(i),
                ),
                TimeUnit::Nanosecond => Some(
                    a.as_any()
                        .downcast_ref::<TimestampNanosecondArray>()
                        .unwrap()
                        .value(i)
                        / 1000,
                ),
            }
            .ok_or_else(|| EngineError::new("22008", "timestamp out of range"))?,
        ),
        DataType::FixedSizeBinary(16) => {
            let bytes: [u8; 16] = a
                .as_any()
                .downcast_ref::<FixedSizeBinaryArray>()
                .unwrap()
                .value(i)
                .try_into()
                .map_err(|_| EngineError::new("22P02", "invalid fixed-width binary UUID"))?;
            Cell::Uuid(bytes)
        }
        DataType::Interval(unit) => match unit {
            IntervalUnit::MonthDayNano => {
                let v = a
                    .as_any()
                    .downcast_ref::<IntervalMonthDayNanoArray>()
                    .unwrap()
                    .value(i);
                Cell::Interval {
                    months: v.months,
                    days: v.days,
                    micros: v.nanoseconds / 1000,
                }
            }
            IntervalUnit::DayTime => {
                let v = a
                    .as_any()
                    .downcast_ref::<IntervalDayTimeArray>()
                    .unwrap()
                    .value(i);
                Cell::Interval {
                    months: 0,
                    days: v.days,
                    micros: i64::from(v.milliseconds) * 1000,
                }
            }
            IntervalUnit::YearMonth => {
                let months = a
                    .as_any()
                    .downcast_ref::<IntervalYearMonthArray>()
                    .unwrap()
                    .value(i);
                Cell::Interval {
                    months,
                    days: 0,
                    micros: 0,
                }
            }
        },
        DataType::Struct(fields) => {
            if fields.len() == 2
                && fields[0].name() == "x"
                && fields[1].name() == "y"
                && fields[0].data_type() == &DataType::Float64
                && fields[1].data_type() == &DataType::Float64
            {
                let s = a.as_any().downcast_ref::<StructArray>().unwrap();
                let xs = s.column(0).as_any().downcast_ref::<Float64Array>().unwrap();
                let ys = s.column(1).as_any().downcast_ref::<Float64Array>().unwrap();
                if xs.is_null(i) || ys.is_null(i) {
                    return Err(EngineError::new(
                        "22P02",
                        "POINT coordinate components must be non-null",
                    ));
                }
                Cell::Point {
                    x: xs.value(i),
                    y: ys.value(i),
                }
            } else {
                return Err(EngineError::unsupported(
                    "result value encoding is unsupported",
                ));
            }
        }
        DataType::List(field) => {
            if matches!(
                field.data_type(),
                DataType::List(_) | DataType::LargeList(_) | DataType::FixedSizeList(_, _)
            ) {
                return Err(EngineError::unsupported(
                    "multi-dimensional arrays are not implemented",
                ));
            }
            let values = a.as_any().downcast_ref::<ListArray>().unwrap().value(i);
            Cell::Array {
                lower_bound: 1,
                values: (0..values.len())
                    .map(|i| cell(values.as_ref(), i))
                    .collect::<Result<_>>()?,
            }
        }
        _ => {
            return Err(EngineError::unsupported(
                "result value encoding is unsupported",
            ));
        }
    })
}
fn decimal(mut s: String, scale: i8) -> String {
    if scale <= 0 {
        s.push_str(&"0".repeat((-scale) as usize));
        return s;
    }
    let neg = s.starts_with('-');
    if neg {
        s.remove(0);
    }
    while s.len() <= scale as usize {
        s.insert(0, '0');
    }
    s.insert(s.len() - scale as usize, '.');
    if neg {
        s.insert(0, '-');
    }
    s
}
pub(super) fn to_duckdb(c: &Cell) -> Value {
    match c {
        Cell::Oid(v) => Value::UInt(*v),
        Cell::NamedOid { oid, .. } => Value::UInt(*oid),
        Cell::Array { values, .. } => Value::List(values.iter().map(to_duckdb).collect()),
        Cell::Null => Value::Null,
        Cell::Bool(v) => Value::Boolean(*v),
        Cell::I16(v) => Value::SmallInt(*v),
        Cell::I32(v) => Value::Int(*v),
        Cell::I64(v) => Value::BigInt(*v),
        Cell::F32(v) => Value::Float(*v),
        Cell::F64(v) => Value::Double(*v),
        Cell::Text(v) | Cell::Numeric(v) => Value::Text(v.clone()),
        Cell::Bytes(v) => Value::Blob(v.clone()),
        Cell::Date(v) => Value::Date32(*v),
        Cell::Time(v) => {
            if *v == 86_400_000_000 {
                Value::Text("24:00:00".into())
            } else {
                Value::Time64(duckdb::types::TimeUnit::Microsecond, *v)
            }
        }
        Cell::Timetz {
            micros,
            west_offset,
        } => {
            let clock = modorch_fedengine_pg_compat::format_time_micros(*micros)
                .unwrap_or_else(|_| "00:00:00".into());
            let off = modorch_fedengine_pg_compat::format_signed_duration_offset(-*west_offset);
            Value::Text(format!("{clock}{off}"))
        }
        Cell::Timestamp(v) => Value::Timestamp(duckdb::types::TimeUnit::Microsecond, *v),
        Cell::Interval {
            months,
            days,
            micros,
        } => match micros.checked_mul(1000) {
            Some(nanos) => Value::Interval {
                months: *months,
                days: *days,
                nanos,
            },
            None => Value::Text(modorch_fedengine_pg_compat::format_interval(
                *months, *days, *micros,
            )),
        },
        Cell::Point { x, y } => Value::Struct(OrderedMap::from(vec![
            ("x".to_string(), Value::Double(*x)),
            ("y".to_string(), Value::Double(*y)),
        ])),
        Cell::Uuid(v) => Value::Text(uuid_text(v)),
    }
}
fn uuid_text(v: &[u8; 16]) -> String {
    let h = v.iter().map(|b| format!("{b:02x}")).collect::<String>();
    format!(
        "{}-{}-{}-{}-{}",
        &h[..8],
        &h[8..12],
        &h[12..16],
        &h[16..20],
        &h[20..]
    )
}

fn decode_duckdb_bit_bytes(bytes: &[u8]) -> Result<String> {
    let (&pad, data) = bytes
        .split_first()
        .ok_or_else(|| EngineError::new("22P02", "invalid DuckDB bitstring payload"))?;
    let pad = usize::from(pad);
    if data.is_empty() {
        return if pad == 0 {
            Ok(String::new())
        } else {
            Err(EngineError::new(
                "22P02",
                "invalid DuckDB bitstring padding",
            ))
        };
    }
    if pad >= 8 {
        return Err(EngineError::new(
            "22P02",
            "invalid DuckDB bitstring padding",
        ));
    }
    let total_bits = data.len() * 8 - pad;
    let mut out = String::with_capacity(total_bits);
    for bit_idx in pad..(data.len() * 8) {
        let byte = data[bit_idx / 8];
        let bit = (byte >> (7 - (bit_idx % 8))) & 1;
        out.push(if bit == 1 { '1' } else { '0' });
    }
    Ok(out)
}

/// Normalize physical Arrow values to the proven PostgreSQL result type, checking narrowing.
pub(super) fn coerce(c: Cell, t: PgType) -> Result<Cell> {
    if matches!(c, Cell::Null) {
        return Ok(c);
    }
    let number = match &c {
        Cell::I16(v) => Some(i64::from(*v)),
        Cell::I32(v) => Some(i64::from(*v)),
        Cell::I64(v) => Some(*v),
        _ => None,
    };
    let range = || {
        EngineError::new(
            "22003",
            "metadata integer is outside its PostgreSQL type range",
        )
    };
    Ok(match (t, number, c) {
        (PgType::Int2, Some(n), _) => Cell::I16(n.try_into().map_err(|_| range())?),
        (PgType::Int4, Some(n), _) => Cell::I32(n.try_into().map_err(|_| range())?),
        (PgType::Int8, Some(n), _) => Cell::I64(n),
        (PgType::Catalog(24 | 26 | 28 | 29 | 2205 | 2206), Some(n), _) => {
            Cell::Oid(n.try_into().map_err(|_| range())?)
        }
        (PgType::Catalog(1560 | 1562), _, Cell::Bytes(b)) => {
            Cell::Text(decode_duckdb_bit_bytes(&b)?)
        }
        (PgType::Numeric, _, Cell::Text(v)) => Cell::Numeric(v),
        (PgType::Timetz, _, Cell::Text(v)) => modorch_fedengine_pg_compat::decode_parameter(
            Some(v.as_bytes()),
            PgType::Timetz,
            false,
        )?,
        (PgType::Catalog(oid), _, Cell::Array { values, .. }) => {
            let element =
                modorch_fedengine_pg_compat::array_element_type(oid).unwrap_or(PgType::Text);
            Cell::Array {
                lower_bound: if matches!(oid, 22 | 30) { 0 } else { 1 },
                values: values
                    .into_iter()
                    .map(|c| coerce(c, element))
                    .collect::<Result<_>>()?,
            }
        }
        (_, _, c) => c,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use duckdb::Connection;

    #[test]
    fn duckdb_timetz_and_timezone_arrow_behavior() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch("SET TimeZone = 'Etc/GMT-8'").unwrap();
        let tz: String = conn
            .query_row("SELECT current_setting('TimeZone')", [], |r| r.get(0))
            .unwrap();
        assert_eq!(tz, "Etc/GMT-8");

        let mut d_stmt = conn
            .prepare("DESCRIBE SELECT TIMETZ '12:34:56.123456+08:00' AS tt, TIME '24:00:00' AS t24")
            .unwrap();
        let mut d_rows = d_stmt.query([]).unwrap();
        let row0 = d_rows.next().unwrap().unwrap();
        let dt0: String = row0.get(1).unwrap();
        let row1 = d_rows.next().unwrap().unwrap();
        let dt1: String = row1.get(1).unwrap();
        assert_eq!(type_name(&dt0).unwrap(), PgType::Timetz, "{dt0}");
        assert_eq!(type_name(&dt1).unwrap(), PgType::Time, "{dt1}");

        // Check DuckDB v2.0.0 Arrow TIME '24:00:00' and CAST(TIMETZ AS VARCHAR) -> Cell::Timetz
        let mut stmt = conn
            .prepare("SELECT TIME '24:00:00', CAST(TIMETZ '12:34:56.123456+08:00' AS VARCHAR)")
            .unwrap();
        let mut stream = stmt.stream_arrow([]).unwrap();
        let batch = stream.next().unwrap().unwrap();
        let c0 = cell(batch.column(0).as_ref(), 0).unwrap();
        assert!(matches!(c0, Cell::Time(86_400_000_000)));
        let c1 = cell(batch.column(1).as_ref(), 0).unwrap();
        let coerced = coerce(c1, PgType::Timetz).unwrap();
        assert!(
            matches!(
                coerced,
                Cell::Timetz {
                    micros: 45_296_123_456,
                    west_offset: -28_800
                }
            ),
            "got {coerced:?}"
        );
    }

    #[test]
    fn duckdb_bit_arrow_representation() {
        let conn = Connection::open_in_memory().unwrap();
        let mut d_stmt = conn
            .prepare("DESCRIBE SELECT '0101'::BIT AS b1, '101100111'::BIT AS b2, ['01'::BIT, '101'::BIT] AS ba")
            .unwrap();
        let mut d_rows = d_stmt.query([]).unwrap();
        let r0 = d_rows.next().unwrap().unwrap();
        let t0: String = r0.get(1).unwrap();
        let r1 = d_rows.next().unwrap().unwrap();
        let t1: String = r1.get(1).unwrap();
        let r2 = d_rows.next().unwrap().unwrap();
        let t2: String = r2.get(1).unwrap();
        assert_eq!(type_name(&t0).unwrap(), PgType::Catalog(1560), "{t0}");
        assert_eq!(type_name(&t1).unwrap(), PgType::Catalog(1560), "{t1}");
        assert_eq!(type_name(&t2).unwrap(), PgType::Catalog(1561), "{t2}");

        let mut stmt = conn
            .prepare("SELECT '0101'::BIT, '101100111'::BIT, ['01'::BIT, '101'::BIT], ''::BIT, CAST('0101' AS \"bit\")")
            .unwrap();
        let mut stream = stmt.stream_arrow([]).unwrap();
        let batch = stream.next().unwrap().unwrap();
        let c0 = coerce(
            cell(batch.column(0).as_ref(), 0).unwrap(),
            PgType::Catalog(1560),
        )
        .unwrap();
        let c1 = coerce(
            cell(batch.column(1).as_ref(), 0).unwrap(),
            PgType::Catalog(1560),
        )
        .unwrap();
        let c2 = coerce(
            cell(batch.column(2).as_ref(), 0).unwrap(),
            PgType::Catalog(1561),
        )
        .unwrap();
        let c3 = coerce(
            cell(batch.column(3).as_ref(), 0).unwrap(),
            PgType::Catalog(1560),
        )
        .unwrap();
        let c4 = coerce(
            cell(batch.column(4).as_ref(), 0).unwrap(),
            PgType::Catalog(1560),
        )
        .unwrap();
        drop(stream);
        drop(stmt);
        assert!(matches!(c0, Cell::Text(ref s) if s == "0101"), "c0={c0:?}");
        assert!(
            matches!(c1, Cell::Text(ref s) if s == "101100111"),
            "c1={c1:?}"
        );
        assert!(
            matches!(
                c2,
                Cell::Array { ref values, .. }
                    if matches!(values.as_slice(), [Cell::Text(a), Cell::Text(b)] if a == "01" && b == "101")
            ),
            "c2={c2:?}"
        );
        let expected_empty: String = conn
            .query_row("SELECT ''::BIT::VARCHAR", [], |r| r.get(0))
            .unwrap();
        assert!(
            matches!(c3, Cell::Text(ref s) if s == &expected_empty),
            "c3={c3:?} expected={expected_empty:?}"
        );
        assert!(matches!(c4, Cell::Text(ref s) if s == "0101"), "c4={c4:?}");
    }
}
