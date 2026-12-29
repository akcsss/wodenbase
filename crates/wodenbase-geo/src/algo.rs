//! Geometric algorithms: area, length (planar + geographic), distance (planar + spherical),
//! centroid, envelope, convex hull, plus the point-in-polygon and
//! segment-intersection primitives shared with the topological-relation
//! engine in [`super::relate`].
//!
//! Incidence and hull predicates use adaptive robust orientation so translating
//! or scaling coordinates cannot change their topology.

use super::types::*;
use geo::kernels::{Kernel, Orientation, RobustKernel};
mod line_probe;
pub use line_probe::LineProbe;

// ---------------------------------------------------------------------------
// Low-level primitives
// ---------------------------------------------------------------------------

/// Where a point sits relative to a polygon-with-holes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Containment {
    Inside,
    Boundary,
    Outside,
}

/// Planar distance between two points in the same coordinate system.
#[inline]
pub fn coord_dist(a: Coord, b: Coord) -> f64 {
    (a.x - b.x).hypot(a.y - b.y)
}

#[inline]
fn orientation(a: Coord, b: Coord, c: Coord) -> Orientation {
    RobustKernel::orient2d(
        geo::Coord { x: a.x, y: a.y },
        geo::Coord { x: b.x, y: b.y },
        geo::Coord { x: c.x, y: c.y },
    )
}

/// True when `p` lies on the closed segment `a`–`b`.
pub fn on_segment(p: Coord, a: Coord, b: Coord) -> bool {
    p.x >= a.x.min(b.x)
        && p.x <= a.x.max(b.x)
        && p.y >= a.y.min(b.y)
        && p.y <= a.y.max(b.y)
        && orientation(a, b, p) == Orientation::Collinear
}

/// Proper or improper intersection test for two closed segments.
pub fn segments_intersect(a: Coord, b: Coord, c: Coord, d: Coord) -> bool {
    let ab_c = orientation(a, b, c);
    let ab_d = orientation(a, b, d);
    let cd_a = orientation(c, d, a);
    let cd_b = orientation(c, d, b);
    (ab_c != Orientation::Collinear
        && ab_d != Orientation::Collinear
        && ab_c != ab_d
        && cd_a != Orientation::Collinear
        && cd_b != Orientation::Collinear
        && cd_a != cd_b)
        || on_segment(a, c, d)
        || on_segment(b, c, d)
        || on_segment(c, a, b)
        || on_segment(d, a, b)
}

/// Directed crossings on half-open segments. At a vertex only the outgoing
/// segment contributes. For balanced counts use the first crossing along B,
/// including the order of multiple intersections on a single segment.
pub fn line_crossing_direction_checked<E>(
    a: &[Coord],
    b: &[Coord],
    mut check: impl FnMut() -> Result<(), E>,
) -> Result<i64, E> {
    use Orientation::*;
    let mut first = 0;
    let mut balance = 0_i64;
    let mut count = 0_u64;
    for pair in b.windows(2) {
        check()?;
        let (c, d) = (pair[0], pair[1]);
        if c == d {
            continue;
        }
        let bounds = Mbr::of_coord(c).union(&Mbr::of_coord(d));
        let mut earliest = f64::INFINITY;
        let mut direction = 0;
        for (i, edge) in a.windows(2).enumerate() {
            if i % 4096 == 0 && i != 0 {
                check()?;
            }
            let (p, q) = (edge[0], edge[1]);
            if p == q || !bounds.intersects(&Mbr::of_coord(p).union(&Mbr::of_coord(q))) {
                continue;
            }
            let end = orientation(p, q, d);
            let start = orientation(p, q, c);
            if end == Collinear || start == end {
                continue;
            }
            let other_end = orientation(c, d, q);
            if other_end == Collinear || orientation(c, d, p) == other_end {
                continue;
            }
            let side = if end == Clockwise { 1 } else { -1 };
            balance += side;
            count += 1;
            if first == 0 && earliest != 0.0 {
                let t = if start == Collinear {
                    0.0
                } else {
                    // A shared power-of-two scale avoids overflow without
                    // perturbing ties between coincident crossings.
                    let extent = [p, q, c, d]
                        .iter()
                        .fold(f64::MIN_POSITIVE, |m, r| m.max(r.x.abs()).max(r.y.abs()));
                    let scale = f64::from_bits(extent.to_bits() & (0x7ff_u64 << 52));
                    let dx = q.x / scale - p.x / scale;
                    let dy = q.y / scale - p.y / scale;
                    let distance = |r: Coord| {
                        (dx * (r.y / scale - p.y / scale) - dy * (r.x / scale - p.x / scale)).abs()
                    };
                    let x = distance(c);
                    let y = distance(d);
                    x / (x + y)
                };
                if direction == 0 || t < earliest {
                    earliest = t;
                    direction = side;
                }
            }
        }
        if first == 0 {
            first = direction;
        }
    }
    Ok(match (count, balance) {
        (0, _) => 0,
        (1, _) => first,
        (_, 0) => 3 * first,
        (_, 1 | -1) => 2 * balance,
        _ => 0,
    })
}

