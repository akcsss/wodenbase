//! Query-only interpretation of the persisted vertex MBR. Coordinates in
//! EPSG:4326 are latitude, longitude. Planar scans retain raw comparisons.
use super::{types::Geom, Mbr};

#[derive(Clone, Copy, Debug)]
pub(crate) struct SearchWindow {
    pub bounds: Mbr,
    geographic: bool,
    point_query: bool,
    maximum: bool,
    curved: bool,
    wrap: bool,
    cap: Option<PointCap>,
}
// A rectangle near a pole can contain many points outside the search
// cap. Test a lower bound on the haversine before reading their heap rows.
#[derive(Clone, Copy, Debug)]
struct PointCap {
    lat: f64,
    lon: f64,
    cos_lat: f64,
    max_hav: f64,
}

impl PointCap {
    #[inline]
    fn intersects(&self, m: Mbr) -> bool {
        let dx = (self.lat - m.maxx).max(m.minx - self.lat).max(0.);
        let gap = |lon: f64| (lon - m.maxy).max(m.miny - lon).max(0.);
        let dy = gap(self.lon)
            .min(gap(self.lon + 360.))
            .min(gap(self.lon - 360.));
        let hav = |d: f64| sin_lower(d.to_radians() * 0.5).powi(2);
        let cos = sin_lower((90. - m.minx.abs().max(m.maxx.abs())).max(0.).to_radians());
        hav(dx) + self.cos_lat * cos * hav(dy) <= self.max_hav
    }
}

impl From<Mbr> for SearchWindow {
    fn from(bounds: Mbr) -> Self {
        Self {
            bounds,
            geographic: false,
            point_query: false,
            maximum: false,
            curved: false,
            wrap: false,
            cap: None,
        }
    }
}

const WORLD: Mbr = Mbr {
    minx: -90.,
    miny: -180.,
    maxx: 90.,
    maxy: 180.,
};
const PAD: f64 = 1e-9;

// On a minor arc a direction is a positive linear combination of its
// endpoints. Project the horizontal components onto the central meridian.
// For width < 180 degrees each projection retains at least cos(width/2)
// of its length. This also bounds the enclosed smaller polygon region.
fn curved_cover(mut m: Mbr) -> Mbr {
    if m.minx == m.maxx && m.miny == m.maxy {
        return m;
    }
    let width = m.maxy - m.miny;
    if width >= 180. - PAD {
        return WORLD;
    }
    if width > 0. && m.minx.abs().max(m.maxx.abs()) < 90. {
        let factor = (0.5 * width).to_radians().cos();
        let cap = |lat: f64| lat.to_radians().tan().atan2(factor).to_degrees();
        if m.minx < 0. {
            m.minx = cap(m.minx);
        }
        if m.maxx > 0. {
            m.maxx = cap(m.maxx);
        }
    } else if m.minx <= -90. || m.maxx >= 90. {
        // The longitude of a pole is arbitrary.
        return WORLD;
    }
    m
}
impl SearchWindow {
    pub fn planar_knn(bounds: Mbr, maximum: bool, point_query: bool) -> Self {
        Self {
            maximum,
            point_query,
            ..bounds.into()
        }
    }

    // Only for a point probe and a point-column leaf. The stored box
    // is the point itself, so neither interval gaps nor edge curvature
    // are needed. A non-point entry must still use the general bound.
    #[inline(always)]
    pub fn point_lower_bound(&self, m: Mbr, cutoff: f64) -> Option<f64> {
        if !self.point_query || m.minx != m.maxx || m.miny != m.maxy {
            return None;
        }
        if let Some(p) = self.cap {
            let dx = (p.lat - m.minx).abs().to_radians();
            let lat = dx * 6_300_000. - 0.001;
            if lat > cutoff {
                return Some(lat);
            }
            let gap = (p.lon - m.miny).abs();
            let dy = gap.min(360. - gap).max(0.).to_radians();
            let cos = sin_lower((90. - m.minx.abs()).max(0.).to_radians());
            let h = sin_lower(dx * 0.5).powi(2) + p.cos_lat * cos * sin_lower(dy * 0.5).powi(2);
            let arc = arc_lower(h);
            return Some((6_300_000. * dx.max(arc) - 0.001).max(0.));
        }
        // Both the exact hypot and this estimate subtract the same two
        // coordinates. Round the normal squared norm outwards; zero is
        // conservative on underflow or overflow.
        let dx = m.minx - self.bounds.minx;
        let dy = m.miny - self.bounds.miny;
        let d2 = dx * dx + dy * dy;
        Some(if d2.is_normal() {
            d2.sqrt() * (1. - 16. * f64::EPSILON)
        } else {
            0.
        })
    }

