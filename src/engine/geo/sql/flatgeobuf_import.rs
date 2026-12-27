//! Bind FlatGeobuf column domains and expose one verified record at a time.
use super::*;
use crate::engine::{cancel::check_cancelled, executor::mem_budget::ScopedCharge};
use crate::parser::DataType;
use crate::types::{Column, ColumnSource};
use wodenbase_geo::fgb::{Attribute, ColumnType as Ty, Reader};

const OP: &str = "ST_FromFlatGeobuf";
fn invalid(msg: &str) -> QueryError {
    geo_err(
        crate::error::catalog::ER_GIS_INVALID_DATA,
        format!("{OP}: {msg}"),
    )
}
fn codec<T>(r: Result<T, &'static str>) -> Result<T, QueryError> {
    r.map_err(|msg| check_cancelled().err().unwrap_or_else(|| invalid(msg)))
}
pub(crate) type Fields = Vec<(String, DataType, bool)>;

fn fields(reader: &Reader) -> Result<Fields, QueryError> {
    use DataType as D;
    let mut result = vec![
        ("id".into(), D::Int, false),
        (
            "geom".into(),
            D::Geometry(crate::storage::schema::GeometrySubtype::Geometry, None),
            false,
        ),
    ];
    for (name, t) in reader.columns() {
        let kind = match *t {
            Ty::Bool => D::Bool,
            Ty::Byte | Ty::UByte => D::TinyInt,
            Ty::Short | Ty::UShort => D::SmallInt,
            Ty::Int | Ty::UInt => D::Int,
            Ty::Long | Ty::ULong => D::BigInt,
            Ty::Float => D::Float(None),
            Ty::Double => D::Double(None),
            Ty::String => D::Text(u32::MAX),
            Ty::DateTime => D::DateTime { fsp: 6 },
            Ty::Json => D::Json,
            Ty::Binary => D::Blob(u32::MAX),
            _ => return Err(invalid("unknown property type")),
        };
        result.push((
            name.clone(),
            kind,
            matches!(*t, Ty::UByte | Ty::UShort | Ty::UInt | Ty::ULong),
        ));
    }
    Ok(result)
}
fn typed_columns(fields: Fields) -> Vec<Column> {
    fields
        .into_iter()
        .map(|(name, ty, unsigned)| {
            let column_type = crate::storage::schema::DataTypeKind::from(ty).column_type();
            let mut source = ColumnSource::default();
            if unsigned {
                source.flags |= crate::mysql::protocol::UNSIGNED_FLAG;
            }
            if matches!(column_type, ColumnType::Geometry | ColumnType::Blob) {
                source.collation_id = Some(crate::charset::BINARY_COLLATION_ID);
            }
            if column_type == ColumnType::DateTime {
                source.decimals = Some(6);
            }
            Column {
                name,
                column_type,
                source,
            }
        })
        .collect()
}

fn datetime(text: &str) -> Result<Value, QueryError> {
    // PostgreSQL emits "+00" for whole-hour offsets and "+05:30"
    // otherwise. Preserve local timestamps without an offset as wall time.
    let dt = if let Some(local) = crate::engine::expr::parse_datetime_text_fast(text) {
        local.and_utc()
    } else {
        chrono::DateTime::parse_from_rfc3339(text)
            .or_else(|_| chrono::DateTime::parse_from_str(text, "%Y-%m-%d %H:%M:%S%.f%#z"))
            .map_err(|_| invalid("invalid DateTime"))?
            .to_utc()
    };
    if dt.timestamp_subsec_nanos() >= 1_000_000_000 || dt.timestamp_subsec_nanos() % 1000 != 0 {
        return Err(invalid("unsupported DateTime precision or leap second"));
    }
    Ok(Value::DateTime(dt.timestamp_micros()))
}

fn attribute(kind: Ty, value: Option<Attribute<'_>>) -> Result<Value, QueryError> {
    Ok(match value {
        None => Value::Null,
        Some(Attribute::Signed(i)) => Value::Int(i),
        Some(Attribute::Unsigned(i)) => Value::UInt(i),
        Some(Attribute::Real(f)) => Value::Double(f),
        Some(Attribute::Bytes(b)) => Value::Bytes(b.to_vec()),
        Some(Attribute::Text(t)) if kind == Ty::DateTime => datetime(t)?,
        Some(Attribute::Text(t)) if kind == Ty::Json => {
            Value::Json(crate::engine::json::parse_text(t, 2, OP)?)
        }
        Some(Attribute::Text(t)) => Value::String(t.to_owned()),
    })
}