pub fn point_in_polygon(point: Coord, rings: &[Vec<Coord>]) -> Containment {
    let Some(exterior) = rings.first() else {
        return Containment::Outside;
    };
    let position = ring_point_position(exterior, point);
    if position != Containment::Inside {
        return position;
    }
    for hole in &rings[1..] {
        match ring_point_position(hole, point) {
            Containment::Inside => return Containment::Outside,
            Containment::Boundary => return Containment::Boundary,
            Containment::Outside => {}
        }
    }
    Containment::Inside
}

/// Robust winding-number classification without ray-intersection division.
/// Half-open crossings count shared vertices once; collinear edges retain
/// exact boundary semantics at every coordinate scale and ring orientation.
fn ring_point_position(ring: &[Coord], point: Coord) -> Containment {
    let mut winding = 0i64;
    for (&a, &b) in ring
        .iter()
        .zip(ring.iter().cycle().skip(1))
        .take(ring.len())
    {
        if a.y <= point.y {
            if b.y >= point.y {
                let orientation = orientation(a, b, point);
                if orientation == Orientation::CounterClockwise && b.y != point.y {
                    winding += 1;
                } else if orientation == Orientation::Collinear
                    && point.x >= a.x.min(b.x)
                    && point.x <= a.x.max(b.x)
                {
                    return Containment::Boundary;
                }
            }
        } else if b.y <= point.y {
            let orientation = orientation(a, b, point);
            if orientation == Orientation::Clockwise {
                winding -= 1;
            } else if orientation == Orientation::Collinear
                && point.x >= a.x.min(b.x)
                && point.x <= a.x.max(b.x)
            {
                return Containment::Boundary;
            }
        }
    }
    if winding == 0 {
        Containment::Outside
    } else {
        Containment::Inside
    }
}

// ---------------------------------------------------------------------------
// Area / length
// ---------------------------------------------------------------------------

fn ring_signed_area(ring: &[Coord]) -> f64 {
    let n = ring.len();
    if n < 3 {
        return 0.0;
    }
    let mut sum = 0.0;
    let mut j = n - 1;
    for i in 0..n {
        sum += (ring[j].x - ring[0].x) * (ring[i].y - ring[0].y)
            - (ring[i].x - ring[0].x) * (ring[j].y - ring[0].y);
        j = i;
    }
    sum / 2.0
}

/// Exterior orientation in external XY. Match the nonnegative signed-area
/// convention for degenerate rings. Independent power-of-two axis scales
/// avoid overflow and underflow for very large or very small coordinates.
pub fn ring_is_ccw(ring: &[Coord]) -> bool {
    let Some(&origin) = ring.first() else {
        return true;
    };
    let (mut sx, mut sy) = (f64::MIN_POSITIVE, f64::MIN_POSITIVE);
    for p in ring {
        sx = sx.max(p.x.abs());
        sy = sy.max(p.y.abs());
    }
    let power = |n: f64| f64::from_bits(n.to_bits() & (0x7ff_u64 << 52));
    let (sx, sy) = (power(sx), power(sy));
    let (ox, oy) = (origin.x / sx, origin.y / sy);
    let (mut x, mut y) = (0.0, 0.0);
    let (mut sum, mut error) = (0.0, 0.0);
    for p in &ring[1..] {
        let (u, v) = (p.x / sx - ox, p.y / sy - oy);
        let term = (x * v - y * u) - error;
        let next = sum + term;
        error = (next - sum) - term;
        sum = next;
        (x, y) = (u, v);
    }
    sum >= 0.
}