    #[inline]
    pub fn planar_squared_bound(&self, m: Mbr) -> f64 {
        let p = self.bounds;
        let dx = (m.minx - p.maxx).max(p.minx - m.maxx).max(0.);
        let dy = (m.miny - p.maxy).max(p.miny - m.maxy).max(0.);
        if !self.maximum {
            return dx * dx + dy * dy;
        }
        // Any candidate point must reach both probe extrema along each
        // axis. The two farthest axes need not belong to the same vertex,
        // so combine each with only the other axis's minimum gap.
        let far = |lo: f64, hi: f64, a: f64, b: f64| (a - lo).max(hi - b).max((hi - lo) * 0.5);
        let x = far(p.minx, p.maxx, m.minx, m.maxx);
        let y = far(p.miny, p.maxy, m.miny, m.maxy);
        (x * x + dy * dy).max(dx * dx + y * y)
    }

    pub fn geographic(g: &Geom, r: f64, curved: bool) -> Option<Self> {
        let mut m = g.mbr()?;
        if m.maxy - m.miny >= 180. - PAD {
            // Recover a narrow interval for a probe crossing the seam when
            // all its vertices fit in one open hemisphere of longitudes.
            let mut lo = f64::INFINITY;
            let mut hi = f64::NEG_INFINITY;
            g.for_each_coord(&mut |p| {
                let y = p.y.rem_euclid(360.);
                lo = lo.min(y);
                hi = hi.max(y);
            });
            if hi - lo < m.maxy - m.miny {
                m.miny = lo;
                m.maxy = hi;
            }
        }
        let cover = curved_cover(m);
        // WGS84 meridional and prime vertical radii exceed 6300 km.
        let delta = (r / 6_300_000.).to_degrees() + PAD;
        let latitude = cover.minx.abs().max(cover.maxx.abs());
        // On a sphere the shortest path to a meridian is perpendicular
        // to it. For a cap missing both poles, sin(max longitude gap)
        // equals sin(angular radius) / cos(center latitude). The extreme
        // latitude of the whole probe gives the widest such cap.
        let lon = if latitude + delta >= 90. {
            180.
        } else {
            let ratio = delta.to_radians().sin() / (90. - latitude).to_radians().sin();
            ratio.min(1.).asin().to_degrees() + PAD
        };
        let (mut lo, mut hi) = (cover.miny - lon, cover.maxy + lon);
        if hi - lo >= 360. {
            lo = -180.;
            hi = 180.;
        } else if lo > 180. {
            lo -= 360.;
            hi -= 360.;
        }
        Some(Self {
            bounds: Mbr::new(
                (cover.minx - delta).max(-90.),
                lo,
                (cover.maxx + delta).min(90.),
                hi,
            ),
            geographic: true,
            point_query: !curved && r == 0. && matches!(g, Geom::Point(_)),
            maximum: false,
            curved,
            wrap: lo < -180. || hi > 180.,
            cap: match g {
                Geom::Point(c) if !curved && delta < 180. => Some(PointCap {
                    lat: c.x,
                    lon: c.y,
                    cos_lat: c.x.to_radians().cos().max(0.),
                    max_hav: (0.5 * delta.to_radians()).sin().powi(2) + 16. * f64::EPSILON,
                }),
                _ => None,
            },
        })
    }
    #[inline]
    pub fn intersects(&self, m: Mbr) -> bool {
        if !self.curved && !self.wrap {
            return m.intersects(&self.bounds) && self.cap.as_ref().is_none_or(|c| c.intersects(m));
        }
        let q = self.bounds;
        if self.curved && (m.maxy - m.miny >= 180. - PAD || m.minx <= -90. || m.maxx >= 90.) {
            return true;
        }
        let same = m.maxy >= q.miny && m.miny <= q.maxy;
        if !same && !(self.wrap && (m.maxy >= q.miny + 360. || m.miny <= q.maxy - 360.)) {
            return false;
        }
        if m.maxx >= q.minx && m.minx <= q.maxx {
            return self.cap.as_ref().is_none_or(|c| c.intersects(m));
        }
        if !self.curved || m.miny == m.maxy {
            return false;
        }
        let cover = curved_cover(m);
        cover.maxx >= q.minx && cover.minx <= q.maxx
    }
}

