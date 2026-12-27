//! PostGIS geometry measurements use external XY coordinates in the source
//! units. Keep their empty and mixed-collection rules separate from MySQL.
use super::*;
use crate::engine::cancel::check_cancelled;
use crate::engine::executor::mem_budget::ScopedCharge;

fn xy(v: &Value, op: &str, srid: Option<u32>) -> Result<Geometry, QueryError> {
    let mut g = geom_value(v, op)?;
    if let Some(id) = srid {
        if id != g.srid {
            return Err(srid_mismatch(op, id, g.srid));
        }
    }
    planar::external_axes(&mut g)?;
    Ok(g)
}

fn angle(op: &str, args: &[Value], first: Geometry) -> Result<Value, QueryError> {
    let other = |i: usize| xy(&args[i], op, Some(first.srid)).map(|g| g.geom);
    let (a, b, c, d) = if args.len() == 2 {
        let (Geom::LineString(u), Geom::LineString(v)) = (first.geom, other(1)?) else {
            return Ok(Value::Null);
        };
        if u.is_empty() || v.is_empty() {
            return Ok(Value::Null);
        }
        (u[0], u[u.len() - 1], v[0], v[v.len() - 1])
    } else {
        let point = |g| match g {
            Geom::Point(p) => Ok(p),
            _ => Err(geo_err(
                crate::error::catalog::ER_UNEXPECTED_GEOMETRY_TYPE,
                format!("{op} expects three or four points"),
            )),
        };
        let (p, q, r) = (point(first.geom)?, point(other(1)?)?, point(other(2)?)?);
        if args.len() == 3 {
            (q, p, q, r)
        } else {
            (p, q, r, point(other(3)?)?)
        }
    };
    if a == b || c == d {
        return Ok(Value::Null);
    }
    let bearing = |p: Coord, q: Coord| {
        let (dx, dy) = (q.x - p.x, q.y - p.y);
        if dx.is_finite() && dy.is_finite() {
            dx.atan2(dy)
        } else {
            (q.x / 2. - p.x / 2.).atan2(q.y / 2. - p.y / 2.)
        }
    };
    Ok(Value::Double(
        (bearing(c, d) - bearing(a, b)).rem_euclid(std::f64::consts::TAU),
    ))
}

// The default diagonal encloses the coordinates using outward-rounded
// single-precision bounds. Keep exact finite bounds beyond the f32 range.
pub(super) fn outward(x: f64, upper: bool) -> f64 {
    let mut f = x as f32;
    if upper && f64::from(f) < x {
        f = f.next_up();
    }
    if !upper && f64::from(f) > x {
        f = f.next_down();
    }
    if f.is_finite() {
        f64::from(f)
    } else {
        x
    }
}

// PostGIS obtains polygon bounds from the shell even if an invalid
// interior ring escapes it. Keep this local to the diagonal constructor.
// Index pruning must continue to include every coordinate.
pub(super) fn shell_bounds(g: &Geom) -> Option<Mbr> {
    let ring_bounds = |ring: &Vec<Coord>| {
        ring.iter()
            .copied()
            .map(Mbr::of_coord)
            .reduce(|a, b| a.union(&b))
    };
    match g {
        Geom::Polygon(rings) => rings.first().and_then(ring_bounds),
        Geom::MultiPolygon(polys) => polys
            .iter()
            .filter_map(|rings| rings.first().and_then(ring_bounds))
            .reduce(|a, b| a.union(&b)),
        Geom::GeometryCollection(parts) => parts
            .iter()
            .filter_map(shell_bounds)
            .reduce(|a, b| a.union(&b)),
        _ => g.mbr(),
    }
}

fn diagonal(op: &str, g: &Geom, option: Option<&Value>) -> Result<Geom, QueryError> {
    let fits = match option.map(|v| integer_option(v, op)).transpose()? {
        None | Some(0) => false,
        Some(1) => true,
        _ => {
            return Err(geo_err(
                crate::error::catalog::ER_WRONG_ARGUMENTS,
                format!("{op} fits must be TRUE or FALSE"),
            ))
        }
    };
    let Some(bounds) = shell_bounds(g) else {
        // PostGIS 3.7.1's exact path returns the zero-initialized box.
        return Ok(Geom::LineString(if fits {
            vec![Coord { x: 0., y: 0. }; 2]
        } else {
            Vec::new()
        }));
    };
    let bound = |n, upper| if fits { n } else { outward(n, upper) };
    Ok(Geom::LineString(vec![
        Coord {
            x: bound(bounds.minx, false),
            y: bound(bounds.miny, false),
        },
        Coord {
            x: bound(bounds.maxx, true),
            y: bound(bounds.maxy, true),
        },
    ]))
}

