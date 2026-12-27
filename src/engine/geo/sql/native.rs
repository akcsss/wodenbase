//! Optional, process-configured C APIs. SQL supplies neither paths nor
//! symbol names. Contexts and their resources never cross threads.
use super::*;
use libloading::Library;
use std::ffi::{c_char, c_void, CString};
use std::ptr::null_mut;
use std::sync::OnceLock;

type Ptr = *mut c_void;
fn failure(message: &str) -> QueryError {
    geo_err(
        crate::error::catalog::ER_NOT_IMPLEMENTED_FOR_CARTESIAN_SRS,
        message.to_owned(),
    )
}

// Resolve the complete table before allocating any foreign resources, so
// even an incomplete installation cannot leave an object without a destructor.
macro_rules! api {
    ($ty:ident, $var:literal, $($sym:ident: ($($arg:ty),*) $(-> $ret:ty)?),+ $(,)?) => {
        #[allow(non_snake_case)]
        struct $ty {
            $($sym: unsafe extern "C" fn($($arg),*) $(-> $ret)?,)+
            _library: Library,
        }
        impl $ty {
            fn get() -> Result<&'static Self, QueryError> {
                static API: OnceLock<Result<$ty, String>> = OnceLock::new();
                API.get_or_init(Self::load).as_ref().map_err(|e| failure(e))
            }

            fn load() -> Result<Self, String> {
                let path = std::path::PathBuf::from(std::env::var_os($var).unwrap_or_default());
                if !path.is_absolute() {
                    return Err(format!("Set {} to an absolute shared library path", $var));
                }
                // SAFETY: The administrator supplies a trusted library with
                // the documented C ABI. Keep it loaded for all calls.
                unsafe {
                    let lib = Library::new(path).map_err(|e| format!("{} load failed: {e}", $var))?;
                    Ok(Self {
                        $($sym: *lib.get(concat!(stringify!($sym), "\0").as_bytes())
                            .map_err(|e| format!("{} ABI error: {e}", $var))?,)+
                        _library: lib,
                    })
                }
            }
        }
    }
}

api!(Geos, "WB_GEOS_LIBRARY",
    GEOS_init_r: () -> Ptr,
    GEOS_finish_r: (Ptr),
    GEOSGeom_destroy_r: (Ptr, Ptr),
    GEOSGeomFromWKB_buf_r: (Ptr, *const u8, usize) -> Ptr,
    GEOSGeomToWKB_buf_r: (Ptr, Ptr, *mut usize) -> *mut u8,
    GEOSFree_r: (Ptr, Ptr),
    GEOSisEmpty_r: (Ptr, Ptr) -> c_char,
    GEOSMakeValid_r: (Ptr, Ptr) -> Ptr,
    GEOSUnaryUnion_r: (Ptr, Ptr) -> Ptr,
    GEOSIntersection_r: (Ptr, Ptr, Ptr) -> Ptr,
    GEOSUnion_r: (Ptr, Ptr, Ptr) -> Ptr,
    GEOSDifference_r: (Ptr, Ptr, Ptr) -> Ptr,
    GEOSSymDifference_r: (Ptr, Ptr, Ptr) -> Ptr,
);

pub(super) fn require_geos() -> Result<(), QueryError> {
    Geos::get().map(|_| ())
}