// For narrow longitude spans avoid trigonometry on every leaf entry.
// If c = cos(width/2), the maximum shift of atan(tan(lat)/c) is
// bounded by integral_c^1 1/(2t) dt <= (1-c)/(2c). Use c >= 1-x²/2.
// Wider entries still need the precise cover to avoid excessive overlap.
fn knn_cover(mut m: Mbr) -> Mbr {
    let width = m.maxy - m.miny;
    if width > 5. || m.minx <= -90. || m.maxx >= 90. {
        return curved_cover(m);
    }
    if width > 0. {
        let x = (width * 0.5).to_radians();
        let shift = (x * x / (4. - 2. * x * x)).to_degrees() + PAD;
        if m.minx < 0. {
            m.minx = (m.minx - shift).max(-90.);
        }
        if m.maxx > 0. {
            m.maxx = (m.maxx + shift).min(90.);
        }
    }
    m
}

// Lower partial sum of the alternating sine series on [0, pi/2].
// The final millimetre margin also covers floating-point roundoff.
#[inline]
fn sin_lower(x: f64) -> f64 {
    let t = x * x;
    x * (1. + t * (-1. / 6. + t * (1. / 120. - t / 5040.)))
}

#[inline]
fn arc_lower(h: f64) -> f64 {
    2. * h.sqrt() * (1. + h * (1. / 6. + h * (3. / 40.)))
}

