//! Planar shape analysis. Keep typed empty results and the original SRID.
use super::*;

fn argument(op: &str, detail: &str) -> QueryError {
    geo_err(
        crate::error::catalog::ER_WRONG_ARGUMENTS,
        format!("{op}: {detail}"),
    )
}

fn parameter(op: &str, v: Option<&Value>, default: f64, max: f64) -> Result<f64, QueryError> {
    let n = v.map(as_f64).transpose()?.unwrap_or(default);
    if n.is_finite() && (0.0..=max).contains(&n) {
        Ok(n)
    } else {
        Err(argument(op, "parameter out of range"))
    }
}

fn integer(op: &str, v: Option<&Value>, default: i32, max: i32) -> Result<i32, QueryError> {
    let x = parameter(op, v, f64::from(default), f64::from(max))?;
    if x.fract() != 0. {
        return Err(argument(op, "expected an integer"));
    }
    Ok(x as i32)
}

pub(super) fn evaluate(op: &str, args: &[Value]) -> Result<Value, QueryError> {
    if matches!(args[0], Value::Null) {
        return Ok(Value::Null);
    }
    let g = geom_value(&args[0], op)?;
    if op == "ST_ORDERINGEQUALS" {
        return Ok(Value::Int(i64::from(g == geom_value(&args[1], op)?)));
    }
    let n = constructive::vertex_count(&g.geom);
    let mut charge = constructive::reserve(op, n)?;
    if op == "ST_POINTS" {
        let mut points = Vec::with_capacity(n);
        g.geom.for_each_coord(&mut |c| points.push(c));
        crate::engine::cancel::check_cancelled()?;
        return geom_to_value(Geometry::new(g.srid, Geom::MultiPoint(points)));
    }
    require_planar(op, &g)?;
    // Budget for foreign triangulation state and expanded output as well
    // as the input. The ordinary GEOS result byte limit still applies.
    if matches!(
        op,
        "ST_DELAUNAYTRIANGLES"
            | "ST_TRIANGULATEPOLYGON"
            | "ST_VORONOIPOLYGONS"
            | "ST_VORONOILINES"
            | "ST_CONCAVEHULL"
    ) {
        charge.add_non_spillable(n.saturating_mul(1024))?;
    }
    let mut other = None;
    let mut tolerance = 0.;
    let mut flag = 0;
    match op {
        "ST_SHAREDPATHS" => {
            let b = geom_value(&args[1], op)?;
            if g.srid != b.srid {
                return Err(srid_mismatch(op, g.srid, b.srid));
            }
            if [&g.geom, &b.geom]
                .iter()
                .any(|x| !matches!(x, Geom::LineString(_) | Geom::MultiLineString(_)))
            {
                return Err(argument(op, "expected two linear geometries"));
            }
            other = Some(b);
        }
        "ST_DELAUNAYTRIANGLES" => {
            tolerance = args.get(1).map(as_f64).transpose()?.unwrap_or(0.);
            if !tolerance.is_finite() {
                return Err(argument(op, "expected a finite tolerance"));
            }
            flag = integer(op, args.get(2), 0, 2)?;
            if flag == 2 {
                return Err(argument(
                    op,
                    "TIN output is unsupported; use 0 for polygons or 1 for edges",
                ));
            }
        }
        "ST_VORONOIPOLYGONS" | "ST_VORONOILINES" => {
            if matches!(args.get(1), Some(Value::Null)) {
                return Err(argument(op, "tolerance cannot be NULL"));
            }
            tolerance = parameter(op, args.get(1), 0., f64::MAX)?;
            flag = i32::from(op == "ST_VORONOILINES");
            if let Some(v) = args.get(2).filter(|v| !matches!(v, Value::Null)) {
                let b = geom_value(v, op)?;
                if b.srid != g.srid {
                    return Err(srid_mismatch(op, g.srid, b.srid));
                }
                other = Some(b);
            }
        }
        "ST_CONCAVEHULL" => {
            tolerance = parameter(op, args.get(1), 0., 1.)?;
            flag = integer(op, args.get(2), 0, 1)?;
        }
        "ST_MINIMUMBOUNDINGCIRCLE" => {
            flag = integer(op, args.get(1), 48, 262_144)?;
            if flag == 0 {
                return Err(argument(op, "expected a positive segment count"));
            }
            charge.add_non_spillable(flag as usize * 4 * 64)?;
            return circle::polygon(op, &g, n, flag as usize);
        }
        _ => {}
    }
    let _extra = other
        .as_ref()
        .map(|b| constructive::reserve(op, constructive::vertex_count(&b.geom)))
        .transpose()?;
    native::shape(op, &g, other.as_ref().map(|b| &b.geom), tolerance, flag)
}
