//! Stratified XY sampling for ST_GeneratePoints. All state belongs to a
//! single evaluation, including when workers evaluate adjacent rows.
use super::*;
use crate::engine::cancel::check_cancelled;
use crate::engine::executor::mem_budget::ScopedCharge;
use crate::error::catalog::{ER_DATA_OUT_OF_RANGE, ER_WRONG_ARGUMENTS};
use rand::Rng;

const OP: &str = "ST_GeneratePoints";
const MAX_CELLS: usize = 4_194_304;
const MAX_POINTS: usize = 1_048_576;

fn limit() -> QueryError {
    geo_err(
        ER_DATA_OUT_OF_RANGE,
        "ST_GeneratePoints exceeds the sampling or output limit",
    )
}

// L'Ecuyer's combined multiplicative generator (1988). Use wide products
// for the modular recurrence. The seed expansion and draw order match
// PostGIS 3.7. A positive seed restarts the stream for each polygon.
struct Stream(u64, u64);

impl Stream {
    fn seeded(seed: u64) -> Self {
        Self(
            1 + (seed + 0xfeed) % 2_147_483_562,
            1 + (seed + 0xdefeb) * 32 % 2_147_483_398,
        )
    }

    fn fresh() -> Self {
        let mut rng = rand::thread_rng();
        Self(
            rng.gen_range(1..2_147_483_563),
            rng.gen_range(1..2_147_483_399),
        )
    }

    fn next(&mut self) -> f64 {
        self.0 = self.0 * 40_014 % 2_147_483_563;
        self.1 = self.1 * 40_692 % 2_147_483_399;
        let z = if self.0 > self.1 {
            self.0 - self.1
        } else {
            self.0 + 2_147_483_562 - self.1
        };
        z as f64 / 2_147_483_563.
    }
}

// A one-ulp difference in area can change the integer grid dimensions.
// Triangulate relative to the first vertex and retain subtraction and
// multiplication residuals before rounding the accumulated area.
fn ring_area(ring: &[Coord]) -> f64 {
    let Some(origin) = ring.first() else {
        return 0.;
    };
    let diff = |a: f64, b: f64| {
        let hi = a - b;
        let v = a - hi;
        (hi, (a - (hi + v)) + (v - b))
    };
    let mut sum = 0.0f64;
    let mut tail = 0.0;
    for edge in ring[1..].windows(2) {
        let (x, xt) = diff(edge[0].x, origin.x);
        let (y, yt) = diff(edge[0].y, origin.y);
        let (u, ut) = diff(edge[1].x, origin.x);
        let (v, vt) = diff(edge[1].y, origin.y);
        for (a, b, at, bt) in [(x, v, xt, vt), (-y, u, -yt, ut)] {
            let product = a * b;
            let t = sum + product;
            let residual = if sum.abs() >= product.abs() {
                (sum - t) + product
            } else {
                (product - t) + sum
            };
            tail += residual + a.mul_add(b, -product) + a * bt + at * b;
            sum = t;
        }
    }
    (sum + tail).abs() * 0.5
}

fn area(rings: &[Vec<Coord>]) -> f64 {
    let Some((shell, holes)) = rings.split_first() else {
        return 0.;
    };
    holes.iter().fold(ring_area(shell), |a, h| a - ring_area(h))
}

// Allocate the remaining points by descending fractional share. Input
// order breaks ties. Components with no area cannot receive a point.
fn shares(areas: &[f64], total: f64, n: usize) -> Result<Vec<usize>, QueryError> {
    let mut remaining = n;
    let mut counts = Vec::with_capacity(areas.len());
    let mut fractions = Vec::with_capacity(areas.len());
    for (i, &a) in areas.iter().enumerate() {
        if i % 1024 == 0 {
            check_cancelled()?;
        }
        let share = (a / total) * n as f64;
        if !share.is_finite() || share < 0. {
            return Err(invalid_gis_data(OP));
        }
        let whole = share as usize;
        remaining = remaining
            .checked_sub(whole)
            .ok_or_else(|| invalid_gis_data(OP))?;
        counts.push(whole);
        if a > 0. {
            fractions.push((share - whole as f64, i));
        }
    }
    if remaining > fractions.len() {
        return Err(invalid_gis_data(OP));
    }
    if remaining != 0 {
        fractions.sort_unstable_by(|a, b| b.0.total_cmp(&a.0).then(a.1.cmp(&b.1)));
        for &(_, i) in &fractions[..remaining] {
            counts[i] += 1;
        }
    }
    Ok(counts)
}