pub(super) fn geos_enabled() -> bool {
    std::env::var_os("WB_GEOS_LIBRARY").is_some()
}
struct Workspace {
    api: &'static Geos,
    ctx: Ptr,
    a: Ptr,
    b: Ptr,
    out: Ptr,
    bytes: *mut u8,
}
impl Drop for Workspace {
    fn drop(&mut self) {
        // SAFETY: all non-null objects are owned by this single context.
        unsafe {
            if !self.bytes.is_null() {
                (self.api.GEOSFree_r)(self.ctx, self.bytes.cast());
            }
            for g in [self.out, self.b, self.a] {
                if !g.is_null() {
                    (self.api.GEOSGeom_destroy_r)(self.ctx, g);
                }
            }
            (self.api.GEOS_finish_r)(self.ctx);
        }
    }
}
fn workspace(op: &str, a: &Geom, b: Option<&Geom>) -> Result<Workspace, QueryError> {
    workspace_input(op, || write_wkb(a), b)
}
fn workspace_input(
    op: &str,
    input: impl FnOnce() -> Vec<u8>,
    b: Option<&Geom>,
) -> Result<Workspace, QueryError> {
    let api = Geos::get()?;
    crate::engine::cancel::check_cancelled()?;
    // SAFETY: inputs are owned WKB buffers for the duration of decoding.
    // GEOS returns fresh handles and one output buffer owned by Workspace.
    unsafe {
        let ctx = (api.GEOS_init_r)();
        if ctx.is_null() {
            return Err(failure("GEOS initialization failed"));
        }
        let mut w = Workspace {
            api,
            ctx,
            a: null_mut(),
            b: null_mut(),
            out: null_mut(),
            bytes: null_mut(),
        };
        let decode = |bytes: Vec<u8>| (api.GEOSGeomFromWKB_buf_r)(ctx, bytes.as_ptr(), bytes.len());
        w.a = decode(input());
        if w.a.is_null() {
            return Err(invalid_gis_data(op));
        }
        if let Some(b) = b {
            w.b = decode(write_wkb(b));
            if w.b.is_null() {
                return Err(invalid_gis_data(op));
            }
        }
        Ok(w)
    }
}
pub(super) fn operate(op: &str, a: &Geom, b: Option<&Geom>) -> Result<Geom, QueryError> {
    let mut w = workspace(op, a, b)?;
    let (api, ctx) = (w.api, w.ctx);
    // SAFETY: workspace owns both inputs and all returned resources.
    unsafe {
        w.out = if b.is_some() {
            let f = match op {
                "ST_INTERSECTION" => api.GEOSIntersection_r,
                "ST_UNION" => api.GEOSUnion_r,
                "ST_DIFFERENCE" => api.GEOSDifference_r,
                "ST_SYMDIFFERENCE" => api.GEOSSymDifference_r,
                _ => return Err(invalid_gis_data(op)),
            };
            f(ctx, w.a, w.b)
        } else if op == "ST_MAKEVALID" {
            (api.GEOSMakeValid_r)(ctx, w.a)
        } else {
            (api.GEOSUnaryUnion_r)(ctx, w.a)
        };
    }
    result(op, w)
}
fn result(op: &str, mut w: Workspace) -> Result<Geom, QueryError> {
    let (api, ctx) = (w.api, w.ctx);
    // SAFETY: non-null GEOS output and its WKB are owned by w.
    unsafe {
        if w.out.is_null() {
            return Err(invalid_gis_data(op));
        }
        crate::engine::cancel::check_cancelled()?;
        match (api.GEOSisEmpty_r)(ctx, w.out) {
            1 => return Ok(Geom::GeometryCollection(vec![])),
            0 => {}
            _ => return Err(invalid_gis_data(op)),
        }
    }
    read_output(op, &mut w)
}
fn read_output(op: &str, w: &mut Workspace) -> Result<Geom, QueryError> {
    if w.out.is_null() {
        return Err(invalid_gis_data(op));
    }
    crate::engine::cancel::check_cancelled()?;
    let (api, ctx) = (w.api, w.ctx);
    // SAFETY: GEOS returns a WKB slice owned by this live workspace.
    unsafe {
        let mut len = 0;
        w.bytes = (api.GEOSGeomToWKB_buf_r)(ctx, w.out, &mut len);
        if w.bytes.is_null() || len > 64 * 1024 * 1024 {
            return Err(invalid_gis_data(op));
        }
        read_wkb(std::slice::from_raw_parts(w.bytes, len))
    }
}
pub(super) fn edit(op: &str, v: &[Value]) -> Result<Value, QueryError> {
    let g = geom_value(&v[0], op)?;
    require_planar(op, &g)?;
    let n = constructive::vertex_count(&g.geom);
    let mut charge = constructive::reserve(op, n)?;
    let geom = if op == "ST_MAKEVALID" && v.len() == 2 {
        let mut method = None;
        let mut keep = None;
        for entry in text_of(&v[1]).to_ascii_lowercase().split_whitespace() {
            match entry {
                "method=linework" if method.is_none() => method = Some(0),
                "method=structure" if method.is_none() => method = Some(1),
                "keepcollapsed=true" if keep.is_none() => keep = Some(1),
                "keepcollapsed=false" if keep.is_none() => keep = Some(0),
                _ => return Err(invalid_gis_data(op)),
            }
        }
        match method {
            Some(0) if keep.is_none() => operate(op, &g.geom, None)?,
            Some(1) => return advanced(op, &g, None, 0., keep.unwrap_or(0)),
            _ => return Err(invalid_gis_data(op)),
        }
    } else if op == "ST_SUBDIVIDE" {
        let limit = v.get(1).map(as_i64).transpose()?.unwrap_or(256);
        if limit < 5 {
            return Err(geo_err(
                crate::error::catalog::ER_DATA_OUT_OF_RANGE,
                "ST_Subdivide needs at least 5 vertices".to_owned(),
            ));
        }
        if !is_valid(&g.geom) {
            return Err(invalid_gis_data(op));
        }
        subdivide(g.geom, limit as usize, &mut charge)?
    } else {
        operate(op, &g.geom, None)?
    };
    geom_to_value(Geometry::new(g.srid, geom))
}

