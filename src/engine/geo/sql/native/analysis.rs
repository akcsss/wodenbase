//! PostGIS geometry operations use the external XY plane. The GEOS
//! workspace remains local to a single invocation, including on errors.
use super::*;

fn bad(op: &str, message: &str) -> QueryError {
    geo_err(
        crate::error::catalog::ER_WRONG_ARGUMENTS,
        format!("{op} {message}"),
    )
}

struct OffsetStyle {
    segments: i32,
    join: i32,
    mitre: f64,
}
impl OffsetStyle {
    fn parse(op: &str, arg: Option<&Value>) -> Result<Self, QueryError> {
        let mut style = Self {
            segments: 8,
            join: 1,
            mitre: 5.,
        };
        let Some(arg) = arg else { return Ok(style) };
        let invalid = || bad(op, "expects quad_segs, join or mitre_limit options");
        for word in text_of(arg).split_ascii_whitespace() {
            let (name, value) = word.split_once('=').ok_or_else(invalid)?;
            match name.to_ascii_lowercase().as_str() {
                "quad_segs" => {
                    style.segments = value.parse().map_err(|_| invalid())?;
                    if style.segments <= 0 {
                        return Err(bad(op, "requires a positive quad_segs"));
                    }
                }
                "join" => {
                    style.join = match value.to_ascii_lowercase().as_str() {
                        "round" => 1,
                        "mitre" | "miter" => 2,
                        "bevel" => 3,
                        _ => return Err(invalid()),
                    }
                }
                "mitre_limit" | "miter_limit" => {
                    style.mitre = value.parse().map_err(|_| invalid())?;
                    if !style.mitre.is_finite() {
                        return Err(invalid());
                    }
                }
                _ => return Err(invalid()),
            }
        }
        Ok(style)
    }
}

fn linear(g: &Geom) -> bool {
    match g {
        Geom::LineString(_) | Geom::MultiLineString(_) => true,
        Geom::GeometryCollection(parts) => parts.iter().all(linear),
        _ => false,
    }
}

fn offset(op: &str, g: &Geom, args: &[Value]) -> Result<Geom, QueryError> {
    let width = finite_option(op, &args[1])?;
    let style = OffsetStyle::parse(op, args.get(2))?;
    if width == 0. || g.is_empty() {
        return Ok(g.clone());
    }
    if !linear(g) {
        return Err(bad(op, "expects a linear geometry"));
    }
    let expansion = (style.segments as usize).saturating_mul(4);
    let _charge =
        constructive::reserve(op, constructive::vertex_count(g).saturating_mul(expansion))?;
    let mut w = workspace(op, g, None)?;
    // SAFETY: GEOSOffsetCurve_r returns a new geometry owned by w.
    unsafe {
        w.out = (symbol!(w,GEOSOffsetCurve_r,(Ptr,Ptr,f64,i32,i32,f64)->Ptr))(
            w.ctx,
            w.a,
            width,
            style.segments,
            style.join,
            style.mitre,
        );
    }
    read_output(op, &mut w)
}

fn fully_within(op: &str, a: &Geometry, args: &[Value]) -> Result<Value, QueryError> {
    let mut b = geom_value(&args[1], op)?;
    if a.srid != b.srid {
        return Err(srid_mismatch(op, a.srid, b.srid));
    }
    let radius = finite_option(op, &args[2])?;
    if radius < 0. {
        return Err(bad(op, "requires a nonnegative distance"));
    }
    planar::external_axes(&mut b)?;
    if a.geom.is_empty() || b.geom.is_empty() {
        return Ok(Value::Int(0));
    }
    // PostGIS 3.5+ uses coverage by a buffer with eight segments per
    // quadrant. The order matters, including for zero-width buffers.
    let bound = constructive::vertex_count(&a.geom)
        .saturating_mul(32)
        .saturating_add(constructive::vertex_count(&b.geom));
    let _charge = constructive::reserve(op, bound)?;
    let mut w = workspace(op, &a.geom, Some(&b.geom))?;
    // SAFETY: the intermediate buffer stays alive through the predicate.
    unsafe {
        let buffer = symbol!(w,GEOSBuffer_r,(Ptr,Ptr,f64,i32)->Ptr);
        let covers = symbol!(w,GEOSCovers_r,(Ptr,Ptr,Ptr)->c_char);
        w.out = buffer(w.ctx, w.a, radius, 8);
        if w.out.is_null() {
            return Err(invalid_gis_data(op));
        }
        crate::engine::cancel::check_cancelled()?;
        match covers(w.ctx, w.out, w.b) {
            n @ (0 | 1) => Ok(Value::Int(i64::from(n))),
            _ => Err(invalid_gis_data(op)),
        }
    }
}

