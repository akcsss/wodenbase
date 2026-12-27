//! Geobuf FeatureCollection encoding for two-dimensional SQL row sources.
//! Keep features in input order. Precision is a collection-wide property,
//! so partial groups must merge before the coordinate pass.
use super::tile::{bytes, integer, varint, zigzag};
use super::*;
use crate::engine::cancel::check_cancelled;
use crate::engine::executor::mem_budget::{estimate_row_bytes, ScopedCharge};
use crate::engine::executor::sort::{compare_value_for_sort, SortField};
use crate::error::catalog::{ER_DATA_OUT_OF_RANGE, ER_WRONG_ARGUMENTS};

const OP: &str = "ST_AsGeobuf";

fn invalid() -> QueryError {
    geo_err(
        ER_WRONG_ARGUMENTS,
        "ST_AsGeobuf requires a row with a matching geometry column",
    )
}
fn limit() -> QueryError {
    geo_err(
        ER_DATA_OUT_OF_RANGE,
        "ST_AsGeobuf exceeds the coordinate or output limit",
    )
}
fn packet() -> usize {
    crate::engine::sysvar::builtin::connection::max_allowed_packet_bytes() as usize
}

#[derive(Clone, PartialEq)]
struct Schema {
    geometry: usize,
    keys: Vec<u8>,
}
impl Schema {
    fn bind(selector: &Value, fields: &[Value]) -> Result<Self, QueryError> {
        if fields.is_empty() || !fields.len().is_multiple_of(2) {
            return Err(invalid());
        }
        let requested = (!matches!(selector, Value::Null)).then(|| text_of(selector));
        let mut keys = Vec::new();
        let mut geometry = None;
        for (i, pair) in fields.chunks_exact(2).enumerate() {
            let descriptor = text_of(&pair[0]);
            let (tag, key) = descriptor.split_at_checked(1).ok_or_else(invalid)?;
            if geometry.is_none() && requested.as_deref().map_or(tag == "G", |s| s == key) {
                if tag != "G" {
                    return Err(invalid());
                }
                geometry = Some(i);
            } else {
                bytes(1, key.as_bytes(), &mut keys);
            }
        }
        Ok(Self {
            geometry: geometry.ok_or_else(invalid)?,
            keys,
        })
    }
}

fn property(v: &Value, out: &mut Vec<u8>) -> Result<(), QueryError> {
    match v {
        Value::Int(n) => integer(if *n < 0 { 4 } else { 3 }, n.unsigned_abs(), out),
        Value::UInt(n) => integer(3, *n, out),
        Value::Float(_) | Value::Double(_) => {
            let n = match v {
                Value::Float(n) => f64::from(*n),
                Value::Double(n) => *n,
                _ => unreachable!(),
            };
            out.push(0x11);
            out.extend_from_slice(&n.to_le_bytes());
        }
        Value::Geometry(_) => {
            let mut g = geom_value(v, OP)?;
            planar::external_axes(&mut g)?;
            let ewkb = wodenbase_geo::wkb::write_ewkb(&g, true);
            bytes(1, crate::util::hex::encode_upper(&ewkb).as_bytes(), out);
        }
        Value::Bytes(raw) => {
            let mut text = String::from("\\x");
            text.push_str(&crate::util::hex::encode_lower(raw));
            bytes(1, text.as_bytes(), out);
        }
        _ => bytes(1, v.to_display_string().as_bytes(), out),
    }
    Ok(())
}

fn properties(fields: &[Value], geometry: usize) -> Result<Vec<u8>, QueryError> {
    let mut body = Vec::new();
    let mut indexes = Vec::new();
    let mut encoded = Vec::new();
    let mut count = 0;
    for (i, pair) in fields.chunks_exact(2).enumerate() {
        if i == geometry || matches!(pair[1], Value::Null) {
            continue;
        }
        encoded.clear();
        property(&pair[1], &mut encoded)?;
        bytes(13, &encoded, &mut body);
        varint((i - usize::from(i > geometry)) as u64, &mut indexes);
        varint(count, &mut indexes);
        count += 1;
    }
    if !indexes.is_empty() {
        bytes(14, &indexes, &mut body);
    }
    Ok(body)
}

#[derive(Clone)]
struct Feature {
    geom: Geom,
    attributes: Vec<u8>,
    keys: Vec<Value>,
}

#[derive(Clone, Default)]
pub(crate) struct Geobuf {
    schema: Option<Schema>,
    features: Vec<Feature>,
    payload: usize,
}
impl Geobuf {
    pub(crate) fn heap_bytes(&self) -> usize {
        self.payload
            .saturating_add(self.features.capacity() * std::mem::size_of::<Feature>())
            .saturating_add(self.schema.as_ref().map_or(0, |s| s.keys.capacity()))
    }

    pub(crate) fn push(
        &mut self,
        selector: Value,
        mut fields: Vec<Value>,
        key_count: usize,
    ) -> Result<(), QueryError> {
        check_cancelled()?;
        let mut scratch = ScopedCharge::new(0);
        scratch.add_non_spillable(estimate_row_bytes(&fields).saturating_mul(5))?;
        if key_count > fields.len() {
            return Err(invalid());
        }
        let keys = if key_count == 0 {
            Vec::new()
        } else {
            let rest = fields.split_off(key_count);
            let mut keys = std::mem::replace(&mut fields, rest);
            keys.shrink_to_fit();
            keys
        };
        if self.schema.is_none() {
            self.schema = Some(Schema::bind(&selector, &fields)?);
        }
        let i = self.schema.as_ref().unwrap().geometry;
        let v = fields.get(i * 2 + 1).ok_or_else(invalid)?;
        let Value::Geometry(raw) = v else {
            return if matches!(v, Value::Null) {
                Ok(())
            } else {
                Err(invalid())
            };
        };
        let mut g = geom_value(v, OP)?;
        planar::external_axes(&mut g)?;
        let attributes = properties(&fields, i)?;
        // Include nested vector headers retained by decoded collections.
        let payload = raw
            .len()
            .saturating_mul(4)
            .saturating_add(attributes.capacity())
            .saturating_add(estimate_row_bytes(&keys));
        self.payload = self.payload.checked_add(payload).ok_or_else(limit)?;
        self.features.push(Feature {
            geom: g.geom,
            attributes,
            keys,
        });
        Ok(())
    }

