//! Planar circle operations. A disk enclosing every vertex also encloses
//! the straight edges, polygon interiors and collection components.
use super::*;

#[derive(Clone, Copy, Debug)]
struct Disk {
    center: Coord,
    r2: f64,
}

fn squared(a: Coord, b: Coord) -> f64 {
    let x = a.x - b.x;
    let y = a.y - b.y;
    x * x + y * y
}

impl Disk {
    fn diameter(a: Coord, b: Coord) -> Self {
        let center = Coord {
            x: a.x.midpoint(b.x),
            y: a.y.midpoint(b.y),
        };
        Self {
            center,
            r2: squared(center, a).max(squared(center, b)),
        }
    }

    fn contains(self, p: Coord) -> bool {
        squared(self.center, p) <= self.r2 * (1. + 16. * f64::EPSILON)
    }
}

// Given two boundary points, intersect the feasible intervals on the
// perpendicular bisector. The center closest to the midpoint has the
// smallest radius. A collinear interior point imposes no constraint.
fn through_pair(op: &str, a: Coord, b: Coord, prefix: &[Coord]) -> Result<Disk, QueryError> {
    let mut d = Disk::diameter(a, b);
    let nx = a.y - b.y;
    let ny = b.x - a.x;
    let mut lo = f64::NEG_INFINITY;
    let mut hi = f64::INFINITY;
    for (i, &p) in prefix.iter().enumerate() {
        if i % 4096 == 4095 {
            crate::engine::cancel::check_cancelled()?;
        }
        let x = p.x - a.x;
        let y = p.y - a.y;
        let dot = x * (p.x - b.x) + y * (p.y - b.y);
        let side = x * nx + y * ny;
        if side > 0. {
            lo = lo.max(dot / (2. * side));
        } else if side < 0. {
            hi = hi.min(dot / (2. * side));
        } else if dot > 16. * f64::EPSILON * d.r2 {
            return Err(invalid_gis_data(op));
        }
    }
    let t = 0f64.max(lo).min(hi);
    d.center.x = nx.mul_add(t, d.center.x);
    d.center.y = ny.mul_add(t, d.center.y);
    d.r2 = squared(d.center, a).max(squared(d.center, b));
    if !d.r2.is_finite() {
        return Err(invalid_gis_data(op));
    }
    Ok(d)
}

fn incremental(op: &str, points: &mut [Coord]) -> Result<Disk, QueryError> {
    if points.len() > 16 {
        use rand::{seq::SliceRandom, SeedableRng};
        // Reproducible order, independent of the connection's RAND stream.
        points.shuffle(&mut rand::rngs::StdRng::seed_from_u64(0x9134_76ab));
    }
    let mut work = (points.len() * 256).max(16384);
    let mut d = Disk::diameter(points[0], points[0]);
    for (i, &a) in points.iter().enumerate().skip(1) {
        if i % 4096 == 0 {
            crate::engine::cancel::check_cancelled()?;
        }
        if d.contains(a) {
            continue;
        }
        // An outside point is on the new boundary. Repeating this
        // argument for the prefix fixes a second boundary point.
        d = Disk::diameter(a, a);
        for (j, &b) in points[..i].iter().enumerate() {
            if j % 4096 == 0 {
                crate::engine::cancel::check_cancelled()?;
            }
            let outside = !d.contains(b);
            work = work
                .checked_sub(1 + if outside { j } else { 0 })
                .ok_or_else(|| {
                    geo_err(
                        crate::error::catalog::ER_DATA_OUT_OF_RANGE,
                        format!("{op} exceeds the circle search work limit"),
                    )
                })?;
            if outside {
                d = through_pair(op, a, b, &points[..j])?;
            }
        }
    }
    Ok(d)
}