// Return a collection because scalar SQL expressions cannot expand rows.
// Clip only polygons. Chopping lines by vertex preserves coincident segments.
fn subdivide(
    g: Geom,
    limit: usize,
    charge: &mut crate::engine::executor::mem_budget::ScopedCharge,
) -> Result<Geom, QueryError> {
    let mut stack = vec![(g, 0)];
    let mut pieces = vec![];
    let mut total = 0usize;
    while let Some((part, depth)) = stack.pop() {
        crate::engine::cancel::check_cancelled()?;
        if part.is_empty() {
            continue;
        }
        let n = constructive::vertex_count(&part);
        if n <= limit {
            pieces.push(part);
            continue;
        }
        if depth >= 64 {
            return Err(failure(
                "ST_Subdivide cannot make progress within the depth limit",
            ));
        }
        match part {
            Geom::GeometryCollection(v) => {
                stack.extend(v.into_iter().rev().map(|p| (p, depth + 1)))
            }
            Geom::MultiPolygon(v) => {
                stack.extend(v.into_iter().rev().map(|p| (Geom::Polygon(p), depth + 1)))
            }
            Geom::MultiLineString(v) => stack.extend(
                v.into_iter()
                    .rev()
                    .map(|p| (Geom::LineString(p), depth + 1)),
            ),
            Geom::MultiPoint(v) => {
                pieces.extend(v.chunks(limit).map(|p| Geom::MultiPoint(p.to_vec())))
            }
            Geom::LineString(v) => {
                let mut start = 0;
                while start + 1 < v.len() {
                    let end = (start + limit).min(v.len());
                    pieces.push(Geom::LineString(v[start..end].to_vec()));
                    start = end - 1;
                }
            }
            Geom::Polygon(_) => {
                let m = part.mbr().ok_or_else(|| invalid_gis_data("ST_SUBDIVIDE"))?;
                // A midpoint can approach a reflex corner forever. Cut
                // through an interior vertex near the middle instead, using
                // the other axis when all ordinates lie on the two sides.
                let mid_x = m.minx.midpoint(m.maxx);
                let mid_y = m.miny.midpoint(m.maxy);
                let mut x = None;
                let mut y = None;
                part.for_each_coord(&mut |p| {
                    if p.x > m.minx
                        && p.x < m.maxx
                        && x.is_none_or(|v: f64| (p.x - mid_x).abs() < (v - mid_x).abs())
                    {
                        x = Some(p.x);
                    }
                    if p.y > m.miny
                        && p.y < m.maxy
                        && y.is_none_or(|v: f64| (p.y - mid_y).abs() < (v - mid_y).abs())
                    {
                        y = Some(p.y);
                    }
                });
                let vertical = y.is_none() || (x.is_some() && m.maxx - m.minx >= m.maxy - m.miny);
                let x = x.unwrap_or(mid_x);
                let y = y.unwrap_or(mid_y);
                let boxes = if vertical {
                    [(x, m.miny, m.maxx, m.maxy), (m.minx, m.miny, x, m.maxy)]
                } else {
                    [(m.minx, y, m.maxx, m.maxy), (m.minx, m.miny, m.maxx, y)]
                };
                for (l, b, r, t) in boxes {
                    let rect = Geom::Polygon(vec![vec![
                        Coord { x: l, y: b },
                        Coord { x: r, y: b },
                        Coord { x: r, y: t },
                        Coord { x: l, y: t },
                        Coord { x: l, y: b },
                    ]]);
                    let cut = operate("ST_INTERSECTION", &part, Some(&rect))?;
                    let count = constructive::vertex_count(&cut);
                    total = total.saturating_add(count);
                    if total > 4_194_304 {
                        return Err(failure("ST_Subdivide exceeded workspace limit"));
                    }
                    charge.add_non_spillable(count * 32)?;
                    // A coincident clipping edge may also emit isolated
                    // lines. The neighboring polygon already owns them.
                    match cut {
                        Geom::GeometryCollection(parts) => stack.extend(
                            parts
                                .into_iter()
                                .filter(|g| g.dimension() == Some(2))
                                .map(|g| (g, depth + 1)),
                        ),
                        _ if cut.dimension() == Some(2) => stack.push((cut, depth + 1)),
                        _ => {}
                    }
                }
            }
            Geom::Point(_) => unreachable!(),
        }
    }
    Ok(Geom::GeometryCollection(pieces))
}

api!(Proj, "WB_PROJ_LIBRARY",
    proj_context_create: () -> Ptr,
    proj_context_destroy: (Ptr) -> Ptr,
    proj_create_crs_to_crs: (Ptr, *const c_char, *const c_char, Ptr) -> Ptr,
    proj_normalize_for_visualization: (Ptr, Ptr) -> Ptr,
    proj_destroy: (Ptr) -> Ptr,
    proj_trans_generic: (Ptr, i32, *mut f64, usize, usize, *mut f64, usize, usize,
                         *mut f64, usize, usize, *mut f64, usize, usize) -> usize,
);

pub(super) mod pipeline;

pub(super) fn proj_enabled() -> bool {
    std::env::var_os("WB_PROJ_LIBRARY").is_some()
}
struct Projection {
    api: &'static Proj,
    ctx: Ptr,
    p: Ptr,
}
impl Drop for Projection {
    fn drop(&mut self) {
        // SAFETY: the normalized projection is unique to this context.
        unsafe {
            if !self.p.is_null() {
                (self.api.proj_destroy)(self.p);
            }
            (self.api.proj_context_destroy)(self.ctx);
        }
    }
}

fn crs(d: &crate::engine::geo::srs::SrsDefinition) -> Result<CString, QueryError> {
    if d.organization.as_deref() != Some("EPSG")
        || d.organization_coordsys_id != Some(d.id)
        || d.angular_unit
            .is_some_and(|u| (u.radians_per_unit.to_degrees() - 1.).abs() > 1e-10)
    {
        return Err(failure(
            "ST_Transform requires EPSG CRS with degree or projected axes",
        ));
    }
    Ok(CString::new(format!("EPSG:{}", d.id)).unwrap())
}

pub(super) fn transform(g: &mut Geometry, target: u32) -> Result<(), QueryError> {
    use crate::engine::geo::srs::{require, AxisOrder};
    let source = require(g.srid, "ST_TRANSFORM")?;
    let dest = require(target, "ST_TRANSFORM")?;
    let from = crs(source)?;
    let to = crs(dest)?;
    transform_pair(
        g,
        from,
        to,
        source.axis_order == AxisOrder::LatLong,
        dest.axis_order == AxisOrder::LatLong,
    )
}
pub(super) fn local_projection(
    g: &mut Geometry,
    epsg: u32,
    inverse: bool,
) -> Result<(), QueryError> {
    let wgs = CString::new("EPSG:4326").unwrap();
    let metric = CString::new(format!("EPSG:{epsg}")).unwrap();
    if inverse {
        transform_pair(g, metric, wgs, false, true)
    } else {
        transform_pair(g, wgs, metric, true, false)
    }
}
fn transform_pair(
    g: &mut Geometry,
    from: CString,
    to: CString,
    swap_in: bool,
    swap_out: bool,
) -> Result<(), QueryError> {
    let api = Proj::get()?;
    let _charge = constructive::reserve("ST_TRANSFORM", constructive::vertex_count(&g.geom))?;
    let mut projection = Projection::new(api)?;
    projection.pair(&from, &to)?;
    projection.apply(g, swap_in, swap_out, 1, None, "ST_TRANSFORM")
}

