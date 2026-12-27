//! Typed FlatGeobuf aggregation for ST_AsFlatGeobuf.
use super::*;
use crate::engine::cancel::check_cancelled;
use crate::engine::executor::mem_budget::{estimate_row_bytes, ScopedCharge};
use crate::engine::executor::sort::{compare_value_for_sort, SortField};
use crate::error::catalog::{ER_DATA_OUT_OF_RANGE, ER_WRONG_ARGUMENTS};
use wodenbase_geo::fgb::{self, ColumnType as Field, WriteError};

const OP: &str = "ST_AsFlatGeobuf";
fn invalid(msg: &str) -> QueryError {
    geo_err(ER_WRONG_ARGUMENTS, format!("{OP}: {msg}"))
}
fn limit() -> QueryError {
    geo_err(
        ER_DATA_OUT_OF_RANGE,
        "ST_AsFlatGeobuf exceeds the output or property range",
    )
}
fn packet() -> usize {
    crate::engine::sysvar::builtin::connection::max_allowed_packet_bytes() as usize
}
fn write_error(e: WriteError) -> QueryError {
    match e {
        WriteError::TooLarge => limit(),
        WriteError::Index => invalid("cannot construct the spatial index"),
        WriteError::Cancelled => check_cancelled()
            .err()
            .unwrap_or_else(|| invalid("encoding cancelled")),
        WriteError::Unsupported => invalid("unsupported geometry nesting, empty component or SRID"),
    }
}

#[derive(Clone, PartialEq)]
struct Schema {
    geometry: usize,
    layer: fgb::Layer,
}
impl Schema {
    fn bind(selector: &Value, index: &Value, fields: &[Value]) -> Result<Self, QueryError> {
        let indexed = match index {
            Value::Null | Value::Int(0) | Value::UInt(0) => false,
            Value::Int(1) | Value::UInt(1) => true,
            _ => return Err(invalid("index must be boolean, 0, 1 or NULL")),
        };
        let requested = (!matches!(selector, Value::Null)).then(|| text_of(selector));
        let mut columns = Vec::new();
        let mut geometry = None;
        for (i, pair) in fields.chunks_exact(2).enumerate() {
            let descriptor = text_of(&pair[0]);
            let (tag, key) = descriptor
                .split_at_checked(1)
                .ok_or_else(|| invalid("invalid row descriptor"))?;
            if tag == "G" {
                if geometry.is_some() {
                    return Err(invalid(
                        "multiple geometry columns, project one geometry in a subquery",
                    ));
                }
                if requested.as_deref().is_some_and(|s| s != key) {
                    return Err(invalid("geometry column name does not match"));
                }
                geometry = Some(i);
                continue;
            }
            let field = match tag {
                "b" => Field::Bool,
                "s" => Field::Short,
                "i" => Field::Int,
                "l" => Field::Long,
                "f" => Field::Float,
                "d" => Field::Double,
                "a" => Field::String,
                "t" => Field::DateTime,
                _ => return Err(invalid(&format!("unsupported property type for '{key}'"))),
            };
            columns.push((key.to_owned(), field));
        }
        let geometry = geometry.ok_or_else(|| invalid("no geometry column found"))?;
        if columns.len() > u16::MAX as usize {
            return Err(limit());
        }
        Ok(Self {
            geometry,
            layer: fgb::Layer { indexed, columns },
        })
    }

    fn properties(&self, fields: &[Value]) -> Result<Vec<u8>, QueryError> {
        let mut data = Vec::new();
        for (i, (_, kind)) in self.layer.columns.iter().enumerate() {
            let slot = i + usize::from(i >= self.geometry);
            let v = fields
                .get(slot * 2 + 1)
                .ok_or_else(|| invalid("missing property"))?;
            if matches!(v, Value::Null) {
                continue;
            }
            data.extend_from_slice(&(i as u16).to_le_bytes());
            let int = || match v {
                Value::Int(n) => Ok(*n),
                Value::UInt(n) => i64::try_from(*n).map_err(|_| limit()),
                _ => Err(invalid("integer property type mismatch")),
            };
            match *kind {
                Field::Bool => match int()? {
                    0 => data.push(0),
                    1 => data.push(1),
                    _ => return Err(limit()),
                },
                Field::Short => data
                    .extend_from_slice(&i16::try_from(int()?).map_err(|_| limit())?.to_le_bytes()),
                Field::Int => data
                    .extend_from_slice(&i32::try_from(int()?).map_err(|_| limit())?.to_le_bytes()),
                Field::Long => data.extend_from_slice(&int()?.to_le_bytes()),
                Field::Float => data.extend_from_slice(&(as_f64(v)? as f32).to_le_bytes()),
                Field::Double => data.extend_from_slice(&as_f64(v)?.to_le_bytes()),
                Field::String | Field::DateTime => {
                    let text = v.to_display_string();
                    let len = u32::try_from(text.len()).map_err(|_| limit())?;
                    data.extend_from_slice(&len.to_le_bytes());
                    data.extend_from_slice(text.as_bytes());
                }
                _ => return Err(invalid("unsupported attribute")),
            }
        }
        Ok(data)
    }
    fn storage(&self) -> usize {
        self.layer.columns.capacity() * std::mem::size_of::<(String, Field)>()
            + self
                .layer
                .columns
                .iter()
                .map(|(n, _)| n.capacity())
                .sum::<usize>()
    }
}