fn polygon_area(rings: &[Vec<Coord>], clamp: bool) -> f64 {
    if rings.is_empty() {
        return 0.0;
    }
    let mut a = ring_signed_area(&rings[0]).abs();
    for hole in &rings[1..] {
        a -= ring_signed_area(hole).abs();
    }
    if clamp && a.is_finite() {
        a.max(0.0)
    } else {
        a
    }
}

/// MySQL `ST_Area`: total surface area (0 for non-areal geometry).
pub fn area(geom: &Geom) -> f64 {
    area_components(geom, true)
}

/// Sum the unsigned shell areas less the unsigned interior ring areas.
/// Preserve a negative difference for invalid polygons with oversized holes.
pub fn area_2d(geom: &Geom) -> f64 {
    area_components(geom, false)
}

fn area_components(geom: &Geom, clamp: bool) -> f64 {
    match geom {
        Geom::Polygon(rings) => polygon_area(rings, clamp),
        Geom::MultiPolygon(ps) => ps
            .iter()
            .map(|p| polygon_area(p, clamp))
            .fold(0.0, |a, b| a + b),
        Geom::GeometryCollection(gs) => gs
            .iter()
            .map(|g| area_components(g, clamp))
            .fold(0.0, |a, b| a + b),
        _ => 0.0,
    }
}

fn line_length(cs: &[Coord]) -> f64 {
    cs.windows(2).map(|w| coord_dist(w[0], w[1])).sum()
}

/// Total length of all linear components (used by `ST_Length`; the expr layer
/// applies MySQL's NULL-for-non-line rule).
pub fn length(geom: &Geom) -> f64 {
    match geom {
        Geom::LineString(cs) => line_length(cs),
        Geom::MultiLineString(ls) => ls.iter().map(|l| line_length(l)).fold(0.0, |a, b| a + b),
        Geom::GeometryCollection(gs) => gs.iter().map(length).fold(0.0, |a, b| a + b),
        _ => 0.0,
    }
}

/// MySQL-compatible geographic line length in metres. Coordinates follow the
/// SRS axes. Each component starts a new path, even if two endpoints coincide.
pub fn geographic_length_checked<E>(
    geom: &Geom,
    srs: &super::srs::SrsDefinition,
    mut check: impl FnMut() -> Result<(), E>,
) -> Result<Option<f64>, E> {
    let (Some(unit), Some(model)) = (srs.angular_unit, srs.spheroid) else {
        return Ok(None);
    };
    let lines = match geom {
        Geom::LineString(line) => std::slice::from_ref(line),
        Geom::MultiLineString(lines) => lines.as_slice(),
        _ => return Ok(None),
    };
    let radians = |p: &Coord| {
        let (lat, lon) = match srs.axis_order {
            super::srs::AxisOrder::LatLong => (p.x, p.y),
            _ => (p.y, p.x),
        };
        (lat * unit.radians_per_unit, lon * unit.radians_per_unit)
    };
    let mut total = 0.0;
    let mut segments = 0usize;
    for line in lines {
        let mut points = line.iter().map(radians);
        let Some(mut prev) = points.next() else {
            continue;
        };
        let mut length = 0.0;
        for next in points {
            if segments % 256 == 0 {
                check()?;
            }
            segments += 1;
            length += andoyer_distance(prev, next, model);
            prev = next;
        }
        total += length;
    }
    Ok(Some(total))
}

// On macOS LLVM can lower sin_cos to either two scalar calls or a paired
// call depending on optimization. A one-ulp change near +/-1 can switch
// the singular branch in Andoyer. Use the paired operation MySQL uses.
#[cfg(target_os = "macos")]
fn latitude_sin_cos(lat: f64) -> (f64, f64) {
    #[repr(C)]
    struct SinCos {
        sin: f64,
        cos: f64,
    }
    // SAFETY: Darwin math.h declares this as returning two doubles in
    // sine, cosine order. It accepts every double and takes no pointers.
    unsafe extern "C" {
        safe fn __sincos_stret(x: f64) -> SinCos;
    }
    let pair = __sincos_stret(lat);
    (pair.sin, pair.cos)
}

#[cfg(not(target_os = "macos"))]
fn latitude_sin_cos(lat: f64) -> (f64, f64) {
    lat.sin_cos()
}