impl Projection {
    fn new(api: &'static Proj) -> Result<Self, QueryError> {
        // SAFETY: the context is private to this operation and freed by Drop.
        let ctx = unsafe { (api.proj_context_create)() };
        if ctx.is_null() {
            return Err(failure("PROJ initialization failed"));
        }
        Ok(Self {
            api,
            ctx,
            p: null_mut(),
        })
    }

    fn pair(&mut self, from: &CString, to: &CString) -> Result<(), QueryError> {
        // SAFETY: both definitions live through the call and are NUL-terminated.
        self.p = unsafe {
            (self.api.proj_create_crs_to_crs)(self.ctx, from.as_ptr(), to.as_ptr(), null_mut())
        };
        if self.p.is_null() {
            return Err(failure("PROJ cannot resolve this CRS pair"));
        }
        self.normalize(true)
    }

    fn normalize(&mut self, required: bool) -> Result<(), QueryError> {
        // SAFETY: p is owned by this context. Keep the raw operation when
        // PROJ cannot normalize a user-defined pipeline with no CRS metadata.
        unsafe {
            let normalized = (self.api.proj_normalize_for_visualization)(self.ctx, self.p);
            if normalized.is_null() {
                if required {
                    return Err(failure("PROJ axis normalization failed"));
                }
            } else if normalized != self.p {
                (self.api.proj_destroy)(self.p);
                self.p = normalized;
            }
        }
        Ok(())
    }

    fn apply(
        &self,
        g: &mut Geometry,
        swap_in: bool,
        swap_out: bool,
        direction: i32,
        sql: Option<&pipeline::OperationApi>,
        name: &str,
    ) -> Result<(), QueryError> {
        let mut status = Ok(());
        // SAFETY: p is a live, initialized operation. The x and y buffers
        // are distinct and each contains exactly one writable double.
        unsafe {
            let radians_in = sql.is_some_and(|a| (a.angular_input)(self.p, direction) != 0);
            let radians_out = sql.is_some_and(|a| (a.angular_output)(self.p, direction) != 0);
            if let Some(a) = sql {
                (a.errno_reset)(self.p);
            }
            g.geom.for_each_coord_mut(&mut |c| {
                if status.is_err() {
                    return;
                }
                status = crate::engine::cancel::check_cancelled();
                if status.is_err() {
                    return;
                }
                if swap_in {
                    std::mem::swap(&mut c.x, &mut c.y);
                }
                if radians_in {
                    c.x = c.x.to_radians();
                    c.y = c.y.to_radians();
                }
                let count = (self.api.proj_trans_generic)(
                    self.p,
                    direction,
                    &mut c.x,
                    8,
                    1,
                    &mut c.y,
                    8,
                    1,
                    null_mut(),
                    0,
                    0,
                    null_mut(),
                    0,
                    0,
                );
                if radians_out {
                    c.x = c.x.to_degrees();
                    c.y = c.y.to_degrees();
                }
                if count != 1
                    || !c.x.is_finite()
                    || !c.y.is_finite()
                    || sql.is_some_and(|a| (a.errno)(self.p) != 0)
                {
                    status = Err(invalid_gis_data(name));
                }
                if swap_out {
                    std::mem::swap(&mut c.x, &mut c.y);
                }
            });
        }
        status
    }
}

macro_rules! symbol {
        ($w:ident,$name:ident, ($($ty:ty),*) $(-> $ret:ty)?) => {
            *$w.api._library.get::<unsafe extern "C" fn($($ty),*) $(-> $ret)?>(concat!(stringify!($name),"\0").as_bytes())
                .map_err(|_|failure(concat!("GEOS library lacks ",stringify!($name))))?
        }
    }

pub(super) mod analysis;

// Resolve optional symbols per operation. An older library can still run
// overlays even when it lacks a newer detail or precision API.
// Return the GEOS result directly to the partition scatterer. Converting
// the entire result to a SQL value here would force a second WKB read.
pub(super) fn coverage(
    op: &str,
    g: &Geom,
    tolerance: f64,
    flag: i32,
) -> Result<Option<Geom>, QueryError> {
    let mut w = workspace(op, g, None)?;
    let ctx = w.ctx;
    // SAFETY: all pointers are owned by the current GEOS workspace.
    unsafe {
        w.out = match op {
            "ST_COVERAGEEDGES" => {
                (symbol!(w,GEOSCoverageEdges_r,(Ptr,Ptr,i32)->Ptr))(ctx, w.a, flag)
            }
            "ST_COVERAGESIMPLIFY" => (symbol!(w,GEOSCoverageSimplifyVW_r,(Ptr,Ptr,f64,i32)->Ptr))(
                ctx, w.a, tolerance, flag,
            ),
            "ST_COVERAGEUNION" | "ST_COVERAGEINVALIDEDGES" => {
                let valid = (symbol!(w,GEOSCoverageIsValid_r,(Ptr,Ptr,f64,*mut Ptr)->i32))(
                    ctx, w.a, tolerance, &mut w.out,
                );
                if valid != 0 && valid != 1 {
                    return Err(invalid_gis_data(op));
                }
                if op == "ST_COVERAGEINVALIDEDGES" {
                    if valid == 1 {
                        return Ok(None);
                    }
                    return result(op, w).map(Some);
                }
                if valid == 0 {
                    return Err(failure(
                        "ST_CoverageUnion requires a valid polygon coverage",
                    ));
                }
                if !w.out.is_null() {
                    (w.api.GEOSGeom_destroy_r)(ctx, w.out);
                    w.out = null_mut();
                }
                (symbol!(w,GEOSCoverageUnion_r,(Ptr,Ptr)->Ptr))(ctx, w.a)
            }
            _ => return Err(invalid_gis_data(op)),
        };
    }
    result(op, w).map(Some)
}