#[derive(Clone)]
struct Entry {
    record: fgb::Record,
    keys: Vec<Value>,
}

#[derive(Clone, Default)]
pub(crate) struct FlatGeobuf {
    schema: Option<Schema>,
    domain: Option<(u32, u32)>,
    entries: Vec<Entry>,
    payload: usize,
    record_bytes: usize,
}

impl FlatGeobuf {
    fn accept(&mut self, kind: u32, srid: u32) -> Result<(), QueryError> {
        if let Some((expected, srs)) = self.domain {
            if kind != expected {
                return Err(invalid("mixed geometry types are unsupported"));
            }
            if srs != srid {
                return Err(srid_mismatch(OP, srs, srid));
            }
        } else {
            self.domain = Some((kind, srid));
        }
        Ok(())
    }
    pub(crate) fn heap_bytes(&self) -> usize {
        self.payload
            .saturating_add(self.entries.capacity() * std::mem::size_of::<Entry>())
            .saturating_add(self.schema.as_ref().map_or(0, Schema::storage))
    }
    pub(crate) fn push(
        &mut self,
        selector: Value,
        mut fields: Vec<Value>,
        key_count: usize,
    ) -> Result<(), QueryError> {
        check_cancelled()?;
        let mut scratch = ScopedCharge::new(0);
        scratch.add_non_spillable(estimate_row_bytes(&fields).saturating_mul(8))?;
        let Some((flag, values)) = fields.get(key_count..).and_then(|v| v.split_first()) else {
            return Err(invalid("missing index flag"));
        };
        if self.schema.is_none() {
            self.schema = Some(Schema::bind(&selector, flag, values)?);
        }
        let schema = self.schema.as_ref().unwrap();
        let props = schema.properties(values)?;
        let value = values
            .get(schema.geometry * 2 + 1)
            .ok_or_else(|| invalid("missing geometry"))?;
        let geom = if matches!(value, Value::Null) {
            None
        } else {
            let mut g = geom_value(value, OP)?;
            self.accept(g.geom.type_code(), g.srid)?;
            planar::external_axes(&mut g)?;
            Some(g.geom)
        };
        let remaining = packet().checked_sub(self.record_bytes).ok_or_else(limit)?;
        let record = fgb::record(geom.as_ref(), &props, remaining).map_err(write_error)?;
        fields.truncate(key_count);
        fields.shrink_to_fit();
        self.record_bytes = self
            .record_bytes
            .checked_add(record.storage())
            .ok_or_else(limit)?;
        self.payload = self
            .payload
            .checked_add(record.storage().saturating_add(estimate_row_bytes(&fields)))
            .ok_or_else(limit)?;
        self.entries.push(Entry {
            record,
            keys: fields,
        });
        Ok(())
    }
    pub(crate) fn merge(&mut self, mut other: Self) -> Result<(), QueryError> {
        if self.schema.is_none() {
            *self = other;
            return Ok(());
        }
        if other.schema.is_some() && self.schema != other.schema {
            return Err(invalid("incompatible partial groups"));
        }
        if let Some((kind, srid)) = other.domain {
            self.accept(kind, srid)?;
        }
        self.record_bytes = self
            .record_bytes
            .checked_add(other.record_bytes)
            .ok_or_else(limit)?;
        if self.record_bytes > packet() {
            return Err(limit());
        }
        self.payload = self.payload.checked_add(other.payload).ok_or_else(limit)?;
        self.entries.append(&mut other.entries);
        Ok(())
    }
    pub(crate) fn finish(mut self, ordering: &[SortField]) -> Result<Value, QueryError> {
        let Some(schema) = self.schema else {
            return Ok(Value::Null);
        };
        check_cancelled()?;
        let mut scratch = ScopedCharge::new(0);
        // Cover the header builder, final packet, stable sort, leaf
        // permutation, temporary node array and the packed index itself.
        let per_row = if schema.layer.indexed { 320 } else { 32 };
        scratch.add_non_spillable(
            self.record_bytes
                .saturating_add(schema.storage().saturating_mul(8))
                .saturating_add(self.entries.len().saturating_mul(per_row))
                .saturating_add(2048),
        )?;
        if !ordering.is_empty() {
            scratch.add_non_spillable(std::mem::size_of_val(self.entries.as_slice()))?;
            self.entries.sort_by(|a, b| {
                a.keys
                    .iter()
                    .zip(&b.keys)
                    .zip(ordering)
                    .map(|((x, y), f)| compare_value_for_sort(x, y, *f))
                    .find(|cmp| !cmp.is_eq())
                    .unwrap_or(std::cmp::Ordering::Equal)
            });
        }
        let records: Vec<_> = self.entries.iter().map(|e| &e.record).collect();
        let (kind, srid) = self.domain.unwrap_or_default();
        let bytes = schema
            .layer
            .encode(kind, srid, &records, packet(), || {
                check_cancelled().is_err()
            })
            .map_err(write_error)?;
        check_cancelled()?;
        Ok(Value::Bytes(bytes))
    }
}