fn covered(p: Coord, rings: &[Vec<Coord>]) -> bool {
    algo::point_in_polygon(p, rings) != algo::Containment::Outside
}

// If no polygon boundary intersects the closed cell, membership of
// the lower-left corner determines membership of the entire cell.
fn intersects_cell(rings: &[Vec<Coord>], lo: Coord, step: f64) -> bool {
    let hi = Coord {
        x: lo.x + step,
        y: lo.y + step,
    };
    let b = Coord { x: hi.x, y: lo.y };
    let d = Coord { x: lo.x, y: hi.y };
    for ring in rings {
        for pair in ring.windows(2) {
            let (p, q) = (pair[0], pair[1]);
            if p.x.max(q.x) < lo.x
                || p.x.min(q.x) > hi.x
                || p.y.max(q.y) < lo.y
                || p.y.min(q.y) > hi.y
            {
                continue;
            }
            if (lo.x..=hi.x).contains(&p.x) && (lo.y..=hi.y).contains(&p.y)
                || [(lo, b), (b, hi), (hi, d), (d, lo)]
                    .into_iter()
                    .any(|(u, v)| algo::segments_intersect(p, q, u, v))
            {
                return true;
            }
        }
    }
    covered(lo, rings)
}

struct Sampler {
    points: Vec<Coord>,
    work: usize,
    stream: Stream,
}

impl Sampler {
    fn spend(&mut self, units: usize) -> Result<(), QueryError> {
        self.work = self.work.checked_sub(units).ok_or_else(limit)?;
        Ok(())
    }

    fn polygon(
        &mut self,
        rings: &[Vec<Coord>],
        a: f64,
        n: usize,
        single: bool,
    ) -> Result<(), QueryError> {
        check_cancelled()?;
        let Some(shell) = rings.first() else {
            return Ok(());
        };
        let mut bounds = shell
            .iter()
            .copied()
            .map(Mbr::of_coord)
            .reduce(|a, b| a.union(&b))
            .ok_or_else(|| invalid_gis_data(OP))?;
        // PostGIS stores a float envelope on the top-level polygon.
        // Sub-polygons of a MultiPolygon compute their own double bounds.
        if single {
            bounds = outward_bounds(bounds);
        }
        let w = bounds.maxx - bounds.minx;
        let h = bounds.maxy - bounds.miny;
        let ratio = (w * h) / a;
        if !ratio.is_finite() || ratio <= 0. {
            return Err(invalid_gis_data(OP));
        }
        let samples = (n as f64 * ratio.min(10_000.)) as usize;
        if samples == 0 {
            return Ok(());
        }
        if samples > MAX_CELLS {
            return Err(limit());
        }
        let major = (samples as f64).sqrt().ceil() as usize;
        let minor = samples.div_ceil(major);
        let step = w.max(h) / major as f64;
        let (nx, ny) = if w > h {
            (major, minor)
        } else {
            (minor, major)
        };
        let capacity = nx * ny;
        if capacity > MAX_CELLS || step <= 0. {
            return Err(limit());
        }
        let vertices = rings.iter().map(Vec::len).sum::<usize>();
        self.spend(capacity.saturating_mul(vertices))?;
        let mut budget = ScopedCharge::new(0);
        budget.add_non_spillable(capacity * std::mem::size_of::<Coord>())?;
        let mut cells = Vec::with_capacity(capacity);
        for i in 0..nx {
            for j in 0..ny {
                if j % 256 == 0 {
                    check_cancelled()?;
                }
                let corner = Coord {
                    x: (i as f64).mul_add(step, bounds.minx),
                    y: (j as f64).mul_add(step, bounds.miny),
                };
                if intersects_cell(rings, corner, step) {
                    cells.push(corner);
                }
            }
        }
        for i in (1..cells.len()).rev() {
            if i % 1024 == 0 {
                check_cancelled()?;
            }
            let j = (self.stream.next() * (i + 1) as f64) as usize;
            cells.swap(i, j);
        }
        // Match the bounded retry rule for very narrow or sparse polygons.
        let target = self.points.len() + n;
        for _ in 0..101 {
            for (i, cell) in cells.iter().enumerate() {
                if i % 256 == 0 {
                    check_cancelled()?;
                }
                self.spend(vertices)?;
                let p = Coord {
                    x: self.stream.next().mul_add(step, cell.x),
                    y: self.stream.next().mul_add(step, cell.y),
                };
                if p.x < bounds.maxx && p.y < bounds.maxy && covered(p, rings) {
                    self.points.push(p);
                    if self.points.len() == target {
                        return Ok(());
                    }
                }
            }
        }
        Ok(())
    }
}