pub(super) fn build_area(g: &Geom) -> Result<Geom, QueryError> {
    let mut w = workspace("ST_BUILDAREA", g, None)?;
    // SAFETY: the workspace owns both input and newly allocated result.
    unsafe {
        w.out = (symbol!(w,GEOSBuildArea_r,(Ptr,Ptr)->Ptr))(w.ctx, w.a);
    }
    result("ST_BUILDAREA", w)
}

pub(super) fn split_at_cut(g: &Geom, blade: &Geom) -> Result<Geom, QueryError> {
    let mut w = workspace("ST_WRAPX", g, Some(blade))?;
    // SAFETY: the blade and input are distinct objects owned by w.
    unsafe {
        w.out = (symbol!(w,GEOSSplit_r,(Ptr,Ptr,Ptr)->Ptr))(w.ctx, w.a, w.b);
    }
    result("ST_WRAPX", w)
}

pub(super) fn clip_rect(g: &Geom, b: Mbr) -> Result<Option<Geom>, QueryError> {
    let mut w = workspace("ST_CLIPBYBOX2D", g, None)?;
    // SAFETY: the input and clip output live in this GEOS context.
    unsafe {
        w.out = (symbol!(w,GEOSClipByRect_r,(Ptr,Ptr,f64,f64,f64,f64)->Ptr))(
            w.ctx, w.a, b.minx, b.miny, b.maxx, b.maxy,
        );
    }
    // A failed clip (for example a self-intersecting input polygon)
    // has SQL NULL semantics. Missing symbols and cancellation still error.
    crate::engine::cancel::check_cancelled()?;
    if w.out.is_null() {
        return Ok(None);
    }
    result("ST_CLIPBYBOX2D", w).map(Some)
}

pub(super) fn advanced(
    op: &str,
    a: &Geometry,
    b: Option<&Geom>,
    tolerance: f64,
    flag: i32,
) -> Result<Value, QueryError> {
    if tolerance < 0. && op != "ST_BUFFERSPHEROID" {
        return Err(invalid_gis_data(op));
    }
    let mut w = workspace(op, &a.geom, b)?;
    let ctx = w.ctx;
    // SAFETY: all signatures match geos_c.h. Resolve every destructor
    // before acquiring a resource. Keep the context alive through cleanup.
    unsafe {
        w.out = match op {
            "ST_NODE" => (symbol!(w,GEOSNode_r,(Ptr,Ptr)->Ptr))(ctx, w.a),
            "ST_SPLIT" => (symbol!(w,GEOSSplit_r,(Ptr,Ptr,Ptr)->Ptr))(ctx, w.a, w.b),
            "ST_POLYGONIZE" => {
                (symbol!(w,GEOSPolygonize_r,(Ptr,*const Ptr,u32)->Ptr))(ctx, &w.a, 1)
            }
            "ST_BUFFERSPHEROID" => {
                (symbol!(w,GEOSBuffer_r,(Ptr,Ptr,f64,i32)->Ptr))(ctx, w.a, tolerance, flag)
            }
            "ST_MAKEVALID" => {
                let destroy = symbol!(w, GEOSMakeValidParams_destroy_r, (Ptr, Ptr));
                let method = symbol!(w,GEOSMakeValidParams_setMethod_r,(Ptr,Ptr,i32)->i32);
                let keep = symbol!(w,GEOSMakeValidParams_setKeepCollapsed_r,(Ptr,Ptr,i32)->i32);
                let make = symbol!(w,GEOSMakeValidWithParams_r,(Ptr,Ptr,Ptr)->Ptr);
                let params = (symbol!(w,GEOSMakeValidParams_create_r,(Ptr)->Ptr))(ctx);
                if params.is_null() {
                    return Err(failure("GEOS parameter creation failed"));
                }
                let out = if method(ctx, params, 1) != 0 && keep(ctx, params, flag) != 0 {
                    make(ctx, w.a, params)
                } else {
                    null_mut()
                };
                destroy(ctx, params);
                out
            }
            "ST_LINEMERGE" => {
                let merge = if flag == 0 {
                    symbol!(w,GEOSLineMerge_r,(Ptr,Ptr)->Ptr)
                } else {
                    symbol!(w,GEOSLineMergeDirected_r,(Ptr,Ptr)->Ptr)
                };
                merge(ctx, w.a)
            }
            "ST_SIMPLIFYPRESERVETOPOLOGY" => {
                (symbol!(w,GEOSTopologyPreserveSimplify_r,(Ptr,Ptr,f64)->Ptr))(ctx, w.a, tolerance)
            }
            "ST_REDUCEPRECISION" => {
                (symbol!(w,GEOSGeom_setPrecision_r,(Ptr,Ptr,f64,i32)->Ptr))(ctx, w.a, tolerance, 0)
            }
            "ST_REMOVEREPEATEDPOINTS" => {
                (symbol!(w,GEOSRemoveRepeatedPoints_r,(Ptr,Ptr,f64)->Ptr))(ctx, w.a, tolerance)
            }
            "ST_SNAP" => (symbol!(w,GEOSSnap_r,(Ptr,Ptr,Ptr,f64)->Ptr))(ctx, w.a, w.b, tolerance),
            "ST_CLOSESTPOINT" | "ST_SHORTESTLINE" => {
                if a.geom.is_empty() || b.is_none_or(Geom::is_empty) {
                    return Ok(Value::Null);
                }
                let destroy = symbol!(w, GEOSCoordSeq_destroy_r, (Ptr, Ptr));
                let xy = symbol!(w,GEOSCoordSeq_getXY_r,(Ptr,Ptr,u32,*mut f64,*mut f64)->i32);
                let seq = (symbol!(w,GEOSNearestPoints_r,(Ptr,Ptr,Ptr)->Ptr))(ctx, w.a, w.b);
                if seq.is_null() {
                    return Err(invalid_gis_data(op));
                }
                let mut pts = [Coord { x: 0., y: 0. }; 2];
                let ok = pts
                    .iter_mut()
                    .enumerate()
                    .all(|(i, p)| xy(ctx, seq, i as u32, &mut p.x, &mut p.y) != 0);
                destroy(ctx, seq);
                if !ok {
                    return Err(invalid_gis_data(op));
                }
                return geom_to_value(Geometry::new(
                    a.srid,
                    if op == "ST_CLOSESTPOINT" {
                        Geom::Point(pts[0])
                    } else {
                        Geom::LineString(pts.to_vec())
                    },
                ));
            }
            "ST_ISVALIDDETAIL" | "ST_ISVALIDREASON" | "ST_ISSIMPLEDETAIL" => {
                return validity(op, w, a.srid, flag, true);
            }
            _ => return Err(invalid_gis_data(op)),
        }
    }
    geom_to_value(Geometry::new(a.srid, result(op, w)?))
}