// First-order Andoyer approximation. ST_LengthSpheroid uses a different,
// higher-order geodesic calculation and gives observably different lengths.
fn andoyer_distance(
    (lat1, lon1): (f64, f64),
    (lat2, lon2): (f64, f64),
    model: super::srs::Spheroid,
) -> f64 {
    let a = model.semi_major_metres;
    let f = model.flattening;
    if lon1 == lon2 {
        // The meridian arc avoids losing short segments to acos(1).
        let arc = |lat: f64| a * ((1.0 - f / 2.0) * lat - 0.75 * f * (2.0 * lat).sin());
        return (arc(lat2) - arc(lat1)).abs();
    }
    let (s1, c1) = latitude_sin_cos(lat1);
    let (s2, c2) = latitude_sin_cos(lat2);
    let cos_d = s1
        .mul_add(s2, c1 * c2 * (lon2 - lon1).cos())
        .clamp(-1.0, 1.0);
    let d = cos_d.acos();
    // At coincident and antipodal points the corresponding quotient is singular.
    let ratio = |s: f64, denominator: f64| {
        if denominator <= f64::EPSILON {
            0.0
        } else {
            s * s / denominator
        }
    };
    let sum = ratio(s1 + s2, 1.0 + cos_d);
    let diff = ratio(s1 - s2, 1.0 - cos_d);
    let correction = (sum + diff) * d - 3.0 * (sum - diff) * d.sin();
    a * (d - f * correction / 4.0)
}

// ---------------------------------------------------------------------------
// Distance (planar + spherical)
// ---------------------------------------------------------------------------

enum Prim {
    P(Coord),
    S(Coord, Coord),
}

use std::ops::ControlFlow;

/// Visit in boundary order. Polygon rings include their closing edge even
/// when supplied without a repeated first coordinate.
fn visit_prims<B>(geom: &Geom, emit: &mut impl FnMut(Prim) -> ControlFlow<B>) -> ControlFlow<B> {
    match geom {
        Geom::Point(c) => emit(Prim::P(*c)),
        Geom::MultiPoint(ps) => ps.iter().try_for_each(|c| emit(Prim::P(*c))),
        Geom::LineString(cs) => visit_line(cs, false, emit),
        Geom::MultiLineString(ls) => ls.iter().try_for_each(|l| visit_line(l, false, emit)),
        Geom::Polygon(rings) => rings.iter().try_for_each(|r| visit_line(r, true, emit)),
        Geom::MultiPolygon(ps) => ps
            .iter()
            .flatten()
            .try_for_each(|r| visit_line(r, true, emit)),
        Geom::GeometryCollection(gs) => gs.iter().try_for_each(|g| visit_prims(g, emit)),
    }
}

fn visit_line<B>(
    cs: &[Coord],
    close: bool,
    emit: &mut impl FnMut(Prim) -> ControlFlow<B>,
) -> ControlFlow<B> {
    if let [p] = cs {
        return emit(Prim::P(*p));
    }
    for w in cs.windows(2) {
        emit(Prim::S(w[0], w[1]))?;
    }
    if close && !cs.is_empty() {
        emit(Prim::S(cs[cs.len() - 1], cs[0]))?;
    }
    ControlFlow::Continue(())
}

/// Euclidean distance to a closed segment, including a zero-length edge.
pub fn point_seg_dist(p: Coord, a: Coord, b: Coord) -> f64 {
    let length = coord_dist(a, b);
    if length == 0.0 {
        return coord_dist(p, a);
    }
    if !length.is_finite() {
        let scale =
            p.x.abs()
                .max(p.y.abs())
                .max(a.x.abs())
                .max(a.y.abs())
                .max(b.x.abs())
                .max(b.y.abs());
        let normalized = |c: Coord| Coord {
            x: c.x / scale,
            y: c.y / scale,
        };
        return point_seg_dist(normalized(p), normalized(a), normalized(b)) * scale;
    }
    // Keep orientation products in range before testing incidence.
    // Scale differences by a power of two to preserve collinearity.
    if !(1e-140..=1e140).contains(&length) {
        let span = length.max((p.x - a.x).abs()).max((p.y - a.y).abs());
        if span.is_finite() && !(1e-140..=1e140).contains(&span) {
            let scale = 2.0_f64.powi(span.log2().floor().clamp(-1022., 1023.) as i32);
            let local = |c: Coord| Coord {
                x: (c.x - a.x) / scale,
                y: (c.y - a.y) / scale,
            };
            return point_seg_dist(local(p), local(a), local(b)) * scale;
        }
    }
    if on_segment(p, a, b) {
        return 0.0;
    }
    let ux = (b.x - a.x) / length;
    let uy = (b.y - a.y) / length;
    let along = ((p.x - a.x) / length) * ux + ((p.y - a.y) / length) * uy;
    if along <= 0.0 {
        return coord_dist(p, a);
    }
    if along >= 1.0 {
        return coord_dist(p, b);
    }
    // Interior projection. Form the perpendicular distance in local
    // coordinates: rounding an absolute projected point can split exact
    // ties after a translation. Compensate the rounded second product
    // when the two terms of the determinant nearly cancel.
    let origin = if along <= 0.5 { a } else { b };
    let dx = b.x - a.x;
    let dy = b.y - a.y;
    let px = p.x - origin.x;
    let py = p.y - origin.y;
    if dx == 0.0 {
        return px.abs();
    }
    if dy == 0.0 {
        return py.abs();
    }
    let product = dy * px;
    let determinant = dx.mul_add(py, -product) + (-dy).mul_add(px, product);
    if determinant.is_normal() {
        let distance = determinant.abs() / length;
        if distance.is_normal() {
            return distance;
        }
    }
    // Extreme scales can overflow or underflow the area even when
    // the distance itself is representable.
    coord_dist(
        p,
        Coord {
            x: a.x * (1.0 - along) + b.x * along,
            y: a.y * (1.0 - along) + b.y * along,
        },
    )
}