fn minimum(op: &str, geom: &Geom, n: usize) -> Result<Option<(Coord, f64)>, QueryError> {
    if n == 0 {
        return Ok(None);
    }
    let mut points = smallvec::SmallVec::<[Coord; 16]>::with_capacity(n);
    geom.for_each_coord(&mut |p| points.push(p));
    let mut bounds = Mbr::of_coord(points[0]);
    for &p in &points[1..] {
        bounds.expand(p);
    }
    let origin = Coord {
        x: bounds.minx.midpoint(bounds.maxx),
        y: bounds.miny.midpoint(bounds.maxy),
    };
    let scale = (bounds.maxx - origin.x)
        .max(origin.x - bounds.minx)
        .max(bounds.maxy - origin.y)
        .max(origin.y - bounds.miny);
    if scale == 0. {
        return Ok(Some((origin, 0.)));
    }
    // Normalize before squaring. Large offsets and very small coordinates
    // must not overflow the bisector calculation or collapse to one point.
    for p in &mut points {
        p.x = (p.x - origin.x) / scale;
        p.y = (p.y - origin.y) / scale;
    }
    let mut end = points[0];
    let mut far = 0.;
    for &p in &points[1..] {
        let distance = squared(points[0], p);
        if distance > far {
            end = p;
            far = distance;
        }
    }
    // A containing diameter disk meets the pair's lower bound exactly.
    let pair = Disk::diameter(points[0], end);
    let d = if points.iter().all(|&p| pair.contains(p)) {
        pair
    } else {
        incremental(op, &mut points)?
    };
    let center = Coord {
        x: d.center.x.mul_add(scale, origin.x),
        y: d.center.y.mul_add(scale, origin.y),
    };
    let mut r2 = 0.0f64;
    let rounded = Coord {
        x: (center.x - origin.x) / scale,
        y: (center.y - origin.y) / scale,
    };
    for &p in &points {
        r2 = r2.max(squared(p, rounded));
    }
    let radius = r2.sqrt() * scale;
    if !radius.is_finite() || !center.x.is_finite() || !center.y.is_finite() {
        return Err(invalid_gis_data(op));
    }
    crate::engine::cancel::check_cancelled()?;
    Ok(Some((center, radius)))
}

pub(super) fn polygon(
    op: &str,
    a: &Geometry,
    count: usize,
    segments: usize,
) -> Result<Value, QueryError> {
    let Some((center, radius)) = minimum(op, &a.geom, count)? else {
        return geom_to_value(Geometry::new(a.srid, Geom::GeometryCollection(Vec::new())));
    };
    if radius == 0. {
        return geom_to_value(Geometry::new(a.srid, Geom::Point(center)));
    }
    let n = 4 * segments;
    let step = std::f64::consts::TAU / n as f64;
    // Circumscribe the disk. Rotate one quadrant exactly to avoid
    // accumulating angular error on very finely tessellated circles.
    let r = radius / (step * 0.5).cos();
    let mut ring = vec![center; n + 1];
    for i in 0..segments {
        if i % 1024 == 0 {
            crate::engine::cancel::check_cancelled()?;
        }
        let (sin, cos) = (i as f64 * step).sin_cos();
        let (x, y) = (r * sin, r * cos);
        for (q, (dx, dy)) in [(x, y), (y, -x), (-x, -y), (-y, x)].into_iter().enumerate() {
            let p = Coord {
                x: center.x + dx,
                y: center.y + dy,
            };
            if !p.x.is_finite() || !p.y.is_finite() {
                return Err(invalid_gis_data(op));
            }
            ring[q * segments + i] = p;
        }
    }
    ring[n] = ring[0];
    geom_to_value(Geometry::new(a.srid, Geom::Polygon(vec![ring])))
}

pub(crate) fn circle_record(op: &str, args: &[Value]) -> Result<Vec<Value>, QueryError> {
    let bounding = op == "ST_MINIMUMBOUNDINGRADIUS";
    if args.is_empty() || args.len() > if op == "ST_LARGESTEMPTYCIRCLE" { 3 } else { 1 } {
        return Err(invalid_gis_data(op));
    }
    if args.iter().any(|v| matches!(v, Value::Null)) {
        return Ok(vec![Value::Null; if bounding { 2 } else { 3 }]);
    }
    let a = geom_value(&args[0], op)?;
    require_planar(op, &a)?;
    let count = constructive::vertex_count(&a.geom);
    let _charge = constructive::reserve(op, count)?;
    let point = |p: Coord| geom_to_value(Geometry::new(a.srid, Geom::Point(p)));
    let empty = || geom_to_value(Geometry::new(a.srid, Geom::GeometryCollection(Vec::new())));
    if bounding {
        return match minimum(op, &a.geom, count)? {
            Some((c, r)) => Ok(vec![point(c)?, Value::Double(r)]),
            None => Ok(vec![empty()?, Value::Double(0.)]),
        };
    }
    let tolerance = args.get(1).map(as_f64).transpose()?.unwrap_or(0.);
    if !tolerance.is_finite() {
        return Err(invalid_gis_data(op));
    }
    let boundary = args.get(2).map(|v| geom_value(v, op)).transpose()?;
    let boundary = boundary.as_ref().filter(|g| !g.geom.is_empty());
    if let Some(b) = boundary {
        if b.srid != a.srid {
            return Err(srid_mismatch(op, a.srid, b.srid));
        }
    }
    let _extra = boundary
        .map(|b| constructive::reserve(op, constructive::vertex_count(&b.geom)))
        .transpose()?;
    if let Some(b) = boundary {
        if !matches!(b.geom, Geom::Polygon(_) | Geom::MultiPolygon(_))
            || !is_valid(&b.geom)
            || algo::area(&b.geom) <= 0.
        {
            return Err(geo_err(
                crate::error::catalog::ER_WRONG_ARGUMENTS,
                "ST_LargestEmptyCircle requires a valid polygonal boundary with positive area",
            ));
        }
    }
    let Some(m) = a.geom.mbr() else {
        return Ok(vec![empty()?, empty()?, Value::Double(0.)]);
    };
    let size = (m.maxx - m.minx).max(m.maxy - m.miny);
    let tolerance = if tolerance > 0. {
        tolerance
    } else {
        size / 1000.
    };
    if !size.is_finite() || !tolerance.is_finite() {
        return Err(invalid_gis_data(op));
    }
    let (center, nearest) = native::radius_line(op, &a.geom, boundary.map(|g| &g.geom), tolerance)?;
    let radius = (center.x - nearest.x).hypot(center.y - nearest.y);
    if !radius.is_finite() {
        return Err(invalid_gis_data(op));
    }
    Ok(vec![point(center)?, point(nearest)?, Value::Double(radius)])
}

