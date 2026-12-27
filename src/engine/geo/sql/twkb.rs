//! TWKB is a transport format only. SQL geometry values continue to use
//! the internal SRID + WKB representation.
use super::*;
use crate::engine::cancel::check_cancelled;
use crate::engine::executor::mem_budget::ScopedCharge;
use crate::error::catalog::{ER_DATA_OUT_OF_RANGE, ER_GIS_INVALID_DATA, ER_WRONG_ARGUMENTS};
use Geom::*;

mod read;
mod write;

const BBOX: u8 = 1;
const SIZE: u8 = 2;
const IDS: u8 = 4;
const EXTENDED: u8 = 8;
const EMPTY: u8 = 16;

fn packet_limit() -> usize {
    usize::try_from(crate::engine::sysvar::builtin::connection::max_allowed_packet_bytes())
        .unwrap_or(usize::MAX)
}

fn too_large() -> QueryError {
    geo_err(
        ER_DATA_OUT_OF_RANGE,
        "TWKB conversion exceeds the packet limit",
    )
}

fn zigzag(n: i64) -> u64 {
    ((n as u64) << 1) ^ ((n >> 63) as u64)
}

fn unzigzag(n: u64) -> i64 {
    (n >> 1) as i64 ^ -((n & 1) as i64)
}

pub(super) fn decode(value: &Value) -> Result<Value, QueryError> {
    let _input = geometry_workspace(std::slice::from_ref(value), 1)?;
    let bytes = super::super::geometry_input_bytes(value, "ST_GeomFromTWKB")?;
    let mut budget = ScopedCharge::new(0);
    let geom = read::decode(&bytes, packet_limit(), &mut budget)?;
    check_cancelled()?;
    geom_to_value(Geometry::new(0, geom))
}

pub(super) fn encode(values: &[Value], arrays: bool) -> Result<Value, QueryError> {
    const OP: &str = "ST_AsTWKB";
    let mut budget = geometry_workspace(values, 5)?;
    let (geometry, ids, options) = if arrays {
        // The parser stores both lists in lexical order, then five
        // option slots. Keeping that order matters for bound parameters.
        let n = values
            .len()
            .checked_sub(5)
            .filter(|n| n % 2 == 0)
            .ok_or_else(|| wrong_count(OP))?
            / 2;
        budget.add_non_spillable(n.saturating_mul(96))?;
        let mut srid = None;
        let mut parts = Vec::with_capacity(n);
        let mut ids = Vec::with_capacity(n);
        for (i, (item, id)) in values[..n].iter().zip(&values[n..2 * n]).enumerate() {
            if i % 1024 == 0 {
                check_cancelled()?;
            }
            if matches!(item, Value::Null) || matches!(id, Value::Null) {
                continue;
            }
            let mut g = geom_value(item, OP)?;
            srid.get_or_insert(g.srid);
            planar::external_axes(&mut g)?;
            parts.push(g.geom);
            // PostGIS 3.7 stores array IDs through a signed 32-bit slot.
            // Reject overflow explicitly rather than silently narrowing.
            ids.push(i64::from(integer_option(id, OP)?));
        }
        let Some(srid) = srid else {
            return Ok(Value::Null);
        };
        (
            Geometry::new(srid, GeometryCollection(parts)),
            ids,
            &values[2 * n..],
        )
    } else {
        if matches!(values[0], Value::Null) {
            return Ok(Value::Null);
        }
        let mut g = geom_value(&values[0], OP)?;
        planar::external_axes(&mut g)?;
        (g, Vec::new(), &values[1..])
    };
    let option = |i| {
        options
            .get(i)
            .filter(|v| !matches!(v, Value::Null))
            .map(|v| integer_option(v, OP))
            .transpose()
    };
    let precision = match option(0)? {
        Some(n @ -7..=7) => n,
        Some(_) => {
            return Err(geo_err(
                ER_WRONG_ARGUMENTS,
                "ST_AsTWKB XY precision must be between -7 and 7",
            ))
        }
        None if super::super::srs::require(geometry.srid, OP)?.kind
            == super::super::srs::SrsKind::Geographic =>
        {
            5
        }
        None => 0,
    };
    // PostGIS accepts these positional arguments for XY inputs too.
    option(1)?;
    option(2)?;
    let flag = |i, bit| match option(i)? {
        None | Some(0) => Ok(0),
        Some(1) => Ok(bit),
        _ => Err(geo_err(
            ER_WRONG_ARGUMENTS,
            "ST_AsTWKB size and box flags must be 0 or 1",
        )),
    };
    let flags = flag(3, SIZE)? | flag(4, BBOX)?;
    let bytes = write::encode(
        &geometry.geom,
        &ids,
        precision,
        flags,
        packet_limit(),
        &mut budget,
    )?;
    Ok(Value::Bytes(bytes))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spatial_twkb_limits_and_truncation() {
        let g = GeometryCollection(vec![
            LineString(
                (0..300)
                    .map(|i| Coord {
                        x: i as f64,
                        y: -(i as f64),
                    })
                    .collect(),
            ),
            Point(Coord { x: 1., y: 2. }),
        ]);
        let mut budget = ScopedCharge::new(0);
        let v = write::encode(&g, &[123, -7], 3, BBOX | SIZE, 8192, &mut budget).unwrap();
        let wkb = write_wkb(&g).len() + 4;
        for end in 0..v.len() {
            assert!(
                read::decode(&v[..end], wkb, &mut ScopedCharge::new(0)).is_err(),
                "{end}"
            );
        }
        assert_eq!(read::decode(&v, wkb, &mut budget).unwrap(), g);
        assert!(read::decode(&v, wkb - 1, &mut budget).is_err());
        assert!(write::encode(&g, &[123, -7], 3, BBOX | SIZE, v.len() - 1, &mut budget).is_err());
        let mut nested = vec![7, 0, 1].repeat(32);
        nested.extend_from_slice(&[1, 0, 2, 4]);
        assert!(read::decode(&nested, 8192, &mut budget).is_ok());
        nested.splice(0..0, [7, 0, 1]);
        assert!(read::decode(&nested, 8192, &mut budget).is_err());
    }
}
