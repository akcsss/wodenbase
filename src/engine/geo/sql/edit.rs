//! Coordinate-space editors. Work in external XY, including for latitude-first
//! SRSs. The first geometry owns the result SRID. Point parameters supply
//! coordinates, never an implicit reprojection.
use super::*;
use crate::engine::cancel::check_cancelled;
use crate::engine::executor::mem_budget::ScopedCharge;

fn argument(op: &str, detail: &str) -> QueryError {
    geo_err(
        crate::error::catalog::ER_WRONG_ARGUMENTS,
        format!("{op}: {detail}"),
    )
}

fn number(op: &str, value: &Value) -> Result<f64, QueryError> {
    let n = as_f64(value)?;
    if !n.is_finite() {
        return Err(argument(op, "expected a finite number"));
    }
    Ok(n)
}

fn point(op: &str, value: &Value) -> Result<Coord, QueryError> {
    let mut g = geom_value(value, op)?;
    planar::external_axes(&mut g)?;
    match g.geom {
        Geom::Point(p) => Ok(p),
        _ => Err(argument(op, "expected a point")),
    }
}

/// Prepared coordinate arithmetic shared by SQL values and column batches.
/// Each edit is applied separately so intermediate overflows stay observable.
#[derive(Clone, Copy)]
pub(crate) struct CoordinateEdit {
    a: f64,
    b: f64,
    d: f64,
    e: f64,
    origin: Coord,
    offset: Coord,
}

impl CoordinateEdit {
    pub(crate) fn bind(op: &str, args: &[Value]) -> Result<Option<Self>, QueryError> {
        let n = |i| number(op, &args[i]);
        let zero = Coord { x: 0., y: 0. };
        // Fold the constant part once. Express centered transforms in relative
        // coordinates to avoid subtracting two large, nearly equal products.
        let (a, b, d, e, origin, offset) = match op {
            "ST_AFFINE" => (
                n(0)?,
                n(1)?,
                n(2)?,
                n(3)?,
                zero,
                Coord { x: n(4)?, y: n(5)? },
            ),
            "ST_TRANSLATE" => (1., 0., 0., 1., zero, Coord { x: n(0)?, y: n(1)? }),
            "ST_TRANSSCALE" => (
                n(2)?,
                0.,
                0.,
                n(3)?,
                Coord {
                    x: -n(0)?,
                    y: -n(1)?,
                },
                zero,
            ),
            "ST_ROTATE" | "ST_ROTATEZ" => {
                let (sin, cos) = n(0)?.sin_cos();
                let center = match args.len() {
                    1 => zero,
                    2 => point(op, &args[1])?,
                    _ => Coord { x: n(1)?, y: n(2)? },
                };
                (cos, -sin, sin, cos, center, center)
            }
            "ST_SCALE" => {
                let (scale, center) = if args.len() == 1
                    || matches!(args[0], Value::Geometry(_))
                    || matches!(args[1], Value::Geometry(_))
                    || matches!(&args[0],Value::Bytes(bytes) if read_geometry(bytes).is_ok())
                {
                    (
                        point(op, &args[0])?,
                        args.get(1)
                            .map(|p| point(op, p))
                            .transpose()?
                            .unwrap_or(zero),
                    )
                } else {
                    (Coord { x: n(0)?, y: n(1)? }, zero)
                };
                (scale.x, 0., 0., scale.y, center, center)
            }
            "ST_SWAPORDINATES" => {
                let order = text_of(&args[0]);
                match order.to_ascii_lowercase().as_str() {
                    "xy" | "yx" => (0., 1., 1., 0., zero, zero),
                    "xx" | "yy" => return Ok(None),
                    _ => return Err(argument(op, "expected two ordinates from X and Y")),
                }
            }
            _ => unreachable!(),
        };
        Ok(Some(Self {
            a,
            b,
            d,
            e,
            origin,
            offset,
        }))
    }

