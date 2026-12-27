//! Explicit PROJ operations and text CRS overloads. Each call has a private
//! offline context. The existing numeric ST_Transform path needs no new ABI.
use super::*;
use crate::engine::geo::srs;

type ResultOf<T> = Result<T, QueryError>;

pub(super) struct OperationApi {
    create: unsafe extern "C" fn(Ptr, *const c_char) -> Ptr,
    is_crs: unsafe extern "C" fn(Ptr) -> i32,
    source_crs: unsafe extern "C" fn(Ptr, Ptr) -> Ptr,
    target_crs: unsafe extern "C" fn(Ptr, Ptr) -> Ptr,
    network: unsafe extern "C" fn(Ptr, i32) -> i32,
    log_level: unsafe extern "C" fn(Ptr, i32) -> i32,
    pub(super) angular_input: unsafe extern "C" fn(Ptr, i32) -> i32,
    pub(super) angular_output: unsafe extern "C" fn(Ptr, i32) -> i32,
    pub(super) errno: unsafe extern "C" fn(Ptr) -> i32,
    pub(super) errno_reset: unsafe extern "C" fn(Ptr) -> i32,
}

impl OperationApi {
    fn has_crs_pair(&self, projection: &Projection) -> bool {
        // SAFETY: each non-null CRS returned for this operation is a new
        // object owned by the caller, even if the other CRS is absent.
        for get in [self.source_crs, self.target_crs] {
            let crs = unsafe { get(projection.ctx, projection.p) };
            if crs.is_null() {
                return false;
            }
            unsafe {
                (projection.api.proj_destroy)(crs);
            }
        }
        true
    }

    fn get(api: &'static Proj) -> ResultOf<&'static Self> {
        static OPS: OnceLock<Result<OperationApi, &'static str>> = OnceLock::new();
        macro_rules! resolve {
            ($sym:literal) => {
                *api._library
                    .get(concat!($sym, "\0").as_bytes())
                    .map_err(|_| concat!("PROJ library lacks ", $sym))?
            };
        }
        // SAFETY: resolve the documented C signatures from the same
        // process-lifetime library that owns the projection context.
        OPS.get_or_init(|| unsafe {
            Ok(Self {
                create: resolve!("proj_create"),
                is_crs: resolve!("proj_is_crs"),
                source_crs: resolve!("proj_get_source_crs"),
                target_crs: resolve!("proj_get_target_crs"),
                network: resolve!("proj_context_set_enable_network"),
                log_level: resolve!("proj_log_level"),
                angular_input: resolve!("proj_angular_input"),
                angular_output: resolve!("proj_angular_output"),
                errno: resolve!("proj_errno"),
                errno_reset: resolve!("proj_errno_reset"),
            })
        })
        .as_ref()
        .map_err(|e| failure(e))
    }
}

fn invalid() -> QueryError {
    geo_err(crate::error::catalog::ER_WRONG_ARGUMENTS,
        "Expected a PROJ definition, CRS identifier or coordinate operation URN without paths or external links")
}

fn text(v: &Value) -> ResultOf<Option<&str>> {
    match v {
        Value::Bytes(b) => std::str::from_utf8(b).map(Some).map_err(|_| invalid()),
        _ => Ok(crate::types::value_str(v)),
    }
}

// Preserve the pre-existing integer conversion for numeric strings and
// prepared parameters, including the built-in Web Mercator conversions.
pub(in crate::engine::geo::sql) fn numeric_target(args: &[Value]) -> bool {
    args.len() == 2
        && match text(&args[1]) {
            Ok(Some(s)) => s.trim().parse::<f64>().is_ok_and(f64::is_finite),
            Ok(None) => true,
            Err(_) => false,
        }
}

fn grid_name(file: &str) -> bool {
    let name = file.strip_prefix('@').unwrap_or(file);
    name == "null"
        || (name.starts_with(|c: char| c.is_ascii_alphanumeric())
            && name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
            && !name.contains(".."))
}

fn definition(input: &str, operation: bool) -> ResultOf<CString> {
    if input.len() > 16384 {
        return Err(invalid());
    }
    let s = input.trim();
    // Accept a bounded PROJ token stream. Files can only be named grids
    // in the server's PROJ search path. No init files, paths or URLs.
    if s.contains('=') {
        let mut found = false;
        let mut steps = 0;
        for (i, token) in s.split_ascii_whitespace().enumerate() {
            let token = token.strip_prefix('+').unwrap_or(token);
            let (key, value) = token.split_once('=').unwrap_or((token, ""));
            if i >= 1024
                || key.is_empty()
                || !key.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_')
                || !value
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || b"+-.,_@".contains(&c))
                || key.eq_ignore_ascii_case("init")
                || key.eq_ignore_ascii_case("file")
                || key.eq_ignore_ascii_case("model")
                || key.eq_ignore_ascii_case("catalog")
            {
                return Err(invalid());
            }
            if key == "step" {
                steps += 1;
                if steps > 128 {
                    return Err(invalid());
                }
            }
            if matches!(key, "grids" | "nadgrids" | "geoidgrids")
                && !value.split(',').all(grid_name)
            {
                return Err(invalid());
            }
            if key == "proj" {
                if value.is_empty() || (!operation && value == "pipeline") {
                    return Err(invalid());
                }
                found = true;
            }
        }
        if !found {
            return Err(invalid());
        }
    } else {
        let allowed = if operation {
            s.starts_with("urn:ogc:def:coordinateOperation:")
                || s.starts_with("urn:ogc:def:coordinateOperation,")
        } else {
            s.starts_with("urn:ogc:def:crs:")
                || s.split_once(':').is_some_and(|(authority, code)| {
                    !authority.is_empty() && !code.is_empty() && !code.contains(':')
                })
        };
        if !allowed
            || !s
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || b"+-.,_:".contains(&c))
        {
            return Err(invalid());
        }
    }
    CString::new(s).map_err(|_| invalid())
}

