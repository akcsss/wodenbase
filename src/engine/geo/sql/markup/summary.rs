//! Summarize the actual XY value. A spatial index does not add a cached
//! bounding box to the geometry's WKB, so it cannot confer a B flag.
use super::*;

pub(super) fn summary(g: Geometry) -> ResultOf<Value> {
    let mut out = Output::new(0);
    describe(&mut out, g.geom, if g.srid == 0 { "[]" } else { "[S]" }, 0)?;
    out.finish()
}
fn describe(out: &mut Output, geom: Geom, flags: &str, depth: usize) -> ResultOf<()> {
    check_cancelled()?;
    if depth != 0 {
        out.push("\n")?;
        for _ in 0..depth {
            out.push("  ")?;
        }
    }
    out.push(match &geom {
        Point(_) => "Point",
        LineString(_) => "LineString",
        Polygon(_) => "Polygon",
        MultiPoint(_) => "MultiPoint",
        MultiLineString(_) => "MultiLineString",
        MultiPolygon(_) => "MultiPolygon",
        GeometryCollection(_) => "GeometryCollection",
    })?;
    out.push(flags)?;
    let count = |out: &mut Output, n: usize, unit: &str| {
        out.push(&format!(
            " with {n} {unit}{}{}",
            if n == 1 { "" } else { "s" },
            if n == 0 { "" } else { ":" }
        ))
    };
    match geom {
        Point(_) => (),
        LineString(points) => out.push(&format!(" with {} points", points.len()))?,
        Polygon(rings) => {
            count(out, rings.len(), "ring")?;
            for (i, ring) in rings.iter().enumerate() {
                if i % 256 == 0 {
                    check_cancelled()?;
                }
                out.push(&format!("\n   ring {i} has {} points", ring.len()))?;
            }
        }
        multi => {
            count(out, multi.num_geometries(), "element")?;
            for part in planar::parts(multi) {
                describe(out, part, flags, depth + 1)?;
            }
        }
    }
    Ok(())
}