fn prim_dist(x: &Prim, y: &Prim) -> f64 {
    match (x, y) {
        (Prim::P(p), Prim::P(q)) => coord_dist(*p, *q),
        (Prim::P(p), Prim::S(a, b)) | (Prim::S(a, b), Prim::P(p)) => point_seg_dist(*p, *a, *b),
        (Prim::S(a, b), Prim::S(c, d)) => {
            if segments_intersect(*a, *b, *c, *d) {
                0.0
            } else {
                point_seg_dist(*a, *c, *d)
                    .min(point_seg_dist(*b, *c, *d))
                    .min(point_seg_dist(*c, *a, *b))
                    .min(point_seg_dist(*d, *a, *b))
            }
        }
    }
}

/// True when `geom` has any areal component covering `pt`.
fn covers_point(geom: &Geom, pt: Coord) -> bool {
    match geom {
        Geom::Polygon(rings) => point_in_polygon(pt, rings) != Containment::Outside,
        Geom::MultiPolygon(ps) => ps
            .iter()
            .any(|p| point_in_polygon(pt, p) != Containment::Outside),
        Geom::GeometryCollection(gs) => gs.iter().any(|g| covers_point(g, pt)),
        _ => false,
    }
}

fn covers_component_start(area: &Geom, geometry: &Geom) -> bool {
    let line_start = |line: &[Coord]| line.first().is_some_and(|point| covers_point(area, *point));
    match geometry {
        Geom::Point(point) => covers_point(area, *point),
        Geom::LineString(line) => line_start(line),
        Geom::Polygon(rings) => rings.first().is_some_and(|ring| line_start(ring)),
        Geom::MultiPoint(points) => points.iter().any(|point| covers_point(area, *point)),
        Geom::MultiLineString(lines) => lines.iter().any(|line| line_start(line)),
        Geom::MultiPolygon(polygons) => polygons
            .iter()
            .any(|rings| rings.first().is_some_and(|ring| line_start(ring))),
        Geom::GeometryCollection(geometries) => geometries
            .iter()
            .any(|geometry| covers_component_start(area, geometry)),
    }
}

/// MySQL `ST_Distance`: minimum planar distance, `None` if either geometry is
/// empty.
pub fn distance(a: &Geom, b: &Geom) -> Option<f64> {
    distance_checked(a, b, || Ok::<_, std::convert::Infallible>(())).unwrap()
}