    #[inline]
    pub(crate) fn apply(&self, p: &mut Coord) -> bool {
        let x = p.x - self.origin.x;
        let y = p.y - self.origin.y;
        p.x = self.a * x + self.b * y + self.offset.x;
        p.y = self.d * x + self.e * y + self.offset.y;
        p.x.is_finite() && p.y.is_finite()
    }
}

fn transform(op: &str, g: &mut Geom, v: &[Value]) -> Result<(), QueryError> {
    if op == "ST_SHIFTLONGITUDE" {
        return edit_coords(op, g, |p| {
            if p.x < 0.0 {
                p.x += 360.0;
            } else if p.x > 180.0 {
                p.x -= 360.0;
            }
            true
        });
    }
    let Some(edit) = CoordinateEdit::bind(op, &v[1..])? else {
        return Ok(());
    };
    edit_coords(op, g, |p| edit.apply(p))
}

fn edit_coords(
    op: &str,
    g: &mut Geom,
    apply: impl Fn(&mut Coord) -> bool,
) -> Result<(), QueryError> {
    let mut status = Ok(());
    let mut count = 0usize;
    g.for_each_coord_mut(&mut |p| {
        if status.is_err() {
            return;
        }
        count += 1;
        if count % 1024 == 0 {
            status = check_cancelled();
        }
        if !apply(p) {
            status = Err(geo_err(
                crate::error::catalog::ER_DATA_OUT_OF_RANGE,
                format!("{op} result is out of range"),
            ));
        }
    });
    status
}

fn index(op: &str, value: &Value, len: usize) -> Result<usize, QueryError> {
    if matches!(
        value,
        Value::Bytes(_) | Value::SmallString(_) | Value::String(_)
    ) && text_of(value).trim().parse::<i64>().is_err()
    {
        return Err(argument(op, "expected an integer vertex index"));
    }
    let n = number(op, value)?;
    if n.fract() != 0. || n.abs() > len as f64 {
        return Err(argument(op, "vertex index out of range"));
    }
    if n < 0. {
        match op {
            "ST_ADDPOINT" if n == -1. => return Ok(len),
            "ST_SETPOINT" => return Ok(len - (-n) as usize),
            _ => return Err(argument(op, "invalid negative vertex index")),
        }
    }
    if n as usize == len && op != "ST_ADDPOINT" {
        return Err(argument(op, "vertex index out of range"));
    }
    Ok(n as usize)
}

fn extend(
    op: &str,
    end: Coord,
    mut rest: impl Iterator<Item = Coord>,
    distance: f64,
) -> Result<Option<Coord>, QueryError> {
    if distance < 0. {
        return Err(argument(op, "distance must be nonnegative"));
    }
    if distance == 0. {
        return Ok(None);
    }
    let Some(prev) = rest.find(|&p| p != end) else {
        return Ok(None);
    };
    let (mut x, mut y) = (end.x - prev.x, end.y - prev.y);
    let mut norm = x.hypot(y);
    if !norm.is_finite() {
        x = end.x * 0.25 - prev.x * 0.25;
        y = end.y * 0.25 - prev.y * 0.25;
        norm = x.hypot(y);
    }
    Ok(Some(Coord {
        x: end.x + x / norm * distance,
        y: end.y + y / norm * distance,
    }))
}

