//! Planar XY boundary construction and wrapping. Operate on external axes
//! even when a geographic SRS stores latitude first.
use super::*;
use crate::engine::cancel::check_cancelled;
use Geom::*;

type ResultOf<T> = Result<T, QueryError>;

fn bad(msg: &str) -> QueryError {
    geo_err(crate::error::catalog::ER_WRONG_ARGUMENTS, msg.to_owned())
}

fn boundaries(name: &str, args: &[Value]) -> ResultOf<Geometry> {
    let text = match &args[0] {
        Value::Bytes(b) => std::str::from_utf8(b).ok(),
        other => crate::types::value_str(other),
    }
    .ok_or_else(|| invalid_gis_data(name))?
    .trim();
    // The explicit SRID replaces an EWKT prefix, including a zero SRID.
    let body = if let Some((prefix, body)) = text.split_once(';') {
        let (k, v) = prefix
            .split_once('=')
            .ok_or_else(|| invalid_gis_data(name))?;
        if !k.trim().eq_ignore_ascii_case("SRID") || v.trim().parse::<i32>().is_err() {
            return Err(invalid_gis_data(name));
        }
        crate::engine::api::push_statement_warning(
            crate::error::ConditionLevel::Warning,
            crate::error::catalog::ER_WRONG_ARGUMENTS,
            format!("{name} received EWKT. The explicit SRID replaces the input SRID."),
        );
        body.trim()
    } else {
        text
    };
    let srid = integer_option(&args[1], name)?.max(0) as u32;
    let mut g = Geometry::new(srid, parse_wkt(body)?);
    if !matches!(g.geom, MultiLineString(_)) {
        return Err(bad("Boundary input must be a MULTILINESTRING"));
    }
    planar::external_axes(&mut g)?;
    validate_geometry_srs(&g, name)?;
    Ok(g)
}

pub(super) fn evaluate(op: &str, args: &[Value]) -> ResultOf<Value> {
    let _input = geometry_workspace(args, 6)?;
    let mut g = if matches!(op, "ST_BDPOLYFROMTEXT" | "ST_BDMPOLYFROMTEXT") {
        boundaries(op, args)?
    } else {
        geom_value(&args[0], op)?
    };
    let _workspace = constructive::reserve(op, constructive::vertex_count(&g.geom))?;
    planar::external_axes(&mut g)?;
    if op == "ST_WRAPX" {
        let cut = finite_option(op, &args[1])?;
        let shift = finite_option(op, &args[2])?;
        if shift != 0. {
            g.geom = wrap(g.geom, cut, shift)?;
        }
    } else {
        g.geom = if g.geom.is_empty() {
            Polygon(Vec::new())
        } else {
            let area = native::build_area(&g.geom)?;
            if area.is_empty() {
                // Nonempty linework with no faces is distinct from empty input.
                return Ok(Value::Null);
            }
            area
        };
        if op == "ST_BDPOLYFROMTEXT" && !matches!(g.geom, Polygon(_)) {
            return Err(bad("Multiple polygons require ST_BdMPolyFromText"));
        }
        if op == "ST_BDMPOLYFROMTEXT" {
            g.geom = planar::collection("ST_MULTI", g.geom, None)?;
        }
    }
    check_cancelled()?;
    constructive::check_vertices(op, constructive::vertex_count(&g.geom))?;
    planar::external_axes(&mut g)?;
    geom_to_value(g)
}

fn shift_x(p: &mut Coord, dx: f64) -> ResultOf<()> {
    p.x += dx;
    if p.x.is_finite() {
        Ok(())
    } else {
        Err(geo_err(
            crate::error::catalog::ER_DATA_OUT_OF_RANGE,
            "ST_WrapX coordinate overflow",
        ))
    }
}

fn point(p: &mut Coord, cut: f64, dx: f64) -> ResultOf<()> {
    if (dx > 0. && p.x < cut) || (dx < 0. && p.x > cut) {
        shift_x(p, dx)?;
    }
    Ok(())
}

// A component exactly on the cut shifts with either sign. A point on the
// cut stays fixed. The split is performed only once for each primitive.
fn side(b: Mbr, cut: f64, dx: f64) -> Option<bool> {
    if (dx > 0. && b.maxx <= cut) || (dx < 0. && b.minx >= cut) {
        Some(true)
    } else if b.minx >= cut || b.maxx <= cut {
        Some(false)
    } else {
        None
    }
}

fn translate(g: &mut Geom, dx: f64) -> ResultOf<()> {
    let mut status = Ok(());
    g.for_each_coord_mut(&mut |p| {
        if status.is_ok() {
            status = shift_x(p, dx);
        }
    });
    status
}