fn validity(
    op: &str,
    mut w: Workspace,
    srid: u32,
    flag: i32,
    include_location: bool,
) -> Result<Value, QueryError> {
    let ctx = w.ctx;
    // SAFETY: GEOS owns the diagnostic string until GEOSFree_r. The
    // workspace owns the optional location even when it is not returned.
    unsafe {
        let mut reason = null_mut();
        let simple = op == "ST_ISSIMPLEDETAIL";
        let ok = if simple {
            (symbol!(w,GEOSisSimpleDetail_r,(Ptr,Ptr,i32,*mut Ptr)->c_char))(
                ctx, w.a, flag, &mut w.out,
            )
        } else {
            (symbol!(w,GEOSisValidDetail_r,(Ptr,Ptr,i32,*mut *mut c_char,*mut Ptr)->c_char))(
                ctx,
                w.a,
                flag,
                &mut reason,
                &mut w.out,
            )
        };
        let reason = if !reason.is_null() {
            let s = std::ffi::CStr::from_ptr(reason)
                .to_string_lossy()
                .into_owned();
            (w.api.GEOSFree_r)(ctx, reason.cast());
            Some(s)
        } else {
            None
        };
        if !matches!(ok, 0 | 1) {
            return Err(invalid_gis_data(op));
        }
        if op == "ST_ISVALID" {
            return Ok(Value::Int(i64::from(ok)));
        }
        let location = if !include_location || w.out.is_null() {
            None
        } else {
            Some(result(op, w)?)
        };
        if op == "ST_ISVALIDREASON" {
            let mut text = reason.unwrap_or_else(|| "Valid Geometry".into());
            if let Some(Geom::Point(p)) = location {
                text.push_str(&format!("[{} {}]", p.x, p.y));
            }
            return Ok(Value::String(text));
        }
        let key = if simple { "simple" } else { "valid" };
        let obj = serde_json::json!({(key):ok==1,"reason":reason,"location":location.as_ref().map(write_wkt),"srid":srid});
        return Ok(Value::Json(crate::engine::json::from_serde(&obj)));
    }
}

pub(super) fn grid_overlay(op: &str, a: &Geom, b: &Geom, grid: f64) -> Result<Geom, QueryError> {
    let name = match op {
        "ST_INTERSECTION" => "GEOSIntersectionPrec_r",
        "ST_DIFFERENCE" => "GEOSDifferencePrec_r",
        "ST_SYMDIFFERENCE" => "GEOSSymDifferencePrec_r",
        "ST_UNION" => "GEOSUnionPrec_r",
        _ => return Err(invalid_gis_data(op)),
    };
    let mut w = workspace(op, a, Some(b))?;
    // SAFETY: the four reentrant precision overlays share this signature.
    unsafe {
        let f = w
            .api
            ._library
            .get::<unsafe extern "C" fn(Ptr, Ptr, Ptr, f64) -> Ptr>(name.as_bytes())
            .map_err(|_| failure(&format!("GEOS library lacks {name}")))?;
        w.out = f(w.ctx, w.a, w.b, grid);
    }
    result(op, w)
}