pub fn distance_checked<E>(
    a: &Geom,
    b: &Geom,
    mut check: impl FnMut() -> Result<(), E>,
) -> Result<Option<f64>, E> {
    if let (Geom::Point(p), Geom::Point(q)) = (a, b) {
        check()?;
        return Ok(Some(coord_dist(*p, *q)));
    }
    // Stream the left operand and revisit only the right. A point on
    // either side needs no primitive buffer, including for nested collections.
    let (left, right) = if matches!(a, Geom::Point(_)) {
        (b, a)
    } else {
        (a, b)
    };
    let mut buffer = Vec::new();
    let point;
    let primitives = if let Geom::Point(p) = right {
        point = Prim::P(*p);
        std::slice::from_ref(&point)
    } else {
        let _ = visit_prims(right, &mut |p| {
            buffer.push(p);
            ControlFlow::<()>::Continue(())
        });
        if buffer.is_empty() {
            return Ok(None);
        }
        buffer.as_slice()
    };
    let mut best = f64::INFINITY;
    let mut work = 0usize;
    let result = visit_prims(left, &mut |x| {
        for y in primitives {
            if work % 4096 == 0 {
                if let Err(error) = check() {
                    return ControlFlow::Break(Err(error));
                }
            }
            work += 1;
            let d = prim_dist(&x, y);
            if d < best {
                best = d;
            }
            if best == 0.0 {
                return ControlFlow::Break(Ok(Some(0.0)));
            }
        }
        ControlFlow::Continue(())
    });
    if let ControlFlow::Break(result) = result {
        return result;
    }
    if work == 0 {
        return Ok(None);
    }
    // Full containment (one inside the other's interior, boundaries disjoint).
    // Every disconnected component can lie inside an areal component.
    // Boundaries are disjoint, so one point per connected component suffices.
    if covers_component_start(b, a) || covers_component_start(a, b) {
        return Ok(Some(0.0));
    }
    Ok(Some(best))
}

/// Test a finite nonnegative planar distance without materializing primitive
/// pairs. Unlike minimum distance, any witness within the limit suffices.
/// Empty geometries have no witness. Containment can give distance zero even
/// when every pair of boundary segments is farther apart than the limit.
pub fn dwithin_checked<E>(
    a: &Geom,
    b: &Geom,
    radius: f64,
    mut check: impl FnMut() -> Result<(), E>,
) -> Result<bool, E> {
    if let (Geom::Point(p), Geom::Point(q)) = (a, b) {
        check()?;
        return Ok(coord_dist(*p, *q) <= radius);
    }
    // Avoid revisiting a collection made entirely of empty children
    // for every primitive on the other side.
    if b.is_empty() {
        return Ok(false);
    }
    let mut work = 0usize;
    let result = visit_prims(a, &mut |x| {
        visit_prims(b, &mut |y| {
            if work % 4096 == 0 {
                if let Err(error) = check() {
                    return ControlFlow::Break(Err(error));
                }
            }
            work += 1;
            if prim_dist(&x, &y) <= radius {
                return ControlFlow::Break(Ok(true));
            }
            ControlFlow::Continue(())
        })
    });
    if let ControlFlow::Break(result) = result {
        return result;
    }
    Ok(work != 0 && (covers_component_start(b, a) || covers_component_start(a, b)))
}

/// Earth radius MySQL uses by default for `ST_Distance_Sphere` (metres).
pub const DEFAULT_SPHERE_RADIUS: f64 = 6_370_986.0;

fn haversine(p: Coord, q: Coord, radius: f64) -> f64 {
    let phi1 = p.y.to_radians();
    let phi2 = q.y.to_radians();
    let dphi = (q.y - p.y).to_radians();
    let dlmb = (q.x - p.x).to_radians();
    let a = (dphi / 2.0).sin().powi(2) + phi1.cos() * phi2.cos() * (dlmb / 2.0).sin().powi(2);
    let c = 2.0 * a.sqrt().atan2((1.0 - a).max(0.0).sqrt());
    radius * c
}

fn sphere_points(geom: &Geom, out: &mut Vec<Coord>) -> bool {
    match geom {
        Geom::Point(c) => {
            out.push(*c);
            true
        }
        Geom::MultiPoint(ps) => {
            out.extend_from_slice(ps);
            true
        }
        _ => false,
    }
}

/// MySQL `ST_Distance_Sphere`: great-circle distance between (multi)points in
/// degrees lon/lat. `None` for unsupported geometry types or empty input.
pub fn distance_sphere(a: &Geom, b: &Geom, radius: f64) -> Option<f64> {
    distance_sphere_checked(a, b, radius, || Ok::<_, std::convert::Infallible>(())).unwrap()
}

pub fn distance_sphere_checked<E>(
    a: &Geom,
    b: &Geom,
    radius: f64,
    mut check: impl FnMut() -> Result<(), E>,
) -> Result<Option<f64>, E> {
    let mut pa = Vec::new();
    let mut pb = Vec::new();
    if !sphere_points(a, &mut pa) || !sphere_points(b, &mut pb) {
        return Ok(None);
    }
    if pa.is_empty() || pb.is_empty() {
        return Ok(None);
    }
    let mut best = f64::INFINITY;
    let mut work = 0usize;
    for p in &pa {
        for q in &pb {
            if work % 4096 == 0 {
                check()?;
            }
            work += 1;
            best = best.min(haversine(*p, *q, radius));
        }
    }
    Ok(Some(best))
}