// A self-crossing line can visit the same point on the blade twice.
// GEOS may split only the first visit. Finish any residual straddling
// component in one bounded pass, without re-submitting it recursively.
fn finish_line(line: &[Coord], cut: f64, dx: f64) -> ResultOf<Geom> {
    let _space = constructive::reserve("ST_WRAPX", line.len().saturating_mul(3))?;
    let mut pieces = Vec::new();
    let mut current = Vec::new();
    let mut shifted = None;
    let mut append = |mut a: Coord, mut b: Coord, move_it: bool| -> ResultOf<()> {
        if move_it {
            shift_x(&mut a, dx)?;
            shift_x(&mut b, dx)?;
        }
        if shifted != Some(move_it) {
            if !current.is_empty() {
                pieces.push(std::mem::take(&mut current));
            }
            current.push(a);
            shifted = Some(move_it);
        }
        current.push(b);
        Ok(())
    };
    for (i, p) in line.windows(2).enumerate() {
        if i % 2048 == 0 {
            check_cancelled()?;
        }
        let (a, b) = (p[0], p[1]);
        if a == b {
            continue;
        }
        let left = if a.x == cut { b.x < cut } else { a.x < cut };
        let moved = left == (dx > 0.);
        if a.x != cut && b.x != cut && (a.x < cut) != (b.x < cut) {
            let scale = a.x.abs().max(b.x.abs()).max(cut.abs());
            let t = (cut / scale - a.x / scale) / (b.x / scale - a.x / scale);
            let y = a.y * (1. - t) + b.y * t;
            if !y.is_finite() {
                return Err(invalid_gis_data("ST_WRAPX"));
            }
            let pivot = Coord { x: cut, y };
            append(a, pivot, moved)?;
            append(pivot, b, !moved)?;
        } else {
            append(a, b, moved)?;
        }
    }
    if !current.is_empty() {
        pieces.push(current);
    }
    native::operate("ST_UNARYUNION", &MultiLineString(pieces), None)
}

fn primitive(mut g: Geom, cut: f64, dx: f64) -> ResultOf<Geom> {
    let Some(b) = measures::shell_bounds(&g) else {
        return Ok(g);
    };
    if let Some(move_it) = side(b, cut, dx) {
        if move_it {
            translate(&mut g, dx)?;
        }
        return Ok(g);
    }
    let bottom = (b.miny - 1.).min(b.miny.next_down());
    let top = (b.maxy + 1.).max(b.maxy.next_up());
    if !bottom.is_finite() || !top.is_finite() {
        return Err(invalid_gis_data("ST_WrapX"));
    }
    let blade = LineString(vec![Coord { x: cut, y: bottom }, Coord { x: cut, y: top }]);
    if let LineString(ref line) = g {
        if line
            .windows(2)
            .any(|p| p[0].x == cut && p[1].x == cut && p[0].y != p[1].y)
        {
            return Err(bad("ST_WrapX cut overlaps a segment of a crossing line"));
        }
    }
    let split = native::split_at_cut(&g, &blade)?;
    let _pieces = constructive::reserve("ST_WRAPX", constructive::vertex_count(&split))?;
    let mut parts = planar::parts(split);
    for part in &mut parts {
        check_cancelled()?;
        if let Some(bounds) = measures::shell_bounds(part) {
            match side(bounds, cut, dx) {
                Some(true) => translate(part, dx)?,
                Some(false) => {}
                None => match part {
                    LineString(line) => *part = finish_line(line, cut, dx)?,
                    _ => return Err(bad("ST_WrapX could not split the geometry at the cut")),
                },
            }
        }
    }
    native::operate("ST_UNARYUNION", &GeometryCollection(parts), None)
}

fn wrap(g: Geom, cut: f64, dx: f64) -> ResultOf<Geom> {
    check_cancelled()?;
    Ok(match g {
        Point(mut p) => {
            point(&mut p, cut, dx)?;
            Point(p)
        }
        MultiPoint(mut ps) => {
            for (i, p) in ps.iter_mut().enumerate() {
                if i % 2048 == 0 {
                    check_cancelled()?;
                }
                point(p, cut, dx)?;
            }
            MultiPoint(ps)
        }
        LineString(_) | Polygon(_) => primitive(g, cut, dx)?,
        GeometryCollection(parts) => GeometryCollection(
            parts
                .into_iter()
                .map(|p| wrap(p, cut, dx))
                .collect::<ResultOf<_>>()?,
        ),
        MultiLineString(_) | MultiPolygon(_) => {
            // Keep individual members in order. If a member split into a
            // multi-geometry, a collection is needed to preserve nesting.
            let lines = matches!(g, MultiLineString(_));
            let parts = planar::parts(g)
                .into_iter()
                .map(|p| {
                    check_cancelled()?;
                    primitive(p, cut, dx)
                })
                .collect::<ResultOf<Vec<_>>>()?;
            if lines && parts.iter().all(|p| matches!(p, LineString(_))) {
                MultiLineString(
                    parts
                        .into_iter()
                        .map(|p| match p {
                            LineString(v) => v,
                            _ => unreachable!(),
                        })
                        .collect(),
                )
            } else if !lines && parts.iter().all(|p| matches!(p, Polygon(_))) {
                MultiPolygon(
                    parts
                        .into_iter()
                        .map(|p| match p {
                            Polygon(v) => v,
                            _ => unreachable!(),
                        })
                        .collect(),
                )
            } else {
                GeometryCollection(parts)
            }
        }
    })
}