// GEOS 3.15 accepts one pointer per original edge. Borrow the children
// of a single collection so all handles share a context and lifetime.
pub(super) fn spanning_tree(g: &Geom) -> Result<Vec<usize>, QueryError> {
    const OP: &str = "ST_MinimumSpanningTree";
    let Geom::GeometryCollection(parts) = g else {
        return Err(invalid_gis_data(OP));
    };
    let count = i32::try_from(parts.len()).map_err(|_| failure("Too many spatial window rows"))?;
    if count == 0 {
        return Ok(Vec::new());
    }
    let mut w = workspace(OP, g, None)?;
    let ctx = w.ctx;
    let mut edges = Vec::with_capacity(parts.len());
    // SAFETY: the collection owns every child until Workspace drops.
    // GEOS allocates exactly count size_t values on success. Transfer
    // ownership to Workspace before any cancellation or error return.
    unsafe {
        let get = symbol!(w,GEOSGetGeometryN_r,(Ptr,Ptr,i32)->Ptr);
        let tree = symbol!(w,GEOSMinimumSpanningTree_r,(Ptr,*const Ptr,u32)->*mut usize);
        for i in 0..count {
            if i % 1024 == 0 {
                crate::engine::cancel::check_cancelled()?;
            }
            let edge = get(ctx, w.a, i);
            if edge.is_null() {
                return Err(invalid_gis_data(OP));
            }
            edges.push(edge);
        }
        let ids = tree(ctx, edges.as_ptr(), count as u32);
        if ids.is_null() {
            return Err(invalid_gis_data(OP));
        }
        w.bytes = ids.cast();
        crate::engine::cancel::check_cancelled()?;
        let result = std::slice::from_raw_parts(ids, parts.len());
        if result.iter().any(|id| *id > parts.len()) {
            return Err(failure("Invalid GEOS tree ID"));
        }
        Ok(result.to_vec())
    }
}

// The cluster object owns the member lists. Read them before releasing
// the context and leave unassigned observations as SQL NULL (noise).
pub(super) fn clusters(
    g: &Geom,
    eps: f64,
    min: u32,
    count: usize,
) -> Result<Vec<Option<usize>>, QueryError> {
    clusters_wkb(|| write_wkb(g), eps, min, count)
}
pub(super) fn clusters_wkb(
    input: impl FnOnce() -> Vec<u8>,
    eps: f64,
    min: u32,
    count: usize,
) -> Result<Vec<Option<usize>>, QueryError> {
    let w = workspace_input("ST_ClusterDBSCAN", input, None)?;
    let ctx = w.ctx;
    let mut ids = vec![None; count];
    // SAFETY: use only indices below the reported cluster count and copy
    // no more member IDs than the input cardinality.
    unsafe {
        let destroy = symbol!(w, GEOSClusterInfo_destroy_r, (Ptr, Ptr));
        let len = symbol!(w,GEOSClusterInfo_getNumClusters_r,(Ptr,Ptr)->usize);
        let size = symbol!(w,GEOSClusterInfo_getClusterSize_r,(Ptr,Ptr,usize)->usize);
        let members =
            symbol!(w,GEOSClusterInfo_getInputsForClusterN_r,(Ptr,Ptr,usize)->*const usize);
        let c = (symbol!(w,GEOSClusterDBSCAN_r,(Ptr,Ptr,f64,u32)->Ptr))(ctx, w.a, eps, min);
        if c.is_null() {
            return Err(invalid_gis_data("ST_ClusterDBSCAN"));
        }
        let r = (|| {
            let n = len(ctx, c);
            if n > count {
                return Err(failure("Invalid GEOS cluster count"));
            }
            for i in 0..n {
                crate::engine::cancel::check_cancelled()?;
                let m = size(ctx, c, i);
                let ptr = members(ctx, c, i);
                if ptr.is_null() || m > count {
                    return Err(failure("Invalid GEOS cluster members"));
                }
                for &k in std::slice::from_raw_parts(ptr, m) {
                    *ids.get_mut(k)
                        .ok_or_else(|| failure("Invalid GEOS cluster index"))? = Some(i);
                }
            }
            Ok(())
        })();
        destroy(ctx, c);
        r?;
    }
    Ok(ids)
}

