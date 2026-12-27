//! Borrow immutable linear operands across a batch of point-distance tests.
//! Each group shares its last vertex with the next group in the same line.
//! Never introduce an edge between components.
use super::{point_seg_dist, Coord, Geom, Mbr};

const EDGES: usize = 8;
const MAX_GROUPS: usize = 2048;

struct Group<'a> {
    vertices: &'a [Coord],
    bounds: Mbr,
}

/// A bounded accelerator for minimum distance and inclusive radius tests.
/// All retained edges use the scalar distance kernel, including incidence
/// tests and the treatment of zero-length edges.
pub struct LineProbe<'a> {
    groups: Vec<Group<'a>>,
    scale: f64,
}

impl<'a> LineProbe<'a> {
    /// Reserve scratch before allocating. Unsupported shapes and scales
    /// return None so the caller can use the general geometry algorithm.
    pub fn prepare<E>(
        geom: &'a Geom,
        reserve: impl FnOnce(usize) -> Result<(), E>,
        mut check: impl FnMut() -> Result<(), E>,
    ) -> Result<Option<Self>, E> {
        let lines = match geom {
            Geom::LineString(v) => std::slice::from_ref(v),
            Geom::MultiLineString(lines) if lines.len() <= MAX_GROUPS => lines.as_slice(),
            _ => return Ok(None),
        };
        let mut count = 0;
        for line in lines {
            // The generic algorithm treats a singleton as a point.
            if line.len() == 1 {
                return Ok(None);
            }
            count += line.len().saturating_sub(1).div_ceil(EDGES);
            if count > MAX_GROUPS {
                return Ok(None);
            }
        }
        if count < 4 {
            return Ok(None);
        }
        check()?;
        reserve(count * std::mem::size_of::<Group>())?;
        let mut groups = Vec::new();
        if groups.try_reserve_exact(count).is_err() {
            return Ok(None);
        }
        let mut scale = 1.0f64;
        for line in lines {
            for start in (0..line.len().saturating_sub(1)).step_by(EDGES) {
                if groups.len() % 256 == 0 {
                    check()?;
                }
                let vertices = &line[start..(start + EDGES + 1).min(line.len())];
                let mut bounds = Mbr::of_coord(vertices[0]);
                let mut prev = vertices[0];
                for &v in vertices {
                    if !v.x.is_finite() || !v.y.is_finite() {
                        return Ok(None);
                    }
                    scale = scale.max(v.x.abs()).max(v.y.abs());
                    let span = (v.x - prev.x).abs().max((v.y - prev.y).abs());
                    // Stay away from normalization, underflow and overflow
                    // in point_seg_dist. Repeated vertices are exact points.
                    if scale > 1e100 || (span != 0. && span < 1e-100) {
                        return Ok(None);
                    }
                    bounds.expand(v);
                    prev = v;
                }
                groups.push(Group { vertices, bounds });
            }
        }
        Ok(Some(Self { groups, scale }))
    }

    /// Return the exact minimum, or stop on the first witness if a radius
    /// is supplied. An infinite result denotes no witness in radius mode.
    fn search<E>(
        &self,
        p: Coord,
        radius: Option<f64>,
        mut check: impl FnMut() -> Result<(), E>,
    ) -> Result<f64, E> {
        check()?;
        // Axis separation bounds the Euclidean distance from below.
        // Pad for rounded endpoint subtraction, local projection and the
        // final norm. At extreme point scales visit every group instead.
        let scale = self.scale.max(p.x.abs()).max(p.y.abs());
        let pad = if scale <= 1e100 {
            scale * (128. * f64::EPSILON)
        } else {
            f64::INFINITY
        };
        let gap = |m: Mbr| {
            (m.minx - p.x)
                .max(p.x - m.maxx)
                .max(m.miny - p.y)
                .max(p.y - m.maxy)
        };
        // Seed the minimum with a nearby group even for reverse-ordered
        // lines. A radius already gives a cutoff and needs no seed.
        let mut seed = 0;
        if radius.is_none() {
            let mut lowest = f64::INFINITY;
            for (i, group) in self.groups.iter().enumerate() {
                let d = gap(group.bounds);
                if d < lowest {
                    seed = i;
                    lowest = d;
                    if d <= 0. {
                        break;
                    }
                }
            }
        }
        let mut best = f64::INFINITY;
        let (before, after) = self.groups.split_at(seed);
        for (i, group) in after.iter().chain(before).enumerate() {
            if i != 0 && i % 256 == 0 {
                check()?;
            }
            if gap(group.bounds) > radius.unwrap_or(best) + pad {
                continue;
            }
            for edge in group.vertices.windows(2) {
                let d = point_seg_dist(p, edge[0], edge[1]);
                if d < best {
                    best = d;
                    if best <= radius.unwrap_or(0.) {
                        return Ok(best);
                    }
                }
            }
        }
        Ok(best)
    }

    pub fn distance<E>(&self, p: Coord, check: impl FnMut() -> Result<(), E>) -> Result<f64, E> {
        self.search(p, None, check)
    }

    pub fn within<E>(
        &self,
        p: Coord,
        radius: f64,
        check: impl FnMut() -> Result<(), E>,
    ) -> Result<bool, E> {
        Ok(self.search(p, Some(radius), check)? <= radius)
    }
}