    pub(crate) fn merge(&mut self, mut other: Self) -> Result<(), QueryError> {
        if self.schema.is_none() {
            *self = other;
            return Ok(());
        }
        if other.schema.is_some() && self.schema != other.schema {
            return Err(invalid());
        }
        self.payload = self.payload.checked_add(other.payload).ok_or_else(limit)?;
        self.features.append(&mut other.features);
        Ok(())
    }

    pub(crate) fn finish(mut self, ordering: &[SortField]) -> Result<Value, QueryError> {
        let Some(schema) = self.schema else {
            return Ok(Value::Null);
        };
        let mut scratch = ScopedCharge::new(0);
        scratch.add_non_spillable(
            self.payload
                .saturating_mul(3)
                .saturating_add(schema.keys.len()),
        )?;
        if !ordering.is_empty() {
            scratch.add_non_spillable(std::mem::size_of_val(self.features.as_slice()))?;
            check_cancelled()?;
            self.features.sort_by(|a, b| {
                a.keys
                    .iter()
                    .zip(&b.keys)
                    .zip(ordering)
                    .map(|((x, y), f)| compare_value_for_sort(x, y, *f))
                    .find(|cmp| !cmp.is_eq())
                    .unwrap_or(std::cmp::Ordering::Equal)
            });
        }
        // PostGIS 3.7 increases precision at most one digit per ordinate.
        let mut digits = 0;
        let mut scale = 1.0;
        for f in &self.features {
            check_cancelled()?;
            f.geom.for_each_coord(&mut |p| {
                for v in [p.x, p.y] {
                    if digits < 6 && ((v * scale).round() / scale - v).abs() >= 1e-6 {
                        digits += 1;
                        scale *= 10.;
                    }
                }
            });
            if digits == 6 {
                break;
            }
        }
        let mut output = schema.keys;
        if digits != 6 {
            integer(3, digits, &mut output);
        }
        let mut collection = Vec::new();
        let mut feature = Vec::new();
        for f in self.features {
            check_cancelled()?;
            feature.clear();
            bytes(1, &geometry(&f.geom, scale)?, &mut feature);
            feature.extend_from_slice(&f.attributes);
            if collection.len().saturating_add(feature.len()) > packet() {
                return Err(limit());
            }
            bytes(1, &feature, &mut collection);
        }
        bytes(4, &collection, &mut output);
        if output.len() > packet() {
            return Err(limit());
        }
        Ok(Value::Bytes(output))
    }
}

fn coordinates(line: &[Coord], scale: f64, out: &mut Vec<u8>) -> Result<(), QueryError> {
    let mut last = [0i64; 2];
    for (i, p) in line.iter().enumerate() {
        if i % 1024 == 0 {
            check_cancelled()?;
        }
        for (axis, n) in [p.x, p.y].into_iter().enumerate() {
            let q = (n * scale).ceil();
            if !(i64::MIN as f64..-(i64::MIN as f64)).contains(&q) {
                return Err(limit());
            }
            let q = q as i64;
            let delta = q.checked_sub(last[axis]).ok_or_else(limit)?;
            varint(zigzag(delta), out);
            last[axis] = q;
        }
    }
    Ok(())
}

fn geometry(g: &Geom, scale: f64) -> Result<Vec<u8>, QueryError> {
    use Geom::*;
    let mut out = Vec::new();
    let mut coords = Vec::new();
    let mut lengths = Vec::new();
    let kind = match g {
        Point(p) => {
            coordinates(std::slice::from_ref(p), scale, &mut coords)?;
            0
        }
        MultiPoint(points) | LineString(points) => {
            coordinates(points, scale, &mut coords)?;
            if matches!(g, MultiPoint(_)) {
                1
            } else {
                2
            }
        }
        MultiLineString(lines) | Polygon(lines) => {
            let polygon = matches!(g, Polygon(_));
            for line in lines {
                let points = if polygon {
                    &line[..line.len().saturating_sub(1)]
                } else {
                    line.as_slice()
                };
                if lines.len() > 1 {
                    varint(points.len() as u64, &mut lengths);
                }
                coordinates(points, scale, &mut coords)?;
            }
            if polygon {
                4
            } else {
                3
            }
        }
        MultiPolygon(polys) => {
            if !polys.is_empty() {
                varint(polys.len() as u64, &mut lengths);
            }
            for poly in polys {
                varint(poly.len() as u64, &mut lengths);
                for ring in poly {
                    let n = ring.len().saturating_sub(1);
                    varint(n as u64, &mut lengths);
                    coordinates(&ring[..n], scale, &mut coords)?;
                }
            }
            5
        }
        GeometryCollection(gs) => {
            integer(1, 6, &mut out);
            for member in gs {
                check_cancelled()?;
                bytes(4, &geometry(member, scale)?, &mut out);
            }
            return Ok(out);
        }
    };
    integer(1, kind, &mut out);
    if !lengths.is_empty() {
        bytes(2, &lengths, &mut out);
    }
    if !coords.is_empty() {
        bytes(3, &coords, &mut out);
    }
    Ok(out)
}