pub(super) fn clean(g: &Geom, gap: f64, snap: f64, mode: i32) -> Result<Geom, QueryError> {
    let mut w = workspace("ST_CoverageClean", g, None)?;
    let ctx = w.ctx;
    // SAFETY: resolve every required function before allocating params.
    unsafe {
        let destroy = symbol!(w, GEOSCoverageCleanParams_destroy_r, (Ptr, Ptr));
        let setgap = symbol!(w,GEOSCoverageCleanParams_setGapMaximumWidth_r,(Ptr,Ptr,f64)->i32);
        let setsnap = symbol!(w,GEOSCoverageCleanParams_setSnappingDistance_r,(Ptr,Ptr,f64)->i32);
        let strategy =
            symbol!(w,GEOSCoverageCleanParams_setOverlapMergeStrategy_r,(Ptr,Ptr,i32)->i32);
        let clean = symbol!(w,GEOSCoverageCleanWithParams_r,(Ptr,Ptr,Ptr)->Ptr);
        let p = (symbol!(w,GEOSCoverageCleanParams_create_r,(Ptr)->Ptr))(ctx);
        if p.is_null() {
            return Err(failure("GEOS parameter creation failed"));
        }
        if setgap(ctx, p, gap) != 0
            && (snap == -1. || setsnap(ctx, p, snap) != 0)
            && strategy(ctx, p, mode) != 0
        {
            w.out = clean(ctx, w.a, p);
        }
        destroy(ctx, p);
    }
    result("ST_CoverageClean", w)
}
// Native operations with typed empty results. Reading their WKB directly
// preserves empty lines, polygons and the two groups returned by SharedPaths.
pub(super) fn shape(
    op: &str,
    a: &Geometry,
    b: Option<&Geom>,
    tolerance: f64,
    flag: i32,
) -> Result<Value, QueryError> {
    let mut w = workspace(op, &a.geom, b)?;
    let ctx = w.ctx;
    // SAFETY: All signatures follow geos_c.h. The workspace owns inputs,
    // results and the WKB buffer, including every error and cancellation exit.
    unsafe {
        w.out = match op {
            "ST_ORIENTEDENVELOPE" => {
                (symbol!(w,GEOSMinimumRotatedRectangle_r,(Ptr,Ptr)->Ptr))(ctx, w.a)
            }
            // Polygon interiors constrain the hull. The generic variant
            // treats ring vertices as independent sites and can cut holes.
            "ST_CONCAVEHULL" if matches!(&a.geom, Geom::Polygon(_) | Geom::MultiPolygon(_)) => {
                (symbol!(w,GEOSConcaveHullOfPolygons_r,(Ptr,Ptr,f64,u32,u32)->Ptr))(
                    ctx,
                    w.a,
                    tolerance,
                    0,
                    flag as u32,
                )
            }
            "ST_CONCAVEHULL" => (symbol!(w,GEOSConcaveHull_r,(Ptr,Ptr,f64,u32)->Ptr))(
                ctx,
                w.a,
                tolerance,
                flag as u32,
            ),
            "ST_DELAUNAYTRIANGLES" => {
                (symbol!(w,GEOSDelaunayTriangulation_r,(Ptr,Ptr,f64,i32)->Ptr))(
                    ctx, w.a, tolerance, flag,
                )
            }
            "ST_TRIANGULATEPOLYGON" => {
                (symbol!(w,GEOSConstrainedDelaunayTriangulation_r,(Ptr,Ptr)->Ptr))(ctx, w.a)
            }
            "ST_VORONOIPOLYGONS" | "ST_VORONOILINES" => {
                if constructive::vertex_count(&a.geom) < 2 {
                    return geom_to_value(Geometry::new(
                        a.srid,
                        Geom::GeometryCollection(Vec::new()),
                    ));
                }
                (symbol!(w,GEOSVoronoiDiagram_r,(Ptr,Ptr,Ptr,f64,i32)->Ptr))(
                    ctx, w.a, w.b, tolerance, flag,
                )
            }
            "ST_SHAREDPATHS" => (symbol!(w,GEOSSharedPaths_r,(Ptr,Ptr,Ptr)->Ptr))(ctx, w.a, w.b),
            "ST_NORMALIZE" => {
                if (symbol!(w,GEOSNormalize_r,(Ptr,Ptr)->i32))(ctx, w.a) != 0 {
                    return Err(invalid_gis_data(op));
                }
                // GEOS normalizes in place. Transfer ownership exactly once.
                std::mem::replace(&mut w.a, null_mut())
            }
            "ST_MINIMUMCLEARANCE" => {
                let mut distance = 0.;
                let status = (symbol!(w,GEOSMinimumClearance_r,(Ptr,Ptr,*mut f64)->i32))(
                    ctx,
                    w.a,
                    &mut distance,
                );
                crate::engine::cancel::check_cancelled()?;
                if status != 0 || distance.is_nan() || distance < 0. {
                    return Err(invalid_gis_data(op));
                }
                return Ok(Value::Double(distance));
            }
            "ST_MINIMUMCLEARANCELINE" => {
                (symbol!(w,GEOSMinimumClearanceLine_r,(Ptr,Ptr)->Ptr))(ctx, w.a)
            }
            _ => return Err(invalid_gis_data(op)),
        };
        // Coincident sites can produce a multilinestring containing
        // an empty member. Canonicalize it before XY validation.
        if op == "ST_VORONOILINES" && !w.out.is_null() && (w.api.GEOSisEmpty_r)(ctx, w.out) == 1 {
            return geom_to_value(Geometry::new(a.srid, Geom::MultiLineString(Vec::new())));
        }
    }
    geom_to_value(Geometry::new(a.srid, read_output(op, &mut w)?))
}

pub(super) fn radius_line(
    op: &str,
    a: &Geom,
    boundary: Option<&Geom>,
    tolerance: f64,
) -> Result<(Coord, Coord), QueryError> {
    let mut w = workspace(op, a, boundary)?;
    // SAFETY: GEOS returns a newly allocated line. The workspace owns
    // the optional boundary, the input and the resulting line.
    unsafe {
        w.out = if op == "ST_MAXIMUMINSCRIBEDCIRCLE"
            && matches!(a, Geom::Polygon(_) | Geom::MultiPolygon(_))
        {
            (symbol!(w,GEOSMaximumInscribedCircle_r,(Ptr,Ptr,f64)->Ptr))(w.ctx, w.a, tolerance)
        } else {
            (symbol!(w,GEOSLargestEmptyCircle_r,(Ptr,Ptr,Ptr,f64)->Ptr))(w.ctx, w.a, w.b, tolerance)
        };
    }
    let Geom::LineString(line) = read_output(op, &mut w)? else {
        return Err(invalid_gis_data(op));
    };
    let [center, nearest] = line.as_slice() else {
        return Err(invalid_gis_data(op));
    };
    Ok((*center, *nearest))
}