pub(super) fn eval(op: &str, args: &[Value]) -> Result<Value, QueryError> {
    check_cancelled()?;
    let mut charge = ScopedCharge::new(0);
    let bytes = args
        .iter()
        .map(|v| match v {
            Value::Geometry(b) | Value::Bytes(b) => b.len(),
            Value::String(s) => s.len(),
            _ => 0,
        })
        .fold(0usize, usize::saturating_add);
    charge.add_non_spillable(bytes.saturating_mul(4).saturating_add(128))?;
    let mut g = xy(&args[0], op, None)?;
    let result = match op {
        "ST_AREA2D" => Value::Double(algo::area_2d(&g.geom)),
        "ST_LENGTH2D" => Value::Double(0.0 + algo::length(&g.geom)),
        "ST_PERIMETER2D" => Value::Double(planar::perimeter(&g.geom)),
        "ST_ANGLE" => angle(op, args, g)?,
        "ST_POINTINSIDECIRCLE" => {
            let Geom::Point(p) = g.geom else {
                return Ok(Value::Null);
            };
            let center = Coord {
                x: as_f64(&args[1])?,
                y: as_f64(&args[2])?,
            };
            let radius = as_f64(&args[3])?;
            if !center.x.is_finite() || !center.y.is_finite() || !radius.is_finite() {
                return Err(invalid_gis_data(op));
            }
            Value::Int(i64::from(algo::coord_dist(p, center) < radius))
        }
        "ST_LINECROSSINGDIRECTION" => {
            let b = xy(&args[1], op, Some(g.srid))?;
            let (Geom::LineString(u), Geom::LineString(v)) = (&g.geom, &b.geom) else {
                return Err(geo_err(
                    crate::error::catalog::ER_UNEXPECTED_GEOMETRY_TYPE,
                    format!("{op} expects two LineStrings"),
                ));
            };
            Value::Int(algo::line_crossing_direction_checked(
                u,
                v,
                check_cancelled,
            )?)
        }
        "ST_BOUNDINGDIAGONAL" => {
            g.geom = diagonal(op, &g.geom, args.get(1))?;
            planar::external_axes(&mut g)?;
            geom_to_value(g)?
        }
        "ST_POLYGON" => {
            let Geom::LineString(line) = g.geom else {
                return Err(invalid_gis_data(op));
            };
            if line.len() < 4 || line.first() != line.last() {
                return Err(invalid_gis_data(op));
            }
            g.geom = Geom::Polygon(vec![line]);
            g.srid = as_srid(&args[1], op)?;
            planar::external_axes(&mut g)?;
            geom_to_value(g)?
        }
        _ => unreachable!("registered measurement"),
    };
    check_cancelled()?;
    Ok(result)
}

// Densify each path independently. Connecting two collection members or
// consecutive multipoint elements would introduce vertices absent from both.
fn visit_paths(
    g: &Geom,
    visit: &mut impl FnMut(&[Coord]) -> Result<(), QueryError>,
) -> Result<(), QueryError> {
    match g {
        Geom::Point(p) => visit(std::slice::from_ref(p)),
        Geom::MultiPoint(ps) => ps.iter().try_for_each(|p| visit(std::slice::from_ref(p))),
        Geom::LineString(line) => visit(line),
        Geom::MultiLineString(lines) | Geom::Polygon(lines) => {
            lines.iter().try_for_each(|l| visit(l))
        }
        Geom::MultiPolygon(polys) => polys.iter().flatten().try_for_each(|l| visit(l)),
        Geom::GeometryCollection(parts) => parts.iter().try_for_each(|g| visit_paths(g, visit)),
    }
}

