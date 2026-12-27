//! BOX2D interchange on the MySQL text protocol. Boxes have XY coordinates
//! and no SRID. Geometries retain their own SRID and storage axis order.
use super::*;
use Geom::*;
mod view;

type ResultOf<T> = Result<T, QueryError>;

pub(super) fn format_box(b: Mbr) -> Value {
    let mut s = String::with_capacity(96);
    for (prefix, n) in [
        ("BOX(", b.minx),
        (" ", b.miny),
        (",", b.maxx),
        (" ", b.maxy),
    ] {
        s.push_str(prefix);
        // BOX text is also the input to later spatial operations. Preserve
        // all 17 significant digits even just above the 1e-8 cutoff.
        planar::ewkt::number(&mut s, n, 24);
    }
    s.push(')');
    Value::String(s)
}

fn bad_box() -> QueryError {
    geo_err(
        crate::error::catalog::ER_WRONG_ARGUMENTS,
        "Expected a finite XY box of the form BOX(xmin ymin,xmax ymax)",
    )
}

pub(super) fn box_literal(v: &Value) -> ResultOf<Option<Mbr>> {
    coordinate_box(v, false)
}

pub(super) fn coordinate_box(v: &Value, allow_box3d: bool) -> ResultOf<Option<Mbr>> {
    parse_box(v, false, allow_box3d)
}
fn parse_box(v: &Value, directed: bool, allow_box3d: bool) -> ResultOf<Option<Mbr>> {
    let text = match v {
        Value::Bytes(b) => std::str::from_utf8(b).ok(),
        other => crate::types::value_str(other),
    };
    let Some(s) = text.map(str::trim) else {
        return Ok(None);
    };
    if !s.get(..3).is_some_and(|p| p.eq_ignore_ascii_case("BOX")) {
        return Ok(None);
    }
    let xyz = allow_box3d && s.get(..5).is_some_and(|p| p.eq_ignore_ascii_case("BOX3D"));
    let body = s[if xyz { 5 } else { 3 }..]
        .trim_start()
        .strip_prefix('(')
        .and_then(|s| s.strip_suffix(')'))
        .ok_or_else(bad_box)?;
    let (a, b) = body.split_once(',').ok_or_else(bad_box)?;
    let corner = |p: &str| -> ResultOf<(Coord, bool)> {
        let mut items = p.split_whitespace();
        let mut number = || {
            items
                .next()
                .and_then(|s| s.parse::<f64>().ok())
                .filter(|x| x.is_finite())
                .ok_or_else(bad_box)
        };
        let point = Coord {
            x: number()?,
            y: number()?,
        };
        let z = items.next();
        if z.is_some_and(|s| !xyz || !s.parse::<f64>().is_ok_and(f64::is_finite))
            || items.next().is_some()
        {
            return Err(bad_box());
        }
        Ok((point, z.is_some()))
    };
    let ((a, az), (b, bz)) = (corner(a)?, corner(b)?);
    if az != bz {
        return Err(bad_box());
    }
    // Text input normalizes reversed corners. A negative expansion can
    // produce directed corners for subsequent box arithmetic only.
    Ok(Some(if directed {
        Mbr {
            minx: a.x,
            miny: a.y,
            maxx: b.x,
            maxy: b.y,
        }
    } else {
        Mbr::of_coord(a).union(&Mbr::of_coord(b))
    }))
}

fn external(v: &Value, op: &str) -> ResultOf<Geometry> {
    let mut g = geom_value(v, op)?;
    planar::external_axes(&mut g)?;
    Ok(g)
}

fn bounds(v: &Value, op: &str) -> ResultOf<Option<Mbr>> {
    if let Some(b) = box_literal(v)? {
        return Ok(Some(b));
    }
    Ok(measures::shell_bounds(&external(v, op)?.geom))
}

pub(super) fn combine(args: &[Value], directed: bool) -> ResultOf<Value> {
    let _input = geometry_workspace(args, 5)?;
    let first = match &args[0] {
        Value::Null => None,
        v => match parse_box(v, directed, false)? {
            Some(b) => Some(b),
            None => measures::shell_bounds(&external(v, "ST_COMBINEBBOX")?.geom),
        },
    };
    let second = match &args[1] {
        Value::Null => None,
        v => bounds(v, "ST_COMBINEBBOX")?,
    };
    crate::engine::cancel::check_cancelled()?;
    // Only the incoming geometry uses the outward-rounded float envelope.
    // Applying this to the accumulator would change its exact coordinates.
    let Some(m) = second else {
        return Ok(first.map_or(Value::Null, format_box));
    };
    let incoming = Mbr {
        minx: measures::outward(m.minx, false),
        miny: measures::outward(m.miny, false),
        maxx: measures::outward(m.maxx, true),
        maxy: measures::outward(m.maxy, true),
    };
    Ok(format_box(first.map_or(incoming, |b| b.union(&incoming))))
}