impl SearchWindow {
    /// Bound both haversine terms separately. The arc is at least
    /// 2*(s + s^3/6 + 3s^5/40) for s = sin(arc/2), and is also at least
    /// the latitude gap. All terms are monotone on the required interval.
    #[inline]
    pub fn geographic_lower_bound(&self, item: Mbr, cutoff: f64) -> Option<f64> {
        if !self.geographic {
            return None;
        }
        // An internal point-tree rectangle bounds a set of vertices.
        // No geodesic connects the children, even across the seam.
        let m = if self.curved { knn_cover(item) } else { item };
        let p = self.bounds;
        let dx = (p.minx - m.maxx).max(m.minx - p.maxx).max(0.).to_radians();
        const R: f64 = 6_300_000.;
        if R * dx - 0.001 > cutoff {
            return Some(R * dx - 0.001);
        }
        let gap = |shift: f64| {
            (p.miny - m.maxy - shift)
                .max(m.miny + shift - p.maxy)
                .max(0.)
        };
        let dy = gap(0.).min(gap(-360.)).min(gap(360.));
        if dy == 0. {
            return Some((R * dx - 0.001).max(0.));
        }
        let cos = |b: Mbr| sin_lower((90. - b.minx.abs().max(b.maxx.abs())).max(0.).to_radians());
        let hav = |rad: f64| sin_lower(rad * 0.5).powi(2);
        let cos_p = cos(p);
        let h = hav(dx) + cos_p * cos(m) * hav(dy.to_radians());
        let mut arc = arc_lower(h);
        if m.minx != m.maxx {
            // The latitude nearest the probe and the latitude minimizing
            // cos(m) can be far apart. For any point on this half-meridian,
            // the angle is also bounded below by the perpendicular distance
            // to its great circle, or by the nearer pole beyond 90 degrees.
            let s = cos_p * sin_lower(dy.min(90.).to_radians());
            arc = arc.max(s * (1. + s * s / 6.));
        }
        Some((R * dx.max(arc) - 0.001).max(0.))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use geographiclib_rs::{Geodesic, InverseGeodesic};
    use wodenbase_geo::Coord;

    #[test]
    fn spatial_wgs84_knn_bound_preserves_short_arcs_and_polar_cutoffs() {
        let ellipsoid = Geodesic::wgs84();
        let latitudes = [-90., -89.999, -70., -1., 0., 1., 60., 89.999, 90.];
        for lat in latitudes {
            for width in [0., 1e-8, 0.1, 4.99999, 5., 5.00001, 90., 179.99, 180., 359.] {
                let m = Mbr::new(lat, -width / 2., lat, width / 2.);
                let safe = knn_cover(m);
                let reference = curved_cover(m);
                assert!(safe.contains(&reference));
                for x in latitudes {
                    for y in [-179.999, -90., 0., 90., 180.] {
                        let probe = Geom::Point(Coord { x, y });
                        for curved in [false, true] {
                            let window = SearchWindow::geographic(&probe, 0., curved).unwrap();
                            for lon in [m.miny, m.maxy] {
                                let exact: f64 = ellipsoid.inverse(x, y, lat, lon);
                                let radius =
                                    SearchWindow::geographic(&probe, exact, curved).unwrap();
                                assert!(
                                    radius.intersects(Mbr::new(lat, lon, lat, lon)),
                                    "{probe:?} to ({lat},{lon}) {radius:?}"
                                );
                                for cutoff in [0., 1., exact, f64::INFINITY] {
                                    let d = window.geographic_lower_bound(m, cutoff).unwrap();
                                    assert!(
                                        d >= 0. && d <= exact,
                                        "{m:?} to {probe:?}: {d} > {exact}"
                                    );
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn spatial_point_tree_bound_and_cap_keep_every_witness() {
        use rand::{Rng, SeedableRng};
        let mut rng = rand::rngs::StdRng::seed_from_u64(778899);
        let ellipsoid = Geodesic::wgs84();
        for i in 0..8000 {
            let probe = Coord {
                x: match i % 4 {
                    0 => 89.999,
                    1 => -89.,
                    _ => rng.gen_range(-90.0..90.),
                },
                y: rng.gen_range(-180.0..180.),
            };
            let vertex = Coord {
                x: rng.gen_range(-90.0..90.),
                y: rng.gen_range(-180.0..180.),
            };
            let m = Mbr::of_coord(vertex);
            let mut parent = m;
            parent.expand(Coord {
                x: rng.gen_range(-90.0..90.),
                y: rng.gen_range(-180.0..180.),
            });
            let distance: f64 = ellipsoid.inverse(probe.x, probe.y, vertex.x, vertex.y);
            let g = Geom::Point(probe);
            let window = SearchWindow::geographic(&g, distance, false).unwrap();
            let order = SearchWindow::geographic(&g, 0., false).unwrap();
            let point_bound = order.point_lower_bound(m, distance).unwrap();
            assert!(point_bound >= 0. && point_bound <= distance);
            let planar = SearchWindow::planar_knn(Mbr::of_coord(probe), false, true);
            assert!(
                planar.point_lower_bound(m, f64::INFINITY).unwrap()
                    <= wodenbase_geo::algo::coord_dist(probe, vertex)
            );
            for item in [m, parent] {
                assert!(window.intersects(item), "{g:?} {item:?} {distance}");
                assert!(
                    order.geographic_lower_bound(item, distance).unwrap() <= distance,
                    "{g:?} {item:?} {distance}"
                );
            }
        }
        let p = Geom::Point(Coord { x: 89., y: 0. });
        let cap = SearchWindow::geographic(&p, 100_000., false).unwrap();
        let outside = Mbr::new(88.2, 55., 88.2, 55.);
        assert!(cap.bounds.contains(&outside));
        assert!(!cap.intersects(outside));
        let order = SearchWindow::geographic(&p, 0., false).unwrap();
        assert!(
            order
                .geographic_lower_bound(Mbr::new(88., 90., 90., 160.), f64::INFINITY)
                .unwrap()
                > 100_000.
        );
    }
    #[test]
    fn spatial_point_tree_extremes_and_fallbacks() {
        let origin = Mbr::of_coord(Coord { x: 0., y: 0. });
        for maximum in [false, true] {
            let order = SearchWindow::planar_knn(origin, maximum, true);
            for x in [0., f64::MIN_POSITIVE, 1e-154, 1., 1e154, f64::MAX] {
                let m = Mbr::of_coord(Coord { x, y: -x });
                let d = order.point_lower_bound(m, f64::INFINITY).unwrap();
                assert!(d.is_finite() && d >= 0. && d <= x.hypot(x));
            }
            let m = Mbr::new(0., 0., 1., 1.);
            assert_eq!(order.point_lower_bound(m, 1.), None);
            let other = SearchWindow::planar_knn(m, maximum, false);
            assert_eq!(other.point_lower_bound(origin, 1.), None);
        }
        for lat in [-90., -89.999999, 0., 89.999999, 90.] {
            let g = Geom::Point(Coord { x: lat, y: 180. });
            let order = SearchWindow::geographic(&g, 0., false).unwrap();
            let curved = SearchWindow::geographic(&g, 0., true).unwrap();
            let m = Mbr::of_coord(Coord { x: lat, y: -180. });
            assert_eq!(order.point_lower_bound(m, 0.), Some(0.));
            assert!(order.intersects(m));
            assert_eq!(curved.point_lower_bound(m, 0.), None);
        }
    }

    #[test]
    fn spatial_maximum_bound_respects_distinct_coordinate_extrema() {
        let bounds = Mbr::new(-10., -10., 10., 10.);
        let window = SearchWindow::planar_knn(bounds, true, false);
        // Four probes on the axes form a diamond. No vertex is a box corner.
        assert_eq!(window.planar_squared_bound(Mbr::new(0., 0., 0., 0.)), 100.);
        assert_eq!(
            window.planar_squared_bound(Mbr::new(20., 0., 21., 1.)),
            900.
        );
        let minimum = SearchWindow::planar_knn(bounds, false, false);
        assert_eq!(minimum.planar_squared_bound(Mbr::new(0., 0., 0., 0.)), 0.);
    }
}