pub(crate) struct Rows {
    reader: Reader,
    kinds: Vec<Ty>,
    _charge: ScopedCharge,
}
impl Rows {
    fn open(data: Vec<u8>) -> Result<Self, QueryError> {
        check_cancelled()?;
        let mut charge = ScopedCharge::new(0);
        charge.add_non_spillable(data.capacity())?;
        let reader = codec(Reader::open(data, || {
            check_cancelled().map_err(|_| "cancelled")
        }))?;
        super::super::srs::require(reader.srid(), OP)?;
        if reader.columns().len() > 4094 {
            return Err(invalid("too many columns"));
        }
        let mut bytes = 0usize;
        for (name, _) in reader.columns() {
            bytes += name.len() + 256;
        }
        charge.add_non_spillable(bytes)?;
        let kinds = reader.columns().iter().map(|c| c.1).collect();
        Ok(Self {
            reader,
            kinds,
            _charge: charge,
        })
    }
    pub(crate) fn create(value: Value, columns: &[Column]) -> Result<Option<Self>, QueryError> {
        let data = match value {
            Value::Null => return Ok(None),
            Value::Bytes(data) => data,
            _ => return Err(invalid("expected binary FlatGeobuf data")),
        };
        let rows = Self::open(data)?;
        let expected = typed_columns(fields(&rows.reader)?);
        let unsigned = crate::mysql::protocol::UNSIGNED_FLAG;
        if columns.len() != expected.len()
            || columns.iter().zip(expected).any(|(a, b)| {
                a.column_type != b.column_type || (a.source.flags ^ b.source.flags) & unsigned != 0
            })
        {
            return Err(invalid(
                "target row type does not match the FlatGeobuf schema",
            ));
        }
        Ok(Some(rows))
    }
    pub(crate) fn next(&mut self) -> Result<Option<Vec<Value>>, QueryError> {
        check_cancelled()?;
        let size = codec(self.reader.next_size())?;
        let mut scratch = ScopedCharge::new(0);
        scratch.add_non_spillable(
            size.saturating_mul(16)
                .saturating_add(self.kinds.len() * 96),
        )?;
        let Some(feature) = codec(self.reader.read())? else {
            return Ok(None);
        };
        let mut row = Vec::with_capacity(2 + self.kinds.len());
        row.push(Value::Int(i64::from(feature.id)));
        row.push(if let Some(mut geom) = feature.geometry {
            planar::external_axes(&mut geom)?;
            geom_to_value(geom)?
        } else {
            Value::Null
        });
        for (&k, v) in self.kinds.iter().zip(feature.attributes) {
            row.push(attribute(k, v)?);
        }
        Ok(Some(row))
    }
    pub(crate) fn schema(data: Vec<u8>, validate_rows: bool) -> Result<Fields, QueryError> {
        let mut rows = Self::open(data)?;
        let fields = fields(&rows.reader)?;
        let mut seen = std::collections::HashSet::new();
        for (name, _, _) in &fields {
            if name.chars().count() > 64
                || name.trim() != name
                || name.chars().any(char::is_control)
            {
                return Err(invalid("invalid column identifier"));
            }
            if !seen.insert(name.to_ascii_lowercase()) {
                return Err(crate::error::catalog::ER_DUP_FIELDNAME
                    .error(format!("Duplicate column name '{name}'")));
            }
        }
        if validate_rows {
            while rows.next()?.is_some() {}
        }
        Ok(fields)
    }
    pub(crate) fn infer(data: Vec<u8>) -> Result<Vec<Column>, QueryError> {
        Ok(typed_columns(Self::schema(data, false)?))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn flatgeobuf_timestamp_offsets_and_precision() {
        let instant = datetime("2026-01-02 04:22:33.452000").unwrap();
        for text in [
            "2026-01-02 04:22:33.452+00",
            "2026-01-02 11:22:33.452+07",
            "2026-01-01 23:22:33.452-05",
            "2026-01-02 09:52:33.452+05:30",
            "2026-01-02T04:22:33.452Z",
        ] {
            assert_eq!(datetime(text).unwrap(), instant, "{text}");
        }
        for text in [
            "2025-02-29",
            "2026-01-02 04:22:33.0000001",
            "2026-01-02 04:22:33+28",
            "2026-01-02T04:22:33.0000001Z",
        ] {
            assert!(datetime(text).is_err(), "{text}");
        }
    }
}