fn clean(op: &str, g: &Geom, mut w: Workspace) -> Result<Option<Geom>, QueryError> {
    if g.is_empty() {
        return Ok(Some(g.clone()));
    }
    // SAFETY: the input and new valid output are owned by w.
    unsafe {
        w.out = (w.api.GEOSMakeValid_r)(w.ctx, w.a);
    }
    let repaired = read_output(op, &mut w)?;
    let collapsed = repaired.dimension() != g.dimension();
    if collapsed
        || (matches!(repaired, Geom::GeometryCollection(_))
            && !matches!(g, Geom::GeometryCollection(_)))
    {
        let reason = if collapsed {
            "dimensional collapse"
        } else {
            "mixed-type repair"
        };
        crate::engine::api::push_statement_warning(
            crate::error::ConditionLevel::Warning,
            crate::error::catalog::ER_GIS_INVALID_DATA,
            format!("{op} returned NULL after {reason}"),
        );
        return Ok(None);
    }
    // GEOS may return a single member for a repaired multi-geometry.
    Ok(Some(match (g, repaired) {
        (Geom::MultiPoint(_), Geom::Point(p)) => Geom::MultiPoint(vec![p]),
        (Geom::MultiLineString(_), Geom::LineString(l)) => Geom::MultiLineString(vec![l]),
        (Geom::MultiPolygon(_), Geom::Polygon(r)) => Geom::MultiPolygon(vec![r]),
        (_, result) => result,
    }))
}

pub(in crate::engine::geo::sql) fn evaluate(op: &str, args: &[Value]) -> Result<Value, QueryError> {
    let mut a = geom_value(&args[0], op)?;
    if op == "ST_UNARYUNION" && args.len() == 1 {
        require_planar(op, &a)?;
    }
    planar::external_axes(&mut a)?;
    let _charge = constructive::reserve(op, constructive::vertex_count(&a.geom))?;
    a.geom = match op {
        "ST_DFULLYWITHIN" => return fully_within(op, &a, args),
        "ST_OFFSETCURVE" => offset(op, &a.geom, args)?,
        "ST_ISVALID" | "ST_ISVALIDREASON" => {
            let flags = integer_option(&args[1], op)?;
            return validity(op, workspace(op, &a.geom, None)?, a.srid, flags, false);
        }
        "ST_CLEANGEOMETRY" => {
            let Some(g) = clean(op, &a.geom, workspace(op, &a.geom, None)?)? else {
                return Ok(Value::Null);
            };
            g
        }
        "ST_SIMPLIFYPOLYGONHULL" => {
            if !matches!(a.geom, Geom::Polygon(_) | Geom::MultiPolygon(_)) {
                return Err(bad(op, "expects a polygon or multipolygon"));
            }
            let fraction = finite_option(op, &args[1])?;
            let outer = match args.get(2).map(|v| integer_option(v, op)).transpose()? {
                None | Some(1) => 1,
                Some(0) => 0,
                _ => return Err(bad(op, "expects TRUE or FALSE for is_outer")),
            };
            let mut w = workspace(op, &a.geom, None)?;
            // SAFETY: the third argument is an unsigned int in geos_c.h.
            unsafe {
                w.out = (symbol!(w,GEOSPolygonHullSimplify_r,(Ptr,Ptr,u32,f64)->Ptr))(
                    w.ctx, w.a, outer, fraction,
                );
            }
            read_output(op, &mut w)?
        }
        "ST_UNARYUNION" => {
            let grid = args
                .get(1)
                .map(|v| finite_option(op, v))
                .transpose()?
                .unwrap_or(-1.);
            let mut w = workspace(op, &a.geom, None)?;
            if a.geom.is_empty() {
                return geom_to_value(a);
            }
            // SAFETY: both entry points allocate the output in w's context.
            unsafe {
                w.out = if grid > 0. {
                    (symbol!(w,GEOSUnaryUnionPrec_r,(Ptr,Ptr,f64)->Ptr))(w.ctx, w.a, grid)
                } else {
                    (w.api.GEOSUnaryUnion_r)(w.ctx, w.a)
                };
            }
            read_output(op, &mut w)?
        }
        _ => unreachable!("registered GEOS operation"),
    };
    planar::external_axes(&mut a)?;
    geom_to_value(a)
}