enum Definition {
    Pair(CString, CString),
    Operation(CString),
}

pub(in crate::engine::geo::sql) fn evaluate(name: &str, args: &[Value]) -> ResultOf<Value> {
    let _input = geometry_workspace(args, 4)?;
    let mut g = geom_value(&args[0], name)?;
    let (def, target) = if name != "ST_TRANSFORM" {
        let operation = definition(text(&args[1])?.ok_or_else(invalid)?, true)?;
        let target = match args.get(2) {
            Some(v) => integer_option(v, name)?.max(0) as u32,
            None => 0,
        };
        srs::require(target, name)?;
        (Definition::Operation(operation), target)
    } else {
        let (from, to) = if args.len() == 2 {
            if g.srid == 0 {
                return Ok(Value::Null);
            }
            (crs(srs::require(g.srid, name)?)?, &args[1])
        } else {
            let from = text(&args[1])?.ok_or_else(|| wrong_count(name))?;
            (definition(from, false)?, &args[2])
        };
        if let Some(to) = text(to)? {
            (Definition::Pair(from, definition(to, false)?), 0)
        } else {
            let target = u32::try_from(integer_option(to, name)?).map_err(|_| {
                geo_err(
                    crate::error::catalog::ER_DATA_OUT_OF_RANGE,
                    "SRID value is out of range",
                )
            })?;
            if target == 0 {
                return Ok(Value::Null);
            }
            (
                Definition::Pair(from, crs(srs::require(target, name)?)?),
                target,
            )
        }
    };
    let api = Proj::get()?;
    let ops = OperationApi::get(api)?;
    let _workspace = constructive::reserve(name, constructive::vertex_count(&g.geom))?;
    let mut projection = Projection::new(api)?;
    // SAFETY: the context is new and not shared. Disable network and
    // library stderr output before parsing any user-supplied definition.
    unsafe {
        (ops.log_level)(projection.ctx, 0);
        (ops.network)(projection.ctx, 0);
    }
    match def {
        Definition::Pair(from, to) => projection.pair(&from, &to)?,
        Definition::Operation(def) => {
            // SAFETY: def is NUL-terminated. Projection owns the resulting
            // operation even when validation or normalization fails.
            unsafe {
                projection.p = (ops.create)(projection.ctx, def.as_ptr());
                if projection.p.is_null() || (ops.is_crs)(projection.p) != 0 {
                    return Err(geo_err(
                        crate::error::catalog::ER_WRONG_ARGUMENTS,
                        "PROJ could not resolve the coordinate operation or its required grids",
                    ));
                }
            }
            // Raw +proj steps already specify the axis order. A standalone
            // conversion URN (e.g. a UTM conversion) can also lack either
            // CRS. Normalizing those objects emits a diagnostic per row.
            if def.as_bytes().starts_with(b"urn:") && ops.has_crs_pair(&projection) {
                projection.normalize(false)?;
            }
        }
    }
    let dir = if name == "ST_INVERSETRANSFORMPIPELINE" {
        -1
    } else {
        1
    };
    let swap_in = crate::engine::geo::internal_axis_swap(g.srid)?;
    let swap_out = crate::engine::geo::internal_axis_swap(target)?;
    projection.apply(&mut g, swap_in, swap_out, dir, Some(ops), name)?;
    g.srid = target;
    crate::engine::cancel::check_cancelled()?;
    geom_to_value(g)
}
