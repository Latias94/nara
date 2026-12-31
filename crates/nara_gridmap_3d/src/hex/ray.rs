use super::*;
use nara_core::Ray3d;

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct HexRayHit {
    pub coord: Cell,
    pub anchor: ResolvedAnchor,
    pub distance: f64,
    /// World lattice face. For an internal riser this identifies its authored side.
    pub face: HexFace,
    pub normal: Vec3,
}

#[derive(Clone, Copy)]
struct Axis {
    o: f64,
    d: f64,
}
impl Axis {
    fn at(self, t: f64) -> f64 {
        self.d.mul_add(t, self.o)
    }
    fn clip(self, lo: f64, hi: f64, span: &mut [f64; 2]) -> bool {
        if self.d == 0. {
            return (lo..=hi).contains(&self.o);
        }
        let a = (lo - self.o) / self.d;
        let b = (hi - self.o) / self.d;
        span[0] = span[0].max(a.min(b));
        span[1] = span[1].min(a.max(b));
        span[0] <= span[1]
    }
    fn crossing(self, plane: f64) -> f64 {
        if self.d == 0. {
            f64::INFINITY
        } else {
            (plane - self.o) / self.d
        }
    }
}

fn axial(t: GridTopology, [x, y, z]: Point) -> Point {
    if t == GridTopology::HexPointyPrism {
        [x / 3f64.sqrt() - z / 3., y, 2. * z / 3.]
    } else {
        [2. * x / 3., y, z / 3f64.sqrt() - x / 3.]
    }
}

// The three lattice differences q-s, q-r and s-r have integer values on
// every vertical boundary. Only finite segments of those planes are faces.
fn families([q, y, r]: Point) -> [f64; 4] {
    [2. * q + r, q - r, -q - 2. * r, y]
}

struct Cast<'a> {
    map: &'a GridMap3d,
    origin: Point,
    direction: Point,
    range: [f64; 2],
    los_only: bool,
    floors: Option<FloorLayerSlice>,
    best: Option<HexRayHit>,
}
impl Cast<'_> {
    fn refine(&mut self, p: Cell) -> Result<(), Error> {
        let ResolvedCell::Occupied { anchor, local } = self.map.resolve_cell(p) else {
            return Ok(());
        };
        let e = self.map.entry(anchor.value)?;
        if e.occlusion.is_open(local)
            || (self.los_only && !e.blocks_los)
            || self.floors.is_some_and(|s| !s.admits_cell(p.y, anchor, e))
        {
            return Ok(());
        }
        let shape = e.visual.block().map_or(GridBlockShape::Solid, |v| v.0);
        let t = self.map.topology;
        let center = t
            .local_origin(p, Vec3::ONE)
            .ok_or(Error::CoordinateOverflow)?;
        // Work in unscaled cell coordinates with the original distance parameter.
        let vector = |[x, y, z]: Point| {
            let mut v = Vec3::ZERO.as_dvec3();
            v.x = x;
            v.y = y;
            v.z = z;
            v
        };
        let d = vector(self.direction);
        let o = vector(self.origin) - vector(center);
        for facet in envelope::facets(t, anchor.value.orientation, shape, p)? {
            let points = &facet.points;
            let a = vector(points[0]);
            let n = (vector(points[1]) - a).cross(vector(points[2]) - a);
            let denom = n.dot(d);
            if denom == 0. {
                continue;
            }
            // Avoid multiplying by the cap area only to cancel it again.
            // A one-ulp drift here can drop a zero-width floor slice.
            let distance = if matches!(facet.world, HexFace::PosY | HexFace::NegY) {
                (a.y - o.y) / d.y
            } else {
                n.dot(a - o) / denom
            };
            if !(self.range[0]..=self.range[1]).contains(&distance) {
                continue;
            }
            let point = d.mul_add(vector([distance; 3]), o);
            if (0..points.len()).any(|i| {
                let v = vector(points[i]);
                let edge = vector(points[(i + 1) % points.len()]) - v;
                edge.cross(point - v).dot(n) < -1e-10 * n.length_squared()
            }) {
                continue;
            }
            if let Some(hit) = self.best {
                let tolerance = 32. * f64::EPSILON * hit.distance.max(1.);
                if distance > hit.distance + tolerance
                    || ((distance - hit.distance).abs() <= tolerance
                        && (p, facet.world as u8) >= (hit.coord, hit.face as u8))
                {
                    continue;
                }
            }
            self.best = Some(HexRayHit {
                coord: p,
                anchor,
                distance,
                face: facet.world,
                normal: (n / self.map.cell_size.as_dvec3()).normalize().as_vec3(),
            });
        }
        Ok(())
    }

    fn traverse(
        &mut self,
        base: Cell,
        chunk: &Chunk16,
        axes: [Axis; 3],
        planes: [Axis; 4],
        [mut now, end]: [f64; 2],
    ) -> Result<(), Error> {
        // Bound each counter by this chunk's actual face planes. Even when
        // cancellation at a remote ray origin erases a whole cell, incrementing
        // these small integer-valued doubles always makes progress.
        let [x, y, z] = base.array().map(f64::from);
        let offsets = families([x, y, z]);
        let limits = [(-1., 46.), (-16., 16.), (-46., 1.), (0., 16.)];
        let mut next = std::array::from_fn::<_, 4, _>(|i| {
            let a = planes[i];
            let pos = a.at(now) - offsets[i];
            let (lo, hi) = limits[i];
            if a.d < 0. {
                (pos.ceil() - 1.).min(hi)
            } else {
                (pos.floor() + 1.).max(lo)
            }
        });
        // Refinement checks the complete ray interval once per occupied cell,
        // including cells incident to several simultaneous plane crossings.
        let mut visited = [0u64; CHUNK_VOLUME / 64];
        loop {
            // At most three horizontal owners and two layers at a closed
            // event. Include both sides of a stationary boundary, even at t=0.
            let [q, h, r] = axes.map(|a| a.at(now));
            let candidates = |v: f64, base: f64, lo: f64, hi: f64| {
                let eps = 32. * f64::EPSILON * v.abs().max(1.) + 1e-10;
                ((v - base - lo - eps).ceil() as i32).max(0)
                    ..=((v - base + hi + eps).floor() as i32).min(15)
            };
            for i in candidates(q, x, 2. / 3., 2. / 3.) {
                for k in candidates(r, z, 2. / 3., 2. / 3.) {
                    let delta = families([q - x - f64::from(i), 0., r - z - f64::from(k)]);
                    if delta.iter().any(|d| d.abs() > 1. + 1e-5) {
                        continue;
                    }
                    for j in candidates(h, y, 1., 0.) {
                        let p = base
                            .checked_add([i, j, k])
                            .ok_or(Error::CoordinateOverflow)?;
                        let index = p.index();
                        let bit = 1u64 << (index % 64);
                        if chunk.occupied(index) && visited[index / 64] & bit == 0 {
                            visited[index / 64] |= bit;
                            self.refine(p)?;
                        }
                    }
                }
            }
            let times = std::array::from_fn::<_, 4, _>(|i| {
                let (lo, hi) = limits[i];
                if (lo..=hi).contains(&next[i]) {
                    planes[i].crossing(offsets[i] + next[i])
                } else {
                    f64::INFINITY
                }
            });
            let crossing = times.into_iter().fold(f64::INFINITY, f64::min);
            if crossing > end || self.best.is_some_and(|hit| crossing > hit.distance + 1e-10) {
                break;
            }
            for i in 0..4 {
                if times[i] == crossing {
                    next[i] += planes[i].d.signum();
                }
            }
            now = now.max(crossing);
        }
        Ok(())
    }
}

