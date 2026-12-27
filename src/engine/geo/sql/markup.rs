//! External XY representations. XML is exchanged as geometry fragments.
use super::*;
use crate::engine::cancel::check_cancelled;
use crate::engine::executor::mem_budget::ScopedCharge;
use Geom::*;
mod marc;
mod parse;
mod summary;
mod text;
mod x3d;
mod xml;

type ResultOf<T> = Result<T, QueryError>;

fn bad(msg: impl Into<String>) -> QueryError {
    geo_err(crate::error::catalog::ER_WRONG_ARGUMENTS, msg)
}
fn limit() -> QueryError {
    geo_err(
        crate::error::catalog::ER_DATA_OUT_OF_RANGE,
        "Spatial markup exceeds the output limit",
    )
}
fn string<'a>(v: &'a Value, op: &str) -> ResultOf<&'a str> {
    match v {
        Value::Bytes(b) => std::str::from_utf8(b).ok(),
        _ => crate::types::value_str(v),
    }
    .ok_or_else(|| bad(format!("{op} expects UTF-8 text")))
}
fn option(v: Option<&Value>, op: &str, default: i32) -> ResultOf<i32> {
    match v {
        None | Some(Value::Null) => Ok(default),
        Some(v) => integer_option(v, op),
    }
}

// Charge capacity before growth. Repeated namespace prefixes and ids can
// make the output much larger than the input geometry.
struct Output {
    s: String,
    charge: ScopedCharge,
    max: usize,
    precision: u32,
}
impl Output {
    fn new(precision: i32) -> Self {
        Self {
            s: String::new(),
            charge: ScopedCharge::new(0),
            max: crate::engine::sysvar::builtin::connection::max_allowed_packet_bytes() as usize,
            precision: precision.clamp(0, 24) as u32,
        }
    }
    fn reserve(&mut self, n: usize) -> ResultOf<()> {
        let needed = self.s.len().checked_add(n).ok_or_else(limit)?;
        if needed > self.max {
            return Err(limit());
        }
        let cap = self.s.capacity();
        if needed > cap {
            check_cancelled()?;
            let size = needed.max(cap.saturating_mul(2)).max(128).min(self.max);
            self.charge.add_non_spillable(size - cap)?;
            self.s
                .try_reserve_exact(size - self.s.len())
                .map_err(|_| limit())?;
        }
        Ok(())
    }
    fn push(&mut self, s: &str) -> ResultOf<()> {
        self.reserve(s.len())?;
        self.s.push_str(s);
        Ok(())
    }
    fn number(&mut self, v: f64) -> ResultOf<()> {
        if !v.is_finite() {
            return Err(bad("Spatial coordinate overflow"));
        }
        if self.max - self.s.len() < 32 {
            let mut buf = String::new();
            planar::ewkt::number(&mut buf, v, self.precision);
            self.push(&buf)
        } else {
            self.reserve(32)?;
            planar::ewkt::number(&mut self.s, v, self.precision);
            Ok(())
        }
    }
    fn finish(self) -> ResultOf<Value> {
        check_cancelled()?;
        Ok(Value::String(self.s))
    }
}

pub(super) fn eval(op: &str, args: &[Value]) -> ResultOf<Value> {
    check_cancelled()?;
    if op == "ST_SUMMARY" {
        let _input = geometry_workspace(args, 5)?;
        return summary::summary(one_geom(op, args)?);
    }
    if matches!(
        op,
        "ST_GEOMFROMMARC21" | "ST_GEOMFROMKML" | "ST_GEOMFROMGML"
    ) {
        return parse::import(op, args);
    }
    // The versioned GML signature starts with an integer. The unversioned
    // geometry overload accepts at most precision and flags.
    let versioned = op == "ST_ASGML"
        && args.len() >= 2
        && (matches!(
            args[0],
            Value::Int(_)
                | Value::UInt(_)
                | Value::Float(_)
                | Value::Double(_)
                | Value::Decimal(_)
                | Value::DecimalCompact(..)
                | Value::Decimal128(..)
                | Value::DecimalWide(_)
        ) || matches!(args[1], Value::Geometry(_))
            || args.len() > 3 && matches!(args[0], Value::Null));
    let (v, args) = if versioned {
        let version = integer_option(&args[0], op)?;
        if !matches!(version, 2 | 3) {
            return Err(bad("ST_AsGML supports versions 2 and 3"));
        }
        (version, &args[1..])
    } else {
        if args.len() > 3 {
            return Err(wrong_count(op));
        }
        (2, args)
    };
    if matches!(args[0], Value::Null) {
        return Ok(Value::Null);
    }
    let _input = geometry_workspace(args, 5)?;
    let mut g = if crate::types::value_str(&args[0]).is_some_and(|s| {
        s.trim_start()
            .starts_with(|c: char| c.is_ascii_alphabetic())
            && !s.contains('\0')
    }) {
        geom_value(&planar::eval("ST_GEOMFROMEWKT", &args[..1])?, op)?
    } else {
        geom_value(&args[0], op)?
    };
    if op == "ST_ASKML" && g.srid != 4326 {
        if g.srid == 0 {
            return Err(bad("ST_AsKML requires a known source SRID"));
        }
        g = project(g, 4326, op)?;
    }
    planar::external_axes(&mut g)?;
    match op {
        "ST_ASMARC21" => marc::export(g, args.get(1)),
        "ST_ASX3D" => x3d::export(
            &g,
            option(args.get(1), op, 15)?,
            option(args.get(2), op, 0)?,
        ),
        "ST_ASLATLONTEXT" => text::latlon(&g.geom, args.get(1)),
        "ST_ASSVG" => text::svg(
            &g.geom,
            option(args.get(1), op, 0)? != 0,
            option(args.get(2), op, 15)?,
        ),
        _ => xml::export(op, &g, v, &args[1..]),
    }
}

// Geometry here uses internal axes, as required by both transform paths.
fn project(mut g: Geometry, target: u32, op: &str) -> ResultOf<Geometry> {
    if native::proj_enabled() {
        native::transform(&mut g, target)?;
        g.srid = target;
        validate_geometry_srs(&g, op)?;
        Ok(g)
    } else {
        let v = transform_geometry(op, &[geom_to_value(g)?, Value::Int(i64::from(target))])?;
        geom_value(&v, op)
    }
}
