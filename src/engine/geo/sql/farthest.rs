//! Maximum planar distance is attained at two vertices. For large
//! inputs, the farthest difference is a vertex of hull(A) + (-hull(B)).
use super::*;
use crate::engine::cancel::check_cancelled;
use geo::kernels::{Kernel, Orientation, RobustKernel};

#[derive(Clone, Copy)]
struct Pair {
    start: Coord,
    end: Coord,
    distance: f64,
}

impl Pair {
    fn new(start: Coord, end: Coord) -> Self {
        Self {
            start,
            end,
            distance: algo::coord_dist(start, end),
        }
    }

    fn consider(&mut self, a: Coord, b: Coord) {
        let pair = Self::new(a, b);
        if pair.distance > self.distance {
            *self = pair;
        }
    }
}

// Start the CCW edge streams at the lowest (then leftmost) vertex of
// A and -B. Keep B's coordinates intact for the result's second endpoint.
fn start(h: &[Coord], negate: bool) -> usize {
    let mut best = 0;
    for i in 1..h.len() {
        let a = (h[i].y, h[i].x);
        let b = (h[best].y, h[best].x);
        if (negate && a > b) || (!negate && a < b) {
            best = i;
        }
    }
    best
}

// Compare directions on [0, 2pi) without an atan2 near the branch cut.
fn advance_left(a: Coord, next_a: Coord, b: Coord, next_b: Coord) -> bool {
    let u = geo::Coord {
        x: next_a.x - a.x,
        y: next_a.y - a.y,
    };
    let v = geo::Coord {
        x: b.x - next_b.x,
        y: b.y - next_b.y,
    };
    let second = |d: geo::Coord| d.y < 0. || (d.y == 0. && d.x < 0.);
    if second(u) != second(v) {
        return second(v);
    }
    RobustKernel::orient2d(geo::Coord { x: 0., y: 0. }, u, v) != Orientation::Clockwise
}

fn hull(g: &Geom) -> Result<Vec<Coord>, QueryError> {
    check_cancelled()?;
    match algo::convex_hull(g) {
        Some(Geom::Point(c)) => Ok(vec![c]),
        Some(Geom::LineString(v)) => Ok(v),
        Some(Geom::Polygon(mut rings)) => {
            let mut v = rings.pop().unwrap();
            v.pop();
            Ok(v)
        }
        _ => Err(invalid_gis_data("ST_MAXDISTANCE")),
    }
}

fn extremes(a: &[Coord], b: &[Coord]) -> Result<Pair, QueryError> {
    let mut i = start(a, false);
    let mut j = start(b, true);
    let mut left = a.len();
    let mut right = b.len();
    let mut best = Pair::new(a[i], b[j]);
    while left + right > 0 {
        if (left + right) % 4096 == 0 {
            check_cancelled()?;
        }
        let ni = (i + 1) % a.len();
        let nj = (j + 1) % b.len();
        if right == 0 || (left > 0 && advance_left(a[i], a[ni], b[j], b[nj])) {
            i = ni;
            left -= 1;
        } else {
            j = nj;
            right -= 1;
        }
        best.consider(a[i], b[j]);
    }
    Ok(best)
}