/// Cast a normalized map-local ray through four plane families. Internal starts
/// return the first real exit. Closed ties prefer the lowest (cell, face) pair.
pub fn raycast_hex_grid(
    map: &GridMap3d,
    ray: Ray3d,
    max_distance: f64,
    slice: Option<ActiveFloorSlice>,
) -> Result<Option<HexRayHit>, Error> {
    raycast_hex_grid_filtered(map, ray, max_distance, slice, false, None)
}

/// Cast a normalized map-local Hex line-of-sight ray, ignoring cells with `blocks_los == false`.
pub fn raycast_hex_grid_los(
    map: &GridMap3d,
    ray: Ray3d,
    max_distance: f64,
    slice: Option<ActiveFloorSlice>,
) -> Result<Option<HexRayHit>, Error> {
    raycast_hex_grid_filtered(map, ray, max_distance, slice, true, None)
}

pub(crate) fn raycast_hex_grid_filtered(
    map: &GridMap3d,
    ray: Ray3d,
    max_distance: f64,
    slice: Option<ActiveFloorSlice>,
    los_only: bool,
    floors: Option<FloorLayerSlice>,
) -> Result<Option<HexRayHit>, Error> {
    if !map.topology.is_hex() {
        return Err(Error::UnsupportedTopology);
    }
    if !max_distance.is_finite() || max_distance < 0. {
        return Err(Error::InvalidRay);
    }
    if floors.is_some_and(|s| s.min_y > s.max_y) {
        return Ok(None);
    }
    let kit_height = floors.map_or(1, |_| crate::raycast::max_kit_height(map));
    let mut range = [0., max_distance];
    if let Some(s) = slice {
        if !s.min_y.is_finite() || !s.max_y.is_finite() || s.min_y > s.max_y {
            return Err(Error::InvalidRay);
        }
        let y = Axis {
            o: f64::from(ray.origin().y),
            d: f64::from(ray.direction().y),
        };
        if !y.clip(s.min_y, s.max_y, &mut range) {
            return Ok(None);
        }
    }
    let size = map.cell_size.as_dvec3();
    let origin = (ray.origin().as_dvec3() / size).to_array();
    let direction = (ray.direction().as_dvec3() / size).to_array();
    let mut cast = Cast {
        map,
        origin,
        direction,
        range,
        los_only,
        floors,
        best: None,
    };
    let o = axial(map.topology, origin);
    let d = axial(map.topology, direction);
    let axes = std::array::from_fn::<_, 3, _>(|i| Axis { o: o[i], d: d[i] });
    let planes = std::array::from_fn(|i| Axis {
        o: families(o)[i],
        d: families(d)[i],
    });
    // Axial chunks have a serrated perimeter. Clip to the conservative skew
    // parallelogram (corner reach 2/3), then restrict ownership to its 16³ cells.
    for (&chunk, data) in &map.chunks {
        let base = chunk.origin().ok_or(Error::CoordinateOverflow)?;
        if floors.is_some_and(|s| !s.intersects_chunk(base.y, kit_height)) {
            continue;
        }
        let mut span = range;
        if let Some(hit) = cast.best {
            span[1] = hit.distance;
        }
        if axes
            .iter()
            .zip(base.array())
            .enumerate()
            .all(|(i, (&a, v))| {
                let v = f64::from(v);
                if i == 1 {
                    a.clip(v, v + 16., &mut span)
                } else {
                    a.clip(v - 2. / 3., v + 15. + 2. / 3., &mut span)
                }
            })
        {
            cast.traverse(base, data, axes, planes, span)?;
        }
    }
    Ok(cast.best)
}