pub(super) fn expand_box(args: &[Value], directed: bool) -> ResultOf<Option<Value>> {
    // BLOB and binary literals have geometry result metadata. Never
    // reinterpret a binary payload as a text box based on its contents.
    if !matches!(&args[0], Value::String(_) | Value::SmallString(_)) {
        return Ok(None);
    }
    let Some(b) = parse_box(&args[0], directed, false)? else {
        return Ok(None);
    };
    let dx = finite_option("ST_EXPAND", &args[1])?;
    let dy = args
        .get(2)
        .map(|v| finite_option("ST_EXPAND", v))
        .transpose()?
        .unwrap_or(dx);
    let (a, b) = expanded_corners(b, dx, dy)?;
    Ok(Some(format_box(Mbr {
        minx: a.x,
        miny: a.y,
        maxx: b.x,
        maxy: b.y,
    })))
}

pub(super) fn expanded_corners(m: Mbr, dx: f64, dy: f64) -> ResultOf<(Coord, Coord)> {
    let a = Coord {
        x: m.minx - dx,
        y: m.miny - dy,
    };
    let b = Coord {
        x: m.maxx + dx,
        y: m.maxy + dy,
    };
    if ![a.x, a.y, b.x, b.y].iter().all(|v| v.is_finite()) {
        return Err(geo_err(
            crate::error::catalog::ER_DATA_OUT_OF_RANGE,
            "ST_Expand result is out of range",
        ));
    }
    Ok((a, b))
}

fn from_points(args: &[Value], op: &str) -> ResultOf<Value> {
    let a = external(&args[0], op)?;
    let b = external(&args[1], op)?;
    if a.srid != b.srid {
        return Err(srid_mismatch(op, a.srid, b.srid));
    }
    let (Point(p), Point(q)) = (a.geom, b.geom) else {
        return Err(geo_err(
            crate::error::catalog::ER_WRONG_ARGUMENTS,
            "ST_MakeBox2D requires two points",
        ));
    };
    Ok(format_box(Mbr::of_coord(p).union(&Mbr::of_coord(q))))
}

fn empty_like(g: &Geom) -> Geom {
    match g {
        LineString(_) => LineString(Vec::new()),
        Polygon(_) => Polygon(Vec::new()),
        MultiPoint(_) => MultiPoint(Vec::new()),
        MultiLineString(_) => MultiLineString(Vec::new()),
        MultiPolygon(_) => MultiPolygon(Vec::new()),
        // The XY storage codec cannot represent POINT EMPTY.
        Point(_) | GeometryCollection(_) => GeometryCollection(Vec::new()),
    }
}

fn clip(g: Geom, b: Mbr) -> ResultOf<Option<Geom>> {
    let Some(m) = measures::shell_bounds(&g) else {
        return Ok(Some(g));
    };
    // Strict containment only. Boundary-only points and segments must be
    // processed by GEOS, which can discard them even on touching boxes.
    if m.minx > b.minx && m.maxx < b.maxx && m.miny > b.miny && m.maxy < b.maxy {
        return Ok(Some(g));
    }
    if !b.intersects(&m) {
        return Ok(Some(empty_like(&g)));
    }
    if b.minx == b.maxx || b.miny == b.maxy {
        return Ok(None);
    }
    native::clip_rect(&g, b)
}

pub(super) fn evaluate(op: &str, args: &[Value]) -> ResultOf<Value> {
    let _input = geometry_workspace(args, 5)?;
    match op {
        "ST_BOX2DFROMGEOHASH" => return geohash_geometry(op, args),
        "ST_MAKEBOX2D" => return from_points(args, op),
        "BOX2D" => return Ok(bounds(&args[0], op)?.map_or(Value::Null, format_box)),
        _ => {}
    }
    let mut g = external(&args[0], op)?;
    let Some(b) = bounds(&args[1], op)? else {
        return Ok(Value::Null);
    };
    let _work = constructive::reserve(op, constructive::vertex_count(&g.geom))?;
    if op == "ST_CLIPBYBOX2D" {
        let Some(result) = clip(g.geom, b)? else {
            return Ok(Value::Null);
        };
        g.geom = result;
    } else {
        let cartesian = match args.get(2).map(|v| integer_option(v, op)).transpose()? {
            None | Some(0) => false,
            Some(1) => true,
            _ => {
                return Err(geo_err(
                    crate::error::catalog::ER_WRONG_ARGUMENTS,
                    "ST_RemoveIrrelevantPointsForView expects a boolean (0 or 1)",
                ))
            }
        };
        view::reduce(&mut g.geom, b, cartesian)?;
    }
    crate::engine::cancel::check_cancelled()?;
    planar::external_axes(&mut g)?;
    geom_to_value(g)
}