pub(super) fn evaluate(values: &[Value]) -> Result<Value, QueryError> {
    let mut budget = geometry_workspace(values, 6)?;
    let mut g = geom_value(&values[0], OP)?;
    let count = integer_option(&values[1], OP)?;
    if count < 0 {
        return Ok(Value::Null);
    }
    let seed = values.get(2).map(|v| integer_option(v, OP)).transpose()?;
    if seed.is_some_and(|s| s < 1) {
        return Err(geo_err(
            ER_WRONG_ARGUMENTS,
            "ST_GeneratePoints seed must be positive",
        ));
    }
    let seed = seed.map(|n| n as u64);
    if !matches!(g.geom, Geom::Polygon(_) | Geom::MultiPolygon(_)) {
        return Err(geo_err(
            ER_WRONG_ARGUMENTS,
            "ST_GeneratePoints requires a Polygon or MultiPolygon",
        ));
    }
    if count == 0 || g.geom.is_empty() {
        return Ok(Value::Null);
    }
    let n = count as usize;
    if n > MAX_POINTS
        || (13 + 21 * n) as u64
            > crate::engine::sysvar::builtin::connection::max_allowed_packet_bytes()
    {
        return Err(limit());
    }
    planar::external_axes(&mut g)?;
    budget.add_non_spillable(n * 64)?;
    let mut sampler = Sampler {
        points: Vec::with_capacity(n),
        work: 100_000_000,
        stream: seed.map_or_else(Stream::fresh, Stream::seeded),
    };
    match &g.geom {
        Geom::Polygon(rings) => {
            let a = area(rings);
            if !a.is_finite() || a <= 0. {
                return Err(geo_err(
                    crate::error::catalog::ER_GIS_INVALID_DATA,
                    "ST_GeneratePoints requires a positive polygon area",
                ));
            }
            sampler.polygon(rings, a, n, true)?;
        }
        Geom::MultiPolygon(polys) => {
            budget.add_non_spillable(polys.len().saturating_mul(32))?;
            let areas: Vec<_> = polys.iter().map(|r| area(r)).collect();
            let total = areas.iter().sum::<f64>();
            if total <= 0. || !total.is_finite() || areas.iter().any(|a| *a < 0.) {
                return Ok(Value::Null);
            }
            let counts = shares(&areas, total, n)?;
            for ((rings, a), k) in polys.iter().zip(areas).zip(counts) {
                if k > 0 {
                    if let Some(seed) = seed {
                        sampler.stream = Stream::seeded(seed);
                    }
                    sampler.polygon(rings, a, k, false)?;
                }
            }
        }
        _ => unreachable!(),
    }
    check_cancelled()?;
    g.geom = Geom::MultiPoint(sampler.points);
    planar::external_axes(&mut g)?;
    geom_to_value(g)
}