#[cfg(test)]
mod tests {
    use super::*;
    use rand::{Rng, SeedableRng};

    // Exhaust all point pairs and non-collinear triples for small clouds.
    // This oracle never uses the incremental algorithm or its bisectors.
    fn reference(points: &[Coord]) -> f64 {
        let mut best = f64::INFINITY;
        let mut visit = |x: f64, y: f64| {
            let r = points
                .iter()
                .map(|p| (p.x - x).hypot(p.y - y))
                .fold(0., f64::max);
            best = best.min(r);
        };
        for (i, &a) in points.iter().enumerate() {
            for (j, &b) in points[..=i].iter().enumerate() {
                visit((a.x + b.x) * 0.5, (a.y + b.y) * 0.5);
                for &c in &points[..j] {
                    let det = 2. * (a.x * (b.y - c.y) + b.x * (c.y - a.y) + c.x * (a.y - b.y));
                    if det == 0. {
                        continue;
                    }
                    let norm = |p: Coord| p.x * p.x + p.y * p.y;
                    visit(
                        (norm(a) * (b.y - c.y) + norm(b) * (c.y - a.y) + norm(c) * (a.y - b.y))
                            / det,
                        (norm(a) * (c.x - b.x) + norm(b) * (a.x - c.x) + norm(c) * (b.x - a.x))
                            / det,
                    );
                }
            }
        }
        best
    }

    #[test]
    fn minimum_matches_exhaustive_support_circles() {
        let mut rng = rand::rngs::StdRng::seed_from_u64(913);
        for n in 1..=20 {
            for _ in 0..15 {
                let points: Vec<_> = (0..n)
                    .map(|_| Coord {
                        x: rng.gen_range(-10..=10) as f64,
                        y: rng.gen_range(-10..=10) as f64,
                    })
                    .collect();
                let expected = reference(&points);
                let (c, r) = minimum(
                    "ST_MinimumBoundingRadius",
                    &Geom::MultiPoint(points.clone()),
                    n,
                )
                .unwrap()
                .unwrap();
                assert!(
                    (r - expected).abs() < 1e-11,
                    "{points:?}: {r} vs {expected}"
                );
                assert!(points
                    .iter()
                    .all(|p| (c.x - p.x).hypot(c.y - p.y) <= r + 1e-12));
            }
        }
    }

    #[test]
    fn minimum_handles_extreme_scales_and_collinear_points() {
        for scale in [1e-260, 1., 1e260] {
            let mut points = vec![
                Coord { x: 0., y: 0. },
                Coord {
                    x: 4. * scale,
                    y: 0.,
                },
                Coord {
                    x: 2. * scale,
                    y: 4. * scale,
                },
            ];
            for _ in 0..3 {
                let (c, r) = minimum(
                    "ST_MinimumBoundingRadius",
                    &Geom::MultiPoint(points.clone()),
                    3,
                )
                .unwrap()
                .unwrap();
                assert!((c.x / scale - 2.).abs() < 1e-12 && (c.y / scale - 1.5).abs() < 1e-12);
                assert!((r / scale - 2.5).abs() < 1e-12);
                points.rotate_left(1);
            }
        }
        let line = Geom::LineString(
            (0..10001)
                .map(|i| Coord {
                    x: 1e14 + (i * 7919 % 10001) as f64,
                    y: 5.,
                })
                .collect(),
        );
        let (c, r) = minimum("ST_MinimumBoundingRadius", &line, 10001)
            .unwrap()
            .unwrap();
        assert_eq!((c.x, c.y, r), (1e14 + 5000., 5., 5000.));
    }
}
