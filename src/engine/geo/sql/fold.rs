//! XY operations shared by spatial aggregates and the binary line constructor.
use super::*;

/// Retain the first nonempty contribution's kind across partial merges.
/// Only an incoming line may elide its shared first vertex.
#[derive(Default, Clone)]
pub(crate) struct LineBuilder {
    coords: Vec<Coord>,
    starts_line: bool,
}

impl LineBuilder {
    fn append(&mut self, pts: &[Coord], line: bool) -> Result<(), QueryError> {
        if pts.is_empty() {
            return Ok(());
        }
        if self.coords.is_empty() {
            self.starts_line = line;
        }
        let skip = usize::from(line && self.coords.last() == pts.first());
        let n = self.coords.len().saturating_add(pts.len() - skip);
        constructive::check_vertices("ST_MakeLine", n)?;
        self.coords.extend_from_slice(&pts[skip..]);
        Ok(())
    }

    pub(crate) fn add(&mut self, geom: &Geom) -> Result<(), QueryError> {
        match geom {
            Geom::Point(p) => self.append(std::slice::from_ref(p), false),
            Geom::MultiPoint(v) => self.append(v, false),
            Geom::LineString(v) => self.append(v, true),
            Geom::MultiLineString(lines) => {
                for (i, line) in lines.iter().enumerate() {
                    if i % 1024 == 0 {
                        crate::engine::cancel::check_cancelled()?;
                    }
                    self.append(line, true)?;
                }
                Ok(())
            }
            _ => Err(invalid_gis_data("ST_MakeLine")),
        }
    }

    pub(crate) fn merge(&mut self, other: Self) -> Result<(), QueryError> {
        self.append(&other.coords, other.starts_line)
    }
    pub(crate) fn heap_bytes(&self) -> usize {
        self.coords.capacity() * std::mem::size_of::<Coord>()
    }
    pub(crate) fn finish(self) -> Result<Geom, QueryError> {
        if self.coords.len() == 1 {
            return Err(geo_err(crate::error::catalog::ER_WRONG_ARGUMENTS,
                "ST_MakeLine cannot represent a single-vertex LINESTRING. At least two coordinates are required."));
        }
        Ok(Geom::LineString(self.coords))
    }
}

/// Keep the running geometry in external XY order while calling GEOS.
pub(crate) fn union_step(left: Geom, right: Geom) -> Result<Geom, QueryError> {
    if left.is_empty() {
        return Ok(right);
    }
    if right.is_empty() {
        return Ok(left);
    }
    let count =
        constructive::vertex_count(&left).saturating_add(constructive::vertex_count(&right));
    let _work = constructive::reserve("ST_MemUnion", count)?;
    let result = native::operate("ST_UNION", &left, Some(&right))?;
    constructive::check_vertices("ST_MemUnion", constructive::vertex_count(&result))?;
    Ok(result)
}
pub(crate) fn input(value: &Value, union: bool) -> Result<Option<Geometry>, QueryError> {
    let _work = geometry_workspace(std::slice::from_ref(value), 6)?;
    let name = if union { "ST_MemUnion" } else { "ST_MakeLine" };
    let mut g = geom_value(value, name)?;
    if !union
        && !matches!(
            g.geom,
            Geom::Point(_) | Geom::LineString(_) | Geom::MultiPoint(_) | Geom::MultiLineString(_)
        )
    {
        // PostGIS's set variant filters non-linework before the SRID check.
        return Ok(None);
    }
    constructive::check_vertices(name, constructive::vertex_count(&g.geom))?;
    if union {
        planar::external_axes(&mut g)?;
    }
    Ok(Some(g))
}

pub(crate) fn output(mut g: Geometry, union: bool) -> Result<Value, QueryError> {
    crate::engine::cancel::check_cancelled()?;
    if union {
        planar::external_axes(&mut g)?;
    }
    geom_to_value(g)
}