fn edit_line(op: &str, line: &mut Vec<Coord>, v: &[Value]) -> Result<(), QueryError> {
    let len = line.len();
    match op {
        "ST_ADDPOINT" => {
            let i = v
                .get(2)
                .map(|x| index(op, x, len))
                .transpose()?
                .unwrap_or(len);
            if line.is_empty() {
                return Err(argument(op, "a one-vertex line is not supported"));
            }
            line.insert(i, point(op, &v[1])?);
        }
        "ST_SETPOINT" => {
            let i = index(op, &v[1], len)?;
            line[i] = point(op, &v[2])?;
        }
        "ST_REMOVEPOINT" => {
            let i = index(op, &v[1], len)?;
            if len <= 2 {
                return Err(argument(op, "a line needs at least two vertices"));
            }
            line.remove(i);
        }
        "ST_SCROLL" => {
            if line.is_empty() || line.first() != line.last() {
                return Err(argument(op, "expected a closed line"));
            }
            let p = point(op, &v[1])?;
            let i = line
                .iter()
                .position(|&c| c == p)
                .ok_or_else(|| argument(op, "point is not a vertex"))?;
            line[..len - 1].rotate_left(i);
            line[len - 1] = p;
        }
        "ST_LINEEXTEND" => {
            let forward = number(op, &v[1])?;
            let back = v.get(2).map(|x| number(op, x)).transpose()?.unwrap_or(0.);
            let end = extend(op, line[len - 1], line.iter().rev().copied(), forward)?;
            let start = extend(op, line[0], line.iter().copied(), back)?;
            if let Some(p) = end {
                line.push(p);
            }
            if let Some(p) = start {
                line.insert(0, p);
            }
        }
        _ => unreachable!(),
    }
    Ok(())
}

// Ignore non-polygon members. A shell and its holes have opposite winding.
fn orient(g: &mut Geom, ccw: bool, force: bool) -> Result<bool, QueryError> {
    fn polygon(rings: &mut [Vec<Coord>], ccw: bool, force: bool) -> Result<bool, QueryError> {
        for (i, ring) in rings.iter_mut().enumerate() {
            check_cancelled()?;
            if algo::ring_is_ccw(ring) != (ccw == (i == 0)) {
                if !force {
                    return Ok(false);
                }
                ring.reverse();
            }
        }
        Ok(true)
    }
    match g {
        Geom::Polygon(rings) => return polygon(rings, ccw, force),
        Geom::MultiPolygon(ps) => {
            for rings in ps {
                if !polygon(rings, ccw, force)? {
                    return Ok(false);
                }
            }
        }
        Geom::GeometryCollection(gs) => {
            for child in gs {
                if !orient(child, ccw, force)? {
                    return Ok(false);
                }
            }
        }
        _ => {}
    }
    Ok(true)
}

pub(super) fn eval(op: &str, v: &[Value]) -> Result<Value, QueryError> {
    check_cancelled()?;
    let mut charge = ScopedCharge::new(0);
    // Cover decoded coordinates, growth for at most two extra vertices,
    // and encoding scratch while the original argument is still live.
    let bytes = v
        .iter()
        .map(|value| match value {
            Value::Geometry(b) | Value::Bytes(b) => b.len(),
            Value::String(s) => s.len(),
            _ => 0,
        })
        .fold(0usize, usize::saturating_add);
    charge.add_non_spillable(bytes.saturating_mul(4).saturating_add(128))?;
    let mut g = geom_value(&v[0], op)?;
    planar::external_axes(&mut g)?;
    match op {
        "ST_ISPOLYGONCCW" | "ST_ISPOLYGONCW" => {
            return Ok(Value::Int(
                orient(&mut g.geom, op == "ST_ISPOLYGONCCW", false)? as i64,
            ))
        }
        "ST_FORCEPOLYGONCCW" | "ST_FORCEPOLYGONCW" => {
            orient(&mut g.geom, op == "ST_FORCEPOLYGONCCW", true)?;
        }
        "ST_LINEFROMMULTIPOINT" => {
            let Geom::MultiPoint(points) = g.geom else {
                return Err(argument(op, "expected a multipoint"));
            };
            if points.len() == 1 {
                return Err(argument(op, "a one-vertex line is not supported"));
            }
            g.geom = Geom::LineString(points);
        }
        "ST_ADDPOINT" | "ST_SETPOINT" | "ST_REMOVEPOINT" | "ST_SCROLL" | "ST_LINEEXTEND" => {
            let Geom::LineString(line) = &mut g.geom else {
                return Err(argument(op, "expected a linestring"));
            };
            if op == "ST_LINEEXTEND" && line.is_empty() {
                return Ok(Value::Null);
            }
            edit_line(op, line, v)?;
        }
        _ => transform(op, &mut g.geom, v)?,
    }
    planar::external_axes(&mut g)?;
    geom_to_value(g)
}
