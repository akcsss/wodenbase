//! The explicit PostGIS spheroid overloads use external lon/lat in degrees.
//! The SRID identifies the stored axes, not a projection to be performed.
use super::*;

fn invalid() -> QueryError {
    geo_err(crate::error::catalog::ER_WRONG_ARGUMENTS,
        "Expected SPHEROID[\"name\", semi-major axis in metres, inverse flattening] with positive finite axis and inverse flattening greater than one")
}

fn quoted(s: &str) -> Option<(&str, &str)> {
    let (name, rest) = s.trim_start().strip_prefix('"')?.split_once('"')?;
    (!name.trim().is_empty() && !name.chars().any(char::is_control))
        .then_some((name, rest.trim_start()))
}

// A WKT1 AUTHORITY is descriptive. The supplied axes determine the model.
fn authority(s: &str) -> bool {
    let Some(body) = s
        .trim()
        .strip_prefix("AUTHORITY[")
        .and_then(|s| s.strip_suffix(']'))
    else {
        return false;
    };
    let Some((_, rest)) = quoted(body) else {
        return false;
    };
    rest.strip_prefix(',')
        .and_then(quoted)
        .is_some_and(|(_, tail)| tail.is_empty())
}

fn parse(value: &Value) -> Result<Geodesic, QueryError> {
    let s = match value {
        Value::Bytes(bytes) => std::str::from_utf8(bytes).ok(),
        _ => crate::types::value_str(value),
    }
    .ok_or_else(invalid)?;
    let s = s
        .trim()
        .strip_prefix("SPHEROID")
        .ok_or_else(invalid)?
        .trim();
    let body = s
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .or_else(|| s.strip_prefix('(').and_then(|s| s.strip_suffix(')')))
        .ok_or_else(invalid)?;
    let (_, tail) = quoted(body).ok_or_else(invalid)?;
    let mut numbers = tail.strip_prefix(',').ok_or_else(invalid)?.splitn(3, ',');
    let mut next = || {
        numbers
            .next()
            .and_then(|s| s.trim().parse::<f64>().ok())
            .filter(|x| x.is_finite())
            .ok_or_else(invalid)
    };
    let axis = next()?;
    let inv = next()?;
    if axis <= 0. || inv <= 1. || numbers.next().is_some_and(|a| !authority(a)) {
        return Err(invalid());
    }
    let minor = axis * (1. - 1. / inv);
    if !minor.is_normal() || !(axis * axis).is_finite() {
        return Err(invalid());
    }
    Ok(Geodesic::new(axis, 1. / inv))
}

fn operand(v: &Value, op: &str) -> Result<Geometry, QueryError> {
    let mut g = geom_value(v, op)?;
    if !crate::engine::geo::internal_axis_swap(g.srid)? {
        g.geom
            .for_each_coord_mut(&mut |c| std::mem::swap(&mut c.x, &mut c.y));
    }
    let original = g.srid;
    g.srid = 4326;
    validate_geometry_srs(&g, op)?;
    g.srid = original;
    Ok(g)
}

pub(super) fn evaluate(op: &str, values: &[Value]) -> Result<Value, QueryError> {
    let (model, args) = values.split_last().ok_or_else(invalid)?;
    let _workspace = geometry_workspace(args, 5)?;
    let geod = parse(model)?;
    let a = operand(&args[0], op)?;
    let metres = if op == "ST_DISTANCESPHEROID" {
        let b = operand(&args[1], op)?;
        if a.srid != b.srid {
            return Err(srid_mismatch(op, a.srid, b.srid));
        }
        if matches!(a.geom, Geom::GeometryCollection(_))
            || matches!(b.geom, Geom::GeometryCollection(_))
        {
            return Err(geo_err(crate::error::catalog::ER_WRONG_ARGUMENTS,
                "ST_DistanceSpheroid with an explicit spheroid requires point, line or polygon inputs or their multi types"));
        }
        if a.geom.is_empty() || b.geom.is_empty() {
            return Ok(Value::Double(-1.));
        }
        geography::on_spheroid(&a.geom, &b.geom, &geod)?
    } else {
        length(&a.geom, &geod, op == "ST_LENGTHSPHEROID")?
    };
    if !metres.is_finite() || metres < 0. {
        return Err(geo_err(
            crate::error::catalog::ER_DATA_OUT_OF_RANGE,
            format!("{op} measurement is out of range"),
        ));
    }
    Ok(Value::Double(metres))
}