// ---------------------------------------------------------------------------
// Centroid
// ---------------------------------------------------------------------------

fn polygon_centroid(rings: &[Vec<Coord>]) -> Option<(Coord, f64)> {
    if rings.is_empty() {
        return None;
    }
    let mut cx = 0.0;
    let mut cy = 0.0;
    let mut area_sum = 0.0;
    for (idx, ring) in rings.iter().enumerate() {
        let a = ring_signed_area(ring);
        let (rx, ry) = ring_centroid_raw(ring);
        // Exterior adds, holes subtract.
        let sign = if idx == 0 { 1.0 } else { -1.0 };
        cx += sign * rx * a.abs();
        cy += sign * ry * a.abs();
        area_sum += sign * a.abs();
    }
    if area_sum == 0.0 {
        return None;
    }
    Some((
        Coord {
            x: cx / area_sum,
            y: cy / area_sum,
        },
        area_sum,
    ))
}

/// Centroid of a single ring. Uses the shoelace cross-term `s = Σ(x_j·y_i −
/// x_i·y_j)` for both the weighting and the area so the sign convention stays
/// internally consistent (`A = s/2`, so `C = Σ(coord_j+coord_i)·f / (3·s)`).
fn ring_centroid_raw(ring: &[Coord]) -> (f64, f64) {
    let n = ring.len();
    if n < 3 {
        // Degenerate: average of vertices.
        let (sx, sy) = ring
            .iter()
            .fold((0.0, 0.0), |(sx, sy), c| (sx + c.x, sy + c.y));
        let k = n.max(1) as f64;
        return (sx / k, sy / k);
    }
    let mut cx = 0.0;
    let mut cy = 0.0;
    let mut s = 0.0;
    let mut j = n - 1;
    for i in 0..n {
        let ax = ring[j].x - ring[0].x;
        let ay = ring[j].y - ring[0].y;
        let bx = ring[i].x - ring[0].x;
        let by = ring[i].y - ring[0].y;
        let f = ax * by - bx * ay;
        cx += (ax + bx) * f;
        cy += (ay + by) * f;
        s += f;
        j = i;
    }
    if s == 0.0 {
        let (sx, sy) = ring
            .iter()
            .fold((0.0, 0.0), |(sx, sy), c| (sx + c.x, sy + c.y));
        return (sx / n as f64, sy / n as f64);
    }
    (ring[0].x + cx / (3.0 * s), ring[0].y + cy / (3.0 * s))
}

/// MySQL `ST_Centroid`: area-weighted for areal geometry, else length-weighted
/// for linear, else the vertex average for point sets. `None` if empty.
pub fn centroid(geom: &Geom) -> Option<Coord> {
    // Prefer the highest present dimension.
    let mut areal = Vec::new();
    collect_polygons(geom, &mut areal);
    if !areal.is_empty() {
        let mut cx = 0.0;
        let mut cy = 0.0;
        let mut wsum = 0.0;
        for rings in &areal {
            if let Some((c, w)) = polygon_centroid(rings) {
                cx += c.x * w;
                cy += c.y * w;
                wsum += w;
            }
        }
        if wsum != 0.0 {
            return Some(Coord {
                x: cx / wsum,
                y: cy / wsum,
            });
        }
    }
    // Linear: length-weighted midpoint average.
    let mut lines = Vec::new();
    collect_lines(geom, &mut lines);
    if lines.iter().any(|l| l.len() >= 2) {
        let mut cx = 0.0;
        let mut cy = 0.0;
        let mut wsum = 0.0;
        for l in &lines {
            for w in l.windows(2) {
                let len = coord_dist(w[0], w[1]);
                cx += (w[0].x + w[1].x) / 2.0 * len;
                cy += (w[0].y + w[1].y) / 2.0 * len;
                wsum += len;
            }
        }
        if wsum > 0.0 {
            return Some(Coord {
                x: cx / wsum,
                y: cy / wsum,
            });
        }
    }
    // Points: vertex average.
    let coords = geom.all_coords();
    if coords.is_empty() {
        return None;
    }
    let (sx, sy) = coords
        .iter()
        .fold((0.0, 0.0), |(sx, sy), c| (sx + c.x, sy + c.y));
    Some(Coord {
        x: sx / coords.len() as f64,
        y: sy / coords.len() as f64,
    })
}

