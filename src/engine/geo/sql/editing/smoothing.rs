use super::*;
use crate::engine::executor::mem_budget::ScopedCharge;

#[derive(Clone, Copy)]
enum Spline {
    Chaikin { iterations: usize, preserve: bool },
    CatmullRom(usize),
}

pub(super) fn apply(
    op: &str,
    g: &mut Geom,
    opts: &[Value],
    charge: &mut ScopedCharge,
) -> Result<(), QueryError> {
    let n = opts.first().map(|v| integer_option(v, op)).transpose()?;
    let preserve = opts
        .get(1)
        .map(|v| flag(op, v))
        .transpose()?
        .unwrap_or(false);
    if matches!(g, Point(_) | MultiPoint(_)) {
        return Ok(());
    }
    let spline = if op == "ST_CHAIKINSMOOTHING" {
        let iterations = n.unwrap_or(1);
        if !(1..=5).contains(&iterations) {
            return Err(invalid(format!("{op} requires 1 to 5 iterations")));
        }
        Spline::Chaikin {
            iterations: iterations as usize,
            preserve,
        }
    } else {
        let segments = n.unwrap_or(5);
        if !(2..=100).contains(&segments) {
            return Err(invalid(format!("{op} requires 2 to 100 segments")));
        }
        Spline::CatmullRom(segments as usize)
    };
    let mut vertices = constructive::vertex_count(g);
    visit(g, &mut |line, ring| {
        let len = line.len();
        let (spans, factor) = match spline {
            Spline::Chaikin {
                iterations,
                preserve,
            } if len > 2 => (
                if ring && !preserve { len - 1 } else { len - 2 },
                1usize << iterations,
            ),
            Spline::CatmullRom(n) if len >= 4 + usize::from(ring) => (len - 1, n),
            _ => return Ok(()),
        };
        let added = spans.saturating_mul(factor - 1);
        vertices = vertices.saturating_add(added);
        constructive::check_vertices(op, vertices)?;
        // Include both iteration buffers and the encoded output.
        charge.add_non_spillable((len + added).saturating_mul(4 * size_of::<Coord>()))?;
        match spline {
            Spline::Chaikin {
                iterations,
                preserve,
            } => {
                for _ in 0..iterations {
                    *line = cut(line, !ring || preserve)?;
                }
            }
            Spline::CatmullRom(n) => *line = interpolate(line, ring, n)?,
        }
        debug_assert_eq!(line.len(), len + added);
        Ok(())
    })
}

fn visit(
    g: &mut Geom,
    f: &mut impl FnMut(&mut Vec<Coord>, bool) -> Result<(), QueryError>,
) -> Result<(), QueryError> {
    check_cancelled()?;
    match g {
        Point(_) | MultiPoint(_) => {}
        LineString(v) => f(v, false)?,
        Polygon(rings) => {
            for r in rings {
                f(r, true)?;
            }
        }
        MultiLineString(lines) => {
            for l in lines {
                f(l, false)?;
            }
        }
        MultiPolygon(polys) => {
            for r in polys.iter_mut().flatten() {
                f(r, true)?;
            }
        }
        GeometryCollection(parts) => {
            for child in parts {
                visit(child, f)?;
            }
        }
    }
    Ok(())
}

fn cut(p: &[Coord], fixed: bool) -> Result<Vec<Coord>, QueryError> {
    let mut out = Vec::with_capacity(2 * p.len() - if fixed { 2 } else { 1 });
    if fixed {
        out.push(p[0]);
    }
    for (i, edge) in p.windows(2).enumerate() {
        if i % 2048 == 0 {
            check_cancelled()?;
        }
        let (a, b) = (edge[0], edge[1]);
        let dx = (b.x - a.x) * 0.25;
        let dy = (b.y - a.y) * 0.25;
        if !fixed || i > 0 {
            out.push(Coord {
                x: a.x + dx,
                y: a.y + dy,
            });
        }
        if !fixed || i + 2 < p.len() {
            out.push(Coord {
                x: b.x - dx,
                y: b.y - dy,
            });
        }
    }
    out.push(if fixed { p[p.len() - 1] } else { out[0] });
    Ok(out)
}

fn reflect(a: Coord, b: Coord) -> Coord {
    Coord {
        x: 2. * a.x - b.x,
        y: 2. * a.y - b.y,
    }
}

fn interpolate(p: &[Coord], ring: bool, n: usize) -> Result<Vec<Coord>, QueryError> {
    let last = p.len() - 1;
    let mut out = Vec::with_capacity(last * n + 1);
    out.push(p[0]);
    for i in 0..last {
        if i % 32 == 0 {
            check_cancelled()?;
        }
        let (b, c) = (p[i], p[i + 1]);
        let a = if i > 0 {
            p[i - 1]
        } else if ring {
            p[last - 1]
        } else {
            reflect(b, c)
        };
        let d = if i + 1 < last {
            p[i + 2]
        } else if ring {
            p[1]
        } else {
            reflect(c, b)
        };
        // Evaluate each span through t=1. Use an exact copy for polygon
        // closure because a rounded endpoint can leave a non-closed ring.
        for j in 1..=n {
            if ring && i + 1 == last && j == n {
                out.push(p[0]);
                continue;
            }
            let t = j as f64 / n as f64;
            let t2 = t * t;
            let t3 = t2 * t;
            let axis = |a: f64, b: f64, c: f64, d: f64| {
                let slope = c - a;
                let quadratic = 2. * a - 5. * b + 4. * c - d;
                // Fix the accumulation order so the two higher-order
                // spline terms do not introduce extra rounding steps.
                let cubic = (-3.0_f64).mul_add(c, 3.0_f64.mul_add(b, -a)) + d;
                cubic.mul_add(t3, quadratic.mul_add(t2, 2. * b + slope * t)) * 0.5
            };
            out.push(Coord {
                x: axis(a.x, b.x, c.x, d.x),
                y: axis(a.y, b.y, c.y, d.y),
            });
        }
    }
    Ok(out)
}