fn search(op: &str, a: &Geom, b: &Geom) -> Result<Option<Pair>, QueryError> {
    if a.is_empty() || b.is_empty() {
        return Ok(None);
    }
    if let (Geom::Point(p), Geom::Point(q)) = (a, b) {
        return Ok(Some(Pair::new(*p, *q)));
    }
    if let (Geom::Point(p), g) | (g, Geom::Point(p)) = (a, b) {
        let mut best: Option<Pair> = None;
        let mut count = 0;
        let mut status = Ok(());
        g.for_each_coord(&mut |c| {
            if status.is_err() {
                return;
            }
            if count % 4096 == 0 {
                status = check_cancelled();
            }
            count += 1;
            let (start, end) = if matches!(a, Geom::Point(_)) {
                (*p, c)
            } else {
                (c, *p)
            };
            if let Some(pair) = &mut best {
                pair.consider(start, end);
            } else {
                best = Some(Pair::new(start, end));
            }
        });
        status?;
        return Ok(best);
    }
    let same = std::ptr::eq(a, b);
    let n = constructive::vertex_count(a);
    let m = if same {
        n
    } else {
        constructive::vertex_count(b)
    };
    let _charge = constructive::reserve(op, if same { n } else { n + m })?;
    // Keep the direct path for small or point-vs-shape inputs. It also
    // handles extreme exponents where orientation products can overflow
    // or underflow although the Euclidean distance is representable.
    let extreme = |g: &Geom| {
        let mut found = false;
        g.for_each_coord(&mut |c| {
            for x in [c.x.abs(), c.y.abs()] {
                found |= x != 0. && !(1e-120..=1e120).contains(&x);
            }
        });
        found
    };
    if n.min(m) <= 2 || n.saturating_mul(m) <= 4096 || extreme(a) || (!same && extreme(b)) {
        if n.saturating_mul(m) > 1 << 26 {
            return Err(geo_err(
                crate::error::catalog::ER_DATA_OUT_OF_RANGE,
                format!("{op} exceeds the extreme-coordinate pair comparison limit"),
            ));
        }
        let left = a.all_coords();
        let other = (!same).then(|| b.all_coords());
        let right = other.as_ref().unwrap_or(&left);
        let mut best = Pair::new(left[0], right[0]);
        let mut work = 0usize;
        for (i, &p) in left.iter().enumerate() {
            for &q in &right[if same { i } else { 0 }..] {
                work += 1;
                if work % 4096 == 0 {
                    check_cancelled()?;
                }
                best.consider(p, q);
            }
        }
        return Ok(Some(best));
    }
    let left = hull(a)?;
    let other = if same { None } else { Some(hull(b)?) };
    extremes(&left, other.as_ref().unwrap_or(&left)).map(Some)
}

fn pair(op: &str, a: &Geom, b: &Geom) -> Result<Option<Pair>, QueryError> {
    let result = search(op, a, b)?;
    if result.is_some_and(|p| !p.distance.is_finite()) {
        return Err(geo_err(
            crate::error::catalog::ER_DATA_OUT_OF_RANGE,
            format!("{op} distance is out of range"),
        ));
    }
    Ok(result)
}

pub(crate) fn maximum_distance(a: &Geom, b: &Geom) -> Result<Option<f64>, QueryError> {
    Ok(pair("ST_MAXDISTANCE", a, b)?.map(|p| p.distance))
}

pub(super) fn eval(op: &str, args: &[Value]) -> Result<Value, QueryError> {
    let a = geom_value(&args[0], op)?;
    let other = args.get(1).map(|v| geom_value(v, op)).transpose()?;
    let b = other.as_ref().unwrap_or(&a);
    if b.srid != a.srid {
        return Err(srid_mismatch(op, a.srid, b.srid));
    }
    require_planar(op, &a)?;
    let Some(pair) = pair(op, &a.geom, &b.geom)? else {
        return Ok(Value::Null);
    };
    if op == "ST_LONGESTLINE" {
        return geom_to_value(Geometry::new(
            a.srid,
            Geom::LineString(vec![pair.start, pair.end]),
        ));
    }
    Ok(Value::Double(pair.distance))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spatial_maximum_hull_merge_matches_every_vertex_pair() {
        use rand::{Rng, SeedableRng};
        let mut rng = rand::rngs::StdRng::seed_from_u64(175319);
        for case in 0..120 {
            let mut shape = |n: usize, kind| {
                Geom::MultiPoint(
                    (0..n)
                        .map(|i| {
                            let x = f64::from(rng.gen_range(-99..=99));
                            let y = f64::from(rng.gen_range(-99..=99));
                            match kind {
                                0 => Coord { x: 1., y: 1. },
                                1 => Coord { x, y: 2. * x + 1. },
                                2 => {
                                    let t = (i as f64) * std::f64::consts::TAU / n as f64;
                                    Coord {
                                        x: t.cos(),
                                        y: t.sin(),
                                    }
                                }
                                3 => Coord {
                                    x: x + 1e14,
                                    y: y - 1e14,
                                },
                                _ => Coord { x, y },
                            }
                        })
                        .collect(),
                )
            };
            let a = shape(95, case % 6);
            let b = shape(133, case / 6 % 6);
            for other in [&a, &b] {
                let pa = a.all_coords();
                let pb = other.all_coords();
                let expected = pa
                    .iter()
                    .flat_map(|&p| pb.iter().map(move |&q| algo::coord_dist(p, q)))
                    .fold(0., f64::max);
                let best = pair("ST_LONGESTLINE", &a, other).unwrap().unwrap();
                assert!(pa.contains(&best.start) && pb.contains(&best.end));
                assert!(
                    (best.distance - expected).abs() <= 4. * f64::EPSILON * expected,
                    "{case} {} {expected}",
                    best.distance
                );
            }
        }
    }
}
