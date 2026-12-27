//! Unweighted XY geometric median. Convergence is based on the decrease
//! in total distance, not the displacement of the estimated point.
use super::*;
use crate::engine::executor::mem_budget::ScopedCharge;

pub(super) fn compute(
    op: &str,
    g: &Geom,
    args: &[Value],
    charge: &mut ScopedCharge,
) -> Result<Option<Coord>, QueryError> {
    let tol = match args.first() {
        None | Some(Value::Null) => None,
        Some(v) => Some(finite_option(op, v)?),
    };
    if tol.is_some_and(|v| v < 0.) {
        return Err(invalid(format!("{op} requires nonnegative tolerance")));
    }
    let limit = match args.get(1) {
        None => 10000,
        Some(v) => integer_option(v, op)?,
    };
    if limit < 0 {
        return Err(invalid(format!("{op} requires nonnegative max_iter")));
    }
    let strict = match args.get(2) {
        None | Some(Value::Null) => false,
        Some(v) => flag(op, v)?,
    };
    let points = match g {
        Point(p) => return Ok(Some(*p)),
        MultiPoint(v) if v.is_empty() => return Ok(None),
        MultiPoint(v) => v,
        _ => return Err(invalid(format!("{op} expects POINT or MULTIPOINT"))),
    };
    let mut center = Coord { x: 0., y: 0. };
    let mut bounds = Mbr::of_coord(points[0]);
    for (i, &p) in points.iter().enumerate() {
        if i % 4096 == 0 {
            check_cancelled()?;
        }
        center.x += p.x;
        center.y += p.y;
        bounds.expand(p);
    }
    center.x /= points.len() as f64;
    center.y /= points.len() as f64;
    let tolerance = tol.unwrap_or_else(|| {
        let span = (bounds.maxx - bounds.minx).min(bounds.maxy - bounds.miny);
        (span * 1e-6).max(1e-8)
    });
    charge.add_non_spillable(points.len().saturating_mul(size_of::<f64>()))?;
    let mut distances = vec![0.; points.len()];
    let mut cost = measure(points, center, &mut distances)?;
    for _ in 0..limit {
        check_cancelled()?;
        let Some(next) = estimate(points, &distances, center)? else {
            return Ok(Some(center));
        };
        let next_cost = measure(points, next, &mut distances)?;
        if cost - next_cost < tolerance {
            return Ok(Some(center));
        }
        // A stationary estimate with zero tolerance can never satisfy
        // the strict decrease test, even at a very large iteration limit.
        if center == next {
            break;
        }
        cost = next_cost;
        center = next;
    }
    if strict {
        return Err(invalid(format!(
            "{op} failed to converge within {limit} iterations"
        )));
    }
    Ok(Some(center))
}

fn measure(points: &[Coord], center: Coord, distances: &mut [f64]) -> Result<f64, QueryError> {
    let mut cost = 0.;
    for (i, (&p, d)) in points.iter().zip(distances).enumerate() {
        if i % 4096 == 0 {
            check_cancelled()?;
        }
        let x = p.x - center.x;
        let y = p.y - center.y;
        *d = x.mul_add(x, y * y).sqrt();
        cost += *d;
    }
    if !cost.is_finite() {
        return Err(geo_err(
            crate::error::catalog::ER_DATA_OUT_OF_RANGE,
            "ST_GeometricMedian distance overflow",
        ));
    }
    Ok(cost)
}

fn estimate(
    points: &[Coord],
    distances: &[f64],
    center: Coord,
) -> Result<Option<Coord>, QueryError> {
    let mut weight = 0.;
    let mut mean = Coord { x: 0., y: 0. };
    let mut hit = false;
    for (i, (&p, &d)) in points.iter().zip(distances).enumerate() {
        if i % 4096 == 0 {
            check_cancelled()?;
        }
        if d <= f64::EPSILON {
            hit = true;
            continue;
        }
        mean.x += p.x / d;
        mean.y += p.y / d;
        weight += d.recip();
    }
    if weight < f64::EPSILON {
        return Ok(None);
    }
    mean.x /= weight;
    mean.y /= weight;
    if hit {
        // Modified Weiszfeld step at a sample location. The residual
        // vector determines how much of the old estimate to retain.
        let mut residual = Coord { x: 0., y: 0. };
        for (i, (&p, &d)) in points.iter().zip(distances).enumerate() {
            if i % 4096 == 0 {
                check_cancelled()?;
            }
            if d > f64::EPSILON {
                residual.x += (p.x - center.x) / d;
                residual.y += (p.y - center.y) / d;
            }
        }
        let norm = residual
            .x
            .mul_add(residual.x, residual.y * residual.y)
            .sqrt();
        if norm > f64::EPSILON {
            let ratio = norm.recip();
            mean.x = (1. - ratio) * mean.x + ratio * center.x;
            mean.y = (1. - ratio) * mean.y + ratio * center.y;
        }
    }
    Ok(Some(mean))
}
