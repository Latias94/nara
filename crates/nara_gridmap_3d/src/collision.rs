//! Deterministic chunk-local collision recipes. Only the interior owns geometry.
use crate::{GridCellCoord as Cell, GridChunkCoord as Chunk, GridMap3dError as Error, *};
use nara_core::Vec3;
use std::collections::BTreeMap;

pub const MIN_SOLID_THICKNESS_3D: f32 = 0.005;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum GridColliderClass {
    ConvexCompound,
    ConcaveTriMesh,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct GridColliderPartitionKey {
    pub chunk: Chunk,
    pub class: GridColliderClass,
    pub ordinal: u16,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct GridCuboidPart {
    pub min_cell: [u8; 3],
    pub max_cell_excl: [u8; 3],
    pub center_local: Vec3,
    pub half_extents: Vec3,
}

#[derive(Clone, Debug, PartialEq)]
pub struct GridConvexHullPart {
    pub points: Vec<Vec3>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct GridTriMeshPart {
    pub vertices: Vec<Vec3>,
    pub indices: Vec<[u32; 3]>,
}

/// Optional cooked kit surfaces in anchor-cell units, including the authored pivot.
/// Without a proxy, solid kits occupy their resolved footprint.
#[derive(nara_ecs::Component, Clone, Debug, Default, PartialEq)]
pub struct GridKitCollisionProxies(pub BTreeMap<PaletteId, GridTriMeshPart>);

/// One partition per nonempty class. Compound order is cuboids, then hulls.
/// Each stream uses Y/Z/X order with ties in authored tread or facet order.
#[derive(Clone, Debug, PartialEq)]
pub struct GridChunkCollisionProducts {
    pub token: PublicationToken,
    pub cuboids: Vec<GridCuboidPart>,
    pub hulls: Vec<GridConvexHullPart>,
    pub trimesh: GridTriMeshPart,
}

impl GridChunkCollisionProducts {
    pub fn partition_key(&self, class: GridColliderClass) -> Option<GridColliderPartitionKey> {
        let present = match class {
            GridColliderClass::ConvexCompound => !self.cuboids.is_empty() || !self.hulls.is_empty(),
            GridColliderClass::ConcaveTriMesh => !self.trimesh.indices.is_empty(),
        };
        present.then_some(GridColliderPartitionKey {
            chunk: self.token.chunk,
            class,
            ordinal: 0,
        })
    }

    fn cuboid(
        &mut self,
        p: Cell,
        max_cell_excl: [u8; 3],
        center_local: Vec3,
        size: Vec3,
    ) -> Result<(), Error> {
        let half_extents = size * 0.5;
        if !size.is_finite()
            || size.min_element() < MIN_SOLID_THICKNESS_3D
            || !(center_local + half_extents).is_finite()
            || !(center_local - half_extents).is_finite()
        {
            return Err(Error::InvalidGeometry(p));
        }
        self.cuboids.push(GridCuboidPart {
            min_cell: p.local().map(|x| x as u8),
            max_cell_excl,
            center_local,
            half_extents,
        });
        Ok(())
    }

    fn procedural(
        &mut self,
        p: Cell,
        r: GridOrientation,
        shape: GridBlockShape,
        size: Vec3,
    ) -> Result<(), Error> {
        use GridBlockShape::*;
        let base = Vec3::from_array(p.local().map(|v| v as f32));
        let point = |v| (base + r.transform_unit_point(v)) * size;
        // The signed permutation acts before the anisotropic scale. Compute
        // dimensions directly to avoid subtracting nearby translated endpoints.
        let dims = |v: Vec3| {
            let mut d = Vec3::ZERO;
            for (axis, face) in [CubeFace::PosX, CubeFace::PosY, CubeFace::PosZ]
                .into_iter()
                .enumerate()
            {
                d[r.rotate_cube_face(face) as usize / 2] = v[axis];
            }
            d * size
        };
        let max = p.local().map(|v| v as u8 + 1);
        let box_part = |out: &mut Self, y, z, h, depth| {
            out.cuboid(
                p,
                max,
                point(Vec3::new(0.5, y, z)),
                dims(Vec3::new(1., h, depth)),
            )
        };
        match shape {
            Slab { height } => box_part(self, height * 0.5, 0.5, height, 1.),
            BridgeDeck { thickness } => box_part(self, 1. - thickness * 0.5, 0.5, thickness, 1.),
            Stairs { steps } => {
                // Coarsen uniformly until both a rise and a run are admissible.
                let mut count = steps.min(16);
                while count > 1
                    && dims(Vec3::new(1., 1. / count as f32, 1. / count as f32)).min_element()
                        < MIN_SOLID_THICKNESS_3D
                {
                    count -= 1;
                }
                let depth = 1. / count as f32;
                for i in 0..count {
                    let height = (i + 1) as f32 / count as f32;
                    box_part(self, height * 0.5, (i as f32 + 0.5) * depth, height, depth)?;
                }
                Ok(())
            }
            Slope | CornerOuter | CornerInner => {
                let [a, b, c, d] = [Vec3::ZERO, Vec3::Z, Vec3::X + Vec3::Z, Vec3::X];
                let mut hull = |unit: &[Vec3]| {
                    let points: Vec<_> = unit.iter().copied().map(point).collect();
                    if !valid_hull(&points) {
                        return Err(Error::InvalidGeometry(p));
                    }
                    self.hulls.push(GridConvexHullPart { points });
                    Ok(())
                };
                let peak = c + Vec3::Y;
                if shape == CornerInner {
                    // Split on 0–2. Each half has a triangular base and exactly
                    // two raised vertices. The valley along x=z stays open.
                    hull(&[a, b, c, b + Vec3::Y, peak])?;
                    hull(&[a, c, d, peak, d + Vec3::Y])
                } else if shape == CornerOuter {
                    hull(&[a, b, c, d, peak])
                } else {
                    hull(&[a, b, c, d, b + Vec3::Y, peak])
                }
            }
            Solid => unreachable!("full cells are merged separately"),
        }
    }
}

// Minimum width occurs along a face normal or a cross product of two
// antipodal edges. These small hulls have at most fifteen vertex pairs.
fn valid_hull(points: &[Vec3]) -> bool {
    if !points.iter().all(|v| v.is_finite()) {
        return false;
    }
    let extent = points.iter().copied().reduce(Vec3::max).unwrap()
        - points.iter().copied().reduce(Vec3::min).unwrap();
    if !extent.is_finite() || extent.min_element() < MIN_SOLID_THICKNESS_3D {
        return false;
    }
    // Each template contains an axis-aligned half-size box.
    if extent.min_element() >= 2. * MIN_SOLID_THICKNESS_3D {
        return true;
    }
    let edges = || {
        points
            .iter()
            .enumerate()
            .flat_map(|(i, a)| points[..i].iter().map(move |b| a.as_dvec3() - b.as_dvec3()))
    };
    for a in edges() {
        for b in edges() {
            let Some(n) = a.cross(b).try_normalize() else {
                continue;
            };
            let (lo, hi) = points
                .iter()
                .map(|v| n.dot(v.as_dvec3()))
                .fold((f64::INFINITY, f64::NEG_INFINITY), |(lo, hi), v| {
                    (lo.min(v), hi.max(v))
                });
            if hi - lo < f64::from(MIN_SOLID_THICKNESS_3D) {
                return false;
            }
        }
    }
    true
}

/// Four 16-bit X rows per word, then Z, then Y.
#[derive(Debug)]
struct Solids([u64; 64]);
impl Solids {
    fn row(&self, y: usize, z: usize) -> u16 {
        (self.0[y * 4 + z / 4] >> (16 * (z % 4))) as u16
    }
    fn merge(
        mut self,
        origin: Cell,
        size: Vec3,
        out: &mut GridChunkCollisionProducts,
    ) -> Result<(), Error> {
        for y in 0..16 {
            for z in 0..16 {
                while self.row(y, z) != 0 {
                    let row = self.row(y, z);
                    let x = row.trailing_zeros();
                    let width = (row >> x).trailing_ones();
                    let mask = (u16::MAX >> (16 - width)) << x;
                    let covers = |j, k| self.row(j, k) & mask == mask;
                    let mut end_z = z + 1;
                    while end_z < 16 && covers(y, end_z) {
                        end_z += 1;
                    }
                    let mut end_y = y + 1;
                    while end_y < 16 && (z..end_z).all(|k| covers(end_y, k)) {
                        end_y += 1;
                    }
                    for j in y..end_y {
                        for k in z..end_z {
                            self.0[j * 4 + k / 4] &= !(u64::from(mask) << (16 * (k % 4)));
                        }
                    }
                    let min = [x as i32, y as i32, z as i32];
                    let max = [(x + width) as u8, end_y as u8, end_z as u8];
                    let lo = Vec3::from_array(min.map(|v| v as f32));
                    let hi = Vec3::from_array(max.map(f32::from));
                    out.cuboid(
                        origin.checked_add(min).ok_or(Error::CoordinateOverflow)?,
                        max,
                        (lo + hi) * 0.5 * size,
                        (hi - lo) * size,
                    )?;
                }
            }
        }
        Ok(())
    }
}

impl GridTriMeshPart {
    fn kit(&mut self, p: Cell, r: GridOrientation, size: Vec3, proxy: &Self) -> Result<(), Error> {
        let bad = Error::InvalidGeometry(p);
        let budget = || Error::BakeBudgetExceeded(p.chunk_coord());
        if proxy.indices.is_empty() {
            return Err(bad);
        }
        if self.vertices.len().saturating_add(proxy.vertices.len()) > 1_048_576
            || self.indices.len().saturating_add(proxy.indices.len()) > 1_048_576
        {
            return Err(budget());
        }
        let start = self.vertices.len() as u32;
        let base = Vec3::from_array(p.local().map(|v| v as f32));
        for v in &proxy.vertices {
            let point = (base + r.transform_unit_point(*v)) * size;
            if !point.is_finite() {
                return Err(bad);
            }
            self.vertices.push(point);
        }
        for &tri in &proxy.indices {
            if tri.iter().any(|&i| i as usize >= proxy.vertices.len()) {
                return Err(bad);
            }
            let [a, b, c] = tri.map(|i| self.vertices[(start + i) as usize]);
            if (b - a).cross(c - a).try_normalize().is_none() {
                return Err(bad);
            }
            let mut indices = tri.map(|i| i + start);
            if r.is_reflected() {
                indices.swap(1, 2);
            }
            self.indices.push(indices);
        }
        Ok(())
    }

    fn prism(
        &mut self,
        s: &ResolvedChunkSnapshot,
        p: Cell,
        shared: &mut BTreeMap<[i32; 3], u32>,
    ) -> Result<(), Error> {
        let [q, y, r] = p.local();
        let k = 3.0_f32.sqrt();
        // Integer keys weld neighbors even for nonuniform scale.
        let (x, z, scale, ring) = if s.topology == GridTopology::HexPointyPrism {
            (
                2 * q + r,
                3 * r,
                Vec3::new(k * 0.5, 1., 0.5),
                [(1, 1), (1, -1), (0, -2), (-1, -1), (-1, 1), (0, 2)],
            )
        } else {
            (
                3 * q,
                2 * r + q,
                Vec3::new(0.5, 1., k * 0.5),
                [(1, 1), (2, 0), (1, -1), (-1, -1), (-2, 0), (-1, 1)],
            )
        };
        let mut vertex = |key: [i32; 3]| {
            *shared.entry(key).or_insert_with(|| {
                let i = self.vertices.len() as u32;
                self.vertices
                    .push(Vec3::from_array(key.map(|v| v as f32)) * scale * s.cell_size);
                i
            })
        };
        let bottom = ring.map(|(a, b)| vertex([x + a, y, z + b]));
        let top = ring.map(|(a, b)| vertex([x + a, y + 1, z + b]));
        if s.cell_size.min_element() < MIN_SOLID_THICKNESS_3D
            || top.iter().any(|&i| !self.vertices[i as usize].is_finite())
        {
            return Err(Error::InvalidGeometry(p));
        }
        for face in HexFace::ALL {
            let [a, b, c] = face.offset();
            if s.cell([q + a, y + b, r + c])
                .is_some_and(|v| solid(s, v).is_some())
            {
                continue;
            }
            match face {
                HexFace::PosY => {
                    for i in 1..5 {
                        self.indices.push([top[0], top[i], top[i + 1]]);
                    }
                }
                HexFace::NegY => {
                    for i in 1..5 {
                        self.indices.push([bottom[0], bottom[i + 1], bottom[i]]);
                    }
                }
                _ => {
                    let i = face as usize;
                    let j = (i + 1) % 6;
                    self.indices
                        .extend([[bottom[i], bottom[j], top[j]], [bottom[i], top[j], top[i]]]);
                }
            }
        }
        Ok(())
    }
}

fn solid(
    s: &ResolvedChunkSnapshot,
    cell: ResolvedCell,
) -> Option<(ResolvedAnchor, &GridPaletteEntry)> {
    let ResolvedCell::Occupied { anchor, local } = cell else {
        return None;
    };
    let entry = s.palette().get(anchor.value.palette_id)?;
    (entry.solid_collider && !entry.occlusion.is_open(local)).then_some((anchor, entry))
}

/// Choosing a hex lattice and solid cells requests exposed prism surfaces.
pub fn synthesize_chunk_collision(
    snapshot: &ResolvedChunkSnapshot,
) -> Result<GridChunkCollisionProducts, Error> {
    synthesize_chunk_collision_with_proxies(snapshot, &GridKitCollisionProxies::default())
}

pub fn synthesize_chunk_collision_with_proxies(
    s: &ResolvedChunkSnapshot,
    proxies: &GridKitCollisionProxies,
) -> Result<GridChunkCollisionProducts, Error> {
    let origin = s.token.chunk.origin().ok_or(Error::CoordinateOverflow)?;
    let mut out = GridChunkCollisionProducts {
        token: s.token,
        cuboids: vec![],
        hulls: vec![],
        trimesh: GridTriMeshPart::default(),
    };
    let mut solids = Solids([0; 64]);
    let mut shared = BTreeMap::new();
    for y in 0..16 {
        for z in 0..16 {
            for x in 0..16 {
                let offset = [x, y, z];
                let Some((anchor, entry)) = solid(s, s.cell(offset).unwrap()) else {
                    continue;
                };
                let p = origin
                    .checked_add(offset)
                    .ok_or(Error::CoordinateOverflow)?;
                let r = anchor.value.orientation;
                if s.topology != GridTopology::Cube {
                    if entry
                        .visual
                        .block()
                        .is_some_and(|(shape, _, _)| shape != GridBlockShape::Solid)
                    {
                        return Err(Error::UnsupportedTopology);
                    }
                    out.trimesh.prism(s, p, &mut shared)?;
                } else if matches!(entry.visual, VisualRepr::KitMesh { .. })
                    && let Some(proxy) = proxies.0.get(&entry.id)
                {
                    if anchor.coord == p {
                        out.trimesh.kit(p, r, s.cell_size, proxy)?;
                    }
                } else if let Some((shape, _, _)) = entry.visual.block()
                    && shape != GridBlockShape::Solid
                {
                    out.procedural(p, r, shape, s.cell_size)?;
                } else {
                    let i = (256 * y + 16 * z + x) as usize;
                    solids.0[i / 64] |= 1 << (i % 64);
                }
            }
        }
    }
    solids.merge(origin, s.cell_size, &mut out)?;
    out.cuboids.sort_by_key(|v| {
        let [x, y, z] = v.min_cell;
        (y, z, x)
    });
    Ok(out)
}

impl GridMap3d {
    /// Stage saved authored data in a fresh incarnation, advancing past the
    /// live publication epoch even on repeated restores of the same boundary.
    pub fn prepare_rollback(&self, saved: &Self) -> Result<Self, Error> {
        let mut restored = saved.clone();
        restored.rollback_epoch = self.rollback_epoch.max(saved.rollback_epoch);
        restored.advance_rollback_epoch()?;
        Ok(restored)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn snapshot(
        shape: GridBlockShape,
        size: Vec3,
        orientation: GridOrientation,
    ) -> ResolvedChunkSnapshot {
        let mut map = GridMap3d::new(size, GridTopology::Cube, GridCellPalette::new()).unwrap();
        let id = PaletteId::new(1).unwrap();
        map.insert_palette_entry(GridPaletteEntry::new(id, "shape", shape))
            .unwrap();
        let mut value = GridCellValue::new(id);
        value.orientation = orientation;
        GridMap3dPatch::new()
            .set_cell(&map, Cell::new(-1, 2, 1), value)
            .unwrap()
            .apply(&mut map)
            .unwrap();
        map.snapshot(Chunk::new(-1, 0, 0)).unwrap()
    }

    #[test]
    fn greedy_rows_stop_at_word_boundaries_and_cover_each_bit_once() {
        let mut s = snapshot(GridBlockShape::Solid, Vec3::ONE, GridOrientation::IDENTITY);
        s.token.chunk = Chunk::default();
        let mut seed = 17_u64;
        for pattern in 0..6 {
            let bits = std::array::from_fn(|_| {
                seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
                match pattern {
                    0 => u64::MAX,
                    1 => 0x8001_8001_8001_8001,
                    2 => 0x0000_00ff_00ff_ffff,
                    _ => seed,
                }
            });
            let mut out = GridChunkCollisionProducts {
                token: s.token,
                cuboids: vec![],
                hulls: vec![],
                trimesh: GridTriMeshPart::default(),
            };
            Solids(bits)
                .merge(Cell::default(), Vec3::ONE, &mut out)
                .unwrap();
            if pattern == 0 {
                assert_eq!(out.cuboids.len(), 1);
                assert_eq!(out.cuboids[0].half_extents, Vec3::splat(8.));
            }
            let mut seen = [0_u64; 64];
            let mut previous = None;
            for part in out.cuboids {
                let [x, y, z] = part.min_cell;
                assert!(previous < Some((y, z, x)));
                previous = Some((y, z, x));
                let [a, b, c] = part.max_cell_excl;
                for j in y..b {
                    for k in z..c {
                        for i in x..a {
                            let index = usize::from(i) + 16 * usize::from(k) + 256 * usize::from(j);
                            let mask = 1 << (index % 64);
                            assert_eq!(seen[index / 64] & mask, 0);
                            seen[index / 64] |= mask;
                        }
                    }
                }
            }
            assert_eq!(bits, seen);
        }
    }

    #[test]
    fn mirrored_nonuniform_wedges_match_the_unit_envelope() {
        let scale = Vec3::new(0.5, 2., 3.);
        for orientation in GridOrientation::all(GridTopology::Cube) {
            let s = snapshot(GridBlockShape::Slope, scale, orientation);
            let products = synthesize_chunk_collision(&s).unwrap();
            assert_eq!(products, synthesize_chunk_collision(&s).unwrap());
            let [hull] = products.hulls.as_slice() else {
                panic!()
            };
            assert_eq!(hull.points.len(), 6);
            for face in unit_geometry(GridBlockShape::Slope).unwrap() {
                for point in face.vertices {
                    assert!(hull.points.contains(
                        &((Vec3::new(15., 2., 1.) + orientation.transform_unit_point(point))
                            * scale)
                    ));
                }
            }
        }
    }

    #[test]
    fn dimensions_are_checked_after_permutation_and_before_translation() {
        let r = GridOrientation::from_raw_cube(8).unwrap();
        for shape in [
            GridBlockShape::Slab { height: 0.01 },
            GridBlockShape::BridgeDeck { thickness: 0.01 },
        ] {
            let s = snapshot(shape, Vec3::new(1., 2., 0.5), r);
            assert_eq!(
                synthesize_chunk_collision(&s).unwrap().cuboids[0]
                    .half_extents
                    .z,
                MIN_SOLID_THICKNESS_3D * 0.5
            );
            let s = snapshot(shape, Vec3::new(1., 2., 0.49), r);
            assert!(
                matches!(synthesize_chunk_collision(&s),Err(Error::InvalidGeometry(p)) if p == Cell::new(-1,2,1))
            );
        }
        let s = snapshot(GridBlockShape::Slope, Vec3::splat(0.006), r);
        assert!(matches!(
            synthesize_chunk_collision(&s),
            Err(Error::InvalidGeometry(_))
        ));
    }
}
