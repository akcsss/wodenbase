//! Encoded polyline stores signed deltas in latitude, longitude order.
//! Work in external XY at both SQL boundaries, regardless of storage axes.
use super::*;
use crate::engine::cancel::check_cancelled;
use crate::engine::executor::mem_budget::ScopedCharge;

pub(super) fn eval(op: &str, v: &[Value]) -> Result<Value, QueryError> {
    check_cancelled()?;
    // At 13 decimal places even an antimeridian jump fits exactly in
    // the integer range of f64 before zigzag coding.
    let precision = match v.get(1).map(|v| integer_option(v, op)).transpose()? {
        None | Some(..=-1) => 5,
        Some(n @ 0..=13) => n,
        _ => {
            return Err(geo_err(
                crate::error::catalog::ER_DATA_OUT_OF_RANGE,
                format!("{op} precision exceeds 13 decimal places"),
            ))
        }
    };
    let scale = 10_i64.pow(precision as u32) as f64;
    let mut charge = ScopedCharge::new(0);
    if op == "ST_ASENCODEDPOLYLINE" {
        let bytes = super::super::geometry_input_bytes(&v[0], op)?;
        charge.add_non_spillable(bytes.len().saturating_mul(4).saturating_add(128))?;
        let mut g = read_geometry(&bytes)?;
        validate_geometry_srs(&g, op)?;
        if g.srid != 4326 {
            return Err(geo_err(
                crate::error::catalog::ER_WRONG_ARGUMENTS,
                format!("{op} requires SRID 4326"),
            ));
        }
        planar::external_axes(&mut g)?;
        let points = match g.geom {
            Geom::LineString(points) | Geom::MultiPoint(points) => points,
            _ => {
                return Err(geo_err(
                    crate::error::catalog::ER_UNEXPECTED_GEOMETRY_TYPE,
                    format!("{op} requires a LineString or MultiPoint"),
                ))
            }
        };
        let mut out = String::with_capacity(points.len().saturating_mul(4));
        let mut previous = [0_i64; 2];
        for (i, p) in points.iter().enumerate() {
            if i % 1024 == 0 {
                check_cancelled()?;
            }
            for (last, coord) in previous.iter_mut().zip([p.y, p.x]) {
                let current = (coord * scale).round() as i64;
                let delta = current - *last;
                *last = current;
                let mut bits = ((delta << 1) ^ (delta >> 63)) as u64;
                while bits >= 32 {
                    out.push((95 + (bits & 31) as u8) as char);
                    bits >>= 5;
                }
                out.push((63 + bits as u8) as char);
            }
        }
        if crate::engine::expr::string_result_exceeds_packet(
            "st_asencodedpolyline",
            out.len() as u64,
        ) {
            return Ok(Value::Null);
        }
        return Ok(Value::String(out));
    }
    let input = match &v[0] {
        Value::Bytes(b) => b.as_slice(),
        text => crate::types::value_str(text)
            .ok_or_else(|| invalid_gis_data(op))?
            .as_bytes(),
    };
    // Count terminators before reserving the expanded coordinate and WKB
    // buffers. A valid vertex has exactly two terminated integers.
    let mut count = 0usize;
    for chunk in input.chunks(4096) {
        check_cancelled()?;
        for &b in chunk {
            if !(63..=126).contains(&b) {
                return Err(invalid_gis_data(op));
            }
            count += usize::from(b < 95);
        }
    }
    if count % 2 != 0 || count == 2 || input.last().is_some_and(|&b| b >= 95) {
        return Err(invalid_gis_data(op));
    }
    let vertices = count / 2;
    let output = 13u64 + vertices as u64 * 16;
    if output > crate::engine::sysvar::builtin::connection::max_allowed_packet_bytes()
        || vertices > u32::MAX as usize
    {
        return Err(geo_err(
            crate::error::catalog::ER_DATA_OUT_OF_RANGE,
            format!("{op} geometry exceeds the output limit"),
        ));
    }
    charge.add_non_spillable(vertices.saturating_mul(64).saturating_add(128))?;
    let mut line = Vec::with_capacity(vertices);
    let mut bytes = input.iter().copied();
    let (mut lat, mut lon) = (0_i64, 0_i64);
    for i in 0..vertices {
        if i % 1024 == 0 {
            check_cancelled()?;
        }
        lat = lat
            .checked_add(delta(&mut bytes, op)?)
            .ok_or_else(|| invalid_gis_data(op))?;
        lon = lon
            .checked_add(delta(&mut bytes, op)?)
            .ok_or_else(|| invalid_gis_data(op))?;
        line.push(Coord {
            x: lon as f64 / scale,
            y: lat as f64 / scale,
        });
    }
    let mut g = Geometry::new(4326, Geom::LineString(line));
    planar::external_axes(&mut g)?;
    geom_to_value(g)
}

fn delta(bytes: &mut impl Iterator<Item = u8>, op: &str) -> Result<i64, QueryError> {
    let mut n = 0_i64;
    // 11 five-bit groups cover every supported scaled delta. Reject
    // unterminated and oversized integers before shifting out of range.
    for shift in (0..55).step_by(5) {
        let chunk = bytes.next().ok_or_else(|| invalid_gis_data(op))? - 63;
        n |= i64::from(chunk & 31) << shift;
        if chunk < 32 {
            return Ok((n >> 1) ^ -(n & 1));
        }
    }
    Err(invalid_gis_data(op))
}
