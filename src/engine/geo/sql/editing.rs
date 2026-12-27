//! XY geometry editors. Asymmetric axis options refer to external X/Y.
use super::*;
use crate::engine::cancel::check_cancelled;
use Geom::*;
mod median;
mod smoothing;

fn invalid(message: impl Into<String>) -> QueryError {
    geo_err(crate::error::catalog::ER_WRONG_ARGUMENTS, message)
}

fn flag(op: &str, value: &Value) -> Result<bool, QueryError> {
    match integer_option(value, op)? {
        0 => Ok(false),
        1 => Ok(true),
        _ => Err(invalid(format!("{op} expects a boolean option (0 or 1)"))),
    }
}

pub(super) fn evaluate(op: &str, args: &[Value]) -> Result<Value, QueryError> {
    if matches!(args[0], Value::Null) {
        return Ok(Value::Null);
    }
    let mut charge = geometry_workspace(&args[..1], 6)?;
    let mut g = geom_value(&args[0], op)?;
    match op {
        "ST_CHAIKINSMOOTHING" | "ST_CATMULLROMSMOOTHING" => {
            smoothing::apply(op, &mut g.geom, &args[1..], &mut charge)?;
        }
        "ST_REMOVESMALLPARTS" => {
            let mut thresholds = [finite_option(op, &args[1])?, finite_option(op, &args[2])?];
            if super::super::internal_axis_swap(g.srid)? {
                thresholds.swap(0, 1);
            }
            filter_parts(&mut g.geom, thresholds)?;
        }
        "ST_QUANTIZECOORDINATES" => {
            if matches!(args[1], Value::Null) {
                return Err(invalid("ST_QuantizeCoordinates requires X precision"));
            }
            let x = integer_option(&args[1], op)?;
            let mut precision = [x, x];
            // Z and M precision arguments are checked even on XY input.
            for (i, v) in args[2..].iter().enumerate() {
                if !matches!(v, Value::Null) {
                    let digits = integer_option(v, op)?;
                    if i == 0 {
                        precision[1] = digits;
                    }
                }
            }
            if super::super::internal_axis_swap(g.srid)? {
                precision.swap(0, 1);
            }
            quantize(&mut g.geom, precision)?;
        }
        "ST_GEOMETRICMEDIAN" => {
            // The fused XY norm rounds one product. Apply it in external
            // axis order to make the estimate independent of storage axes.
            planar::external_axes(&mut g)?;
            let Some(center) = median::compute(op, &g.geom, &args[1..], &mut charge)? else {
                return Ok(Value::Null);
            };
            g.geom = Point(center);
            planar::external_axes(&mut g)?;
        }
        _ => unreachable!(),
    }
    check_cancelled()?;
    let out = geom_to_value(g)?;
    if let Value::Geometry(bytes) = &out {
        if bytes.len() as u64
            > crate::engine::sysvar::builtin::connection::max_allowed_packet_bytes()
        {
            return Err(geo_err(
                crate::error::catalog::ER_DATA_OUT_OF_RANGE,
                format!("{op} result exceeds the packet limit"),
            ));
        }
    }
    Ok(out)
}

// Convert decimal precision to a binary precision, rounding towards
// positive infinity. Use wide arithmetic for signed int4 extremes.
fn binary_precision(digits: i32) -> i64 {
    (i64::from(digits) * 851 + 255) / 256 - i64::from(digits < 0)
}
fn trim(x: f64, precision: i64) -> f64 {
    let bits = x.to_bits();
    let exp = ((bits >> 52) & 0x7ff) as i64 - 1023;
    let keep = (1 + exp + precision).clamp(1, 52);
    f64::from_bits(bits & (u64::MAX << (52 - keep)))
}
fn quantize(g: &mut Geom, digits: [i32; 2]) -> Result<(), QueryError> {
    let [x, y] = digits.map(binary_precision);
    let mut status = Ok(());
    let mut n = 0usize;
    g.for_each_coord_mut(&mut |p| {
        if status.is_err() {
            return;
        }
        if n % 4096 == 0 {
            status = check_cancelled();
        }
        n += 1;
        p.x = trim(p.x, x);
        p.y = trim(p.y, y);
    });
    status
}

fn fits(line: &[Coord], min: [f64; 2]) -> Result<bool, QueryError> {
    check_cancelled()?;
    let Some(&p) = line.first() else {
        return Ok(false);
    };
    let mut bounds = Mbr::of_coord(p);
    for (i, &v) in line.iter().enumerate() {
        if i % 4096 == 0 {
            check_cancelled()?;
        }
        bounds.expand(v);
        if bounds.maxx - bounds.minx >= min[0] && bounds.maxy - bounds.miny >= min[1] {
            return Ok(true);
        }
    }
    Ok(false)
}
fn filter_polygon(rings: &mut Vec<Vec<Coord>>, min: [f64; 2]) -> Result<(), QueryError> {
    if rings.is_empty() {
        return Ok(());
    }
    if !fits(&rings[0], min)? {
        rings.clear();
        return Ok(());
    }
    for hole in &mut rings[1..] {
        if !fits(hole, min)? {
            hole.clear();
        }
    }
    rings.retain(|r| !r.is_empty());
    Ok(())
}
fn filter_parts(g: &mut Geom, min: [f64; 2]) -> Result<(), QueryError> {
    if min[0] <= 0. && min[1] <= 0. {
        return Ok(());
    }
    match g {
        LineString(line) => {
            if !fits(line, min)? {
                line.clear();
            }
        }
        MultiLineString(lines) => {
            for line in lines.iter_mut() {
                if !fits(line, min)? {
                    line.clear();
                }
            }
            lines.retain(|line| !line.is_empty());
        }
        Polygon(p) => filter_polygon(p, min)?,
        MultiPolygon(polys) => {
            for p in polys.iter_mut() {
                filter_polygon(p, min)?;
            }
            polys.retain(|p| !p.is_empty());
        }
        Point(_) | MultiPoint(_) | GeometryCollection(_) => {}
    }
    Ok(())
}