fn samples(g: &Geom, steps: usize, charge: &mut ScopedCharge) -> Result<Vec<Coord>, QueryError> {
    let mut count = 0usize;
    visit_paths(g, &mut |line| {
        if !line.is_empty() {
            count = count
                .saturating_add(1)
                .saturating_add((line.len() - 1).saturating_mul(steps));
        }
        Ok(())
    })?;
    charge.add(count.saturating_mul(std::mem::size_of::<Coord>()))?;
    let mut points = Vec::new();
    points.try_reserve_exact(count).map_err(|_| {
        geo_err(
            crate::error::catalog::ER_OUTOFMEMORY,
            "Unable to reserve Fréchet samples",
        )
    })?;
    visit_samples(g, steps, |p| {
        points.push(p);
        Ok(())
    })?;
    Ok(points)
}

fn visit_samples(
    g: &Geom,
    steps: usize,
    mut emit: impl FnMut(Coord) -> Result<(), QueryError>,
) -> Result<(), QueryError> {
    let mut n = 0usize;
    let mut sample = |p| {
        if n % 1024 == 0 {
            check_cancelled()?;
        }
        n += 1;
        emit(p)
    };
    visit_paths(g, &mut |line| {
        let Some(&start) = line.first() else {
            return Ok(());
        };
        sample(start)?;
        for pair in line.windows(2) {
            let (a, b) = (pair[0], pair[1]);
            for j in 1..steps {
                let t = j as f64 / steps as f64;
                let lerp = |x: f64, y: f64| {
                    if (y - x).is_finite() {
                        x + t * (y - x)
                    } else {
                        (1. - t) * x + t * y
                    }
                };
                sample(Coord {
                    x: lerp(a.x, b.x),
                    y: lerp(a.y, b.y),
                })?;
            }
            sample(b)?;
        }
        Ok(())
    })
}

// Densify only the source. Each sample measures the distance to the
// nearest original target segment or point, including polygon boundaries.
fn hausdorff(left: &Geom, right: &Geom, steps: usize) -> Result<Value, QueryError> {
    let mut worst = 0.0f64;
    let mut visited = 0usize;
    for (source, target) in [(left, right), (right, left)] {
        visit_samples(source, steps, |p| {
            let mut best = f64::INFINITY;
            visit_paths(target, &mut |path| {
                if visited % 4096 == 0 {
                    check_cancelled()?;
                }
                visited += 1;
                if let [point] = path {
                    best = best.min(algo::coord_dist(p, *point));
                }
                for edge in path.windows(2) {
                    if best <= worst {
                        break;
                    }
                    if visited % 4096 == 0 {
                        check_cancelled()?;
                    }
                    visited += 1;
                    best = best.min(algo::point_seg_dist(p, edge[0], edge[1]));
                }
                Ok(())
            })?;
            worst = worst.max(best);
            Ok(())
        })?;
    }
    Ok(Value::Double(worst))
}

pub(super) fn sampled_distance(
    op: &str,
    left: &Geom,
    right: &Geom,
    fraction: &Value,
    frechet: bool,
) -> Result<Value, QueryError> {
    if left.is_empty() || right.is_empty() {
        return Ok(Value::Null);
    }
    let fraction = as_f64(fraction)?;
    // Only Fréchet treats non-positive values as no densification.
    // GEOS uses a 32-bit subdivision count for the Hausdorff sampler.
    let invalid = if frechet {
        fraction > 0. && fraction <= 0.001
    } else {
        fraction <= 0. || fraction.recip().round() > u32::MAX as f64
    };
    if !fraction.is_finite() || fraction > 1. || invalid {
        return Err(geo_err(
            crate::error::catalog::ER_DATA_OUT_OF_RANGE,
            format!("{op} densify fraction is out of range"),
        ));
    }
    let steps = if fraction <= 0. {
        1
    } else {
        fraction.recip().round() as usize
    };
    if !frechet {
        return hausdorff(left, right, steps);
    }
    let mut charge = ScopedCharge::new(0);
    let a = samples(left, steps, &mut charge)?;
    let b = samples(right, steps, &mut charge)?;
    if a.is_empty() || b.is_empty() {
        return Ok(Value::Null);
    }
    discrete_frechet(&a, &b)
}