fn collect_polygons(geom: &Geom, out: &mut Vec<Vec<Vec<Coord>>>) {
    match geom {
        Geom::Polygon(rings) => out.push(rings.clone()),
        Geom::MultiPolygon(ps) => out.extend(ps.iter().cloned()),
        Geom::GeometryCollection(gs) => gs.iter().for_each(|g| collect_polygons(g, out)),
        _ => {}
    }
}

fn collect_lines(geom: &Geom, out: &mut Vec<Vec<Coord>>) {
    match geom {
        Geom::LineString(cs) => out.push(cs.clone()),
        Geom::MultiLineString(ls) => out.extend(ls.iter().cloned()),
        Geom::GeometryCollection(gs) => gs.iter().for_each(|g| collect_lines(g, out)),
        _ => {}
    }
}

// ---------------------------------------------------------------------------
// Envelope / convex hull
// ---------------------------------------------------------------------------

/// MySQL `ST_Envelope`: the MBR as a geometry. Point → POINT, axis-aligned
/// degenerate line → LINESTRING, otherwise a closed rectangle POLYGON.
pub fn envelope(geom: &Geom) -> Option<Geom> {
    let m = geom.mbr()?;
    let degenerate_x = m.maxx == m.minx;
    let degenerate_y = m.maxy == m.miny;
    if degenerate_x && degenerate_y {
        Some(Geom::Point(Coord {
            x: m.minx,
            y: m.miny,
        }))
    } else if degenerate_x || degenerate_y {
        Some(Geom::LineString(vec![
            Coord {
                x: m.minx,
                y: m.miny,
            },
            Coord {
                x: m.maxx,
                y: m.maxy,
            },
        ]))
    } else {
        Some(Geom::Polygon(vec![vec![
            Coord {
                x: m.minx,
                y: m.miny,
            },
            Coord {
                x: m.maxx,
                y: m.miny,
            },
            Coord {
                x: m.maxx,
                y: m.maxy,
            },
            Coord {
                x: m.minx,
                y: m.maxy,
            },
            Coord {
                x: m.minx,
                y: m.miny,
            },
        ]]))
    }
}

/// MySQL `ST_ConvexHull`: Andrew's monotone chain over all vertices. Returns a
/// POLYGON, or a degenerate POINT / LINESTRING when all points are coincident
/// or collinear. `None` if empty.
pub fn convex_hull(geom: &Geom) -> Option<Geom> {
    let mut pts = geom.all_coords();
    if pts.is_empty() {
        return None;
    }
    pts.sort_by(|a, b| {
        a.x.partial_cmp(&b.x)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then(a.y.partial_cmp(&b.y).unwrap_or(std::cmp::Ordering::Equal))
    });
    pts.dedup();
    if pts.len() == 1 {
        return Some(Geom::Point(pts[0]));
    }
    // Build lower and upper hulls.
    let mut hull: Vec<Coord> = Vec::with_capacity(pts.len() + 1);
    for &p in &pts {
        while hull.len() >= 2
            && orientation(hull[hull.len() - 2], hull[hull.len() - 1], p)
                != Orientation::CounterClockwise
        {
            hull.pop();
        }
        hull.push(p);
    }
    let lower_len = hull.len() + 1;
    for &p in pts.iter().rev().skip(1) {
        while hull.len() >= lower_len
            && orientation(hull[hull.len() - 2], hull[hull.len() - 1], p)
                != Orientation::CounterClockwise
        {
            hull.pop();
        }
        hull.push(p);
    }
    hull.pop(); // last == first

    if hull.len() <= 1 {
        return Some(Geom::Point(pts[0]));
    }
    if hull.len() == 2 {
        return Some(Geom::LineString(vec![hull[0], hull[1]]));
    }
    // Detect all-collinear (monotone chain collapses to a line both ways).
    let collinear = pts
        .iter()
        .all(|&p| orientation(pts[0], pts[pts.len() - 1], p) == Orientation::Collinear);
    if collinear {
        return Some(Geom::LineString(vec![pts[0], pts[pts.len() - 1]]));
    }
    let mut ring = hull;
    ring.push(ring[0]); // close
    Some(Geom::Polygon(vec![ring]))
}
