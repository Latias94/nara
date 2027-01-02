use crate::{GridCellCoord as P, GridChunkCoord as C, GridMap3dError as E, *};
use nara_core::Vec3;
use std::collections::BTreeMap;

/// Runtime links checkpointed separately from immutable terrain. Derived arcs and
/// cover are rebuilt against the restored terrain before publication.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct DynamicTacticalEdgeSnapshot(pub Vec<DynamicTacticalEdge>);

impl TacticalGridGraph {
    pub fn dynamic_edge_snapshot(&self) -> DynamicTacticalEdgeSnapshot {
        DynamicTacticalEdgeSnapshot(self.dynamic_edges().values().copied().collect())
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PublicationToken {
    pub map_incarnation: u64,
    pub rollback_epoch: u64,
    pub chunk: C,
    pub residency_gen: u64,
    pub chunk_revision: u64,
    pub dependency_digest: [u8; 32],
}
#[derive(Clone, Debug)]
/// Owned, map-independent inputs for all chunk products. The dense array uses
/// X-fastest order, then Y, then Z, including a one-cell halo on every side.
pub struct ResolvedChunkSnapshot {
    pub token: PublicationToken,
    pub topology: GridTopology,
    pub cell_size: Vec3,
    pub palette_revision: u64,
    pub rules_revision: u64,
    pub external_anchors: BTreeMap<P, ResolvedAnchor>,
    palette: GridCellPalette,
    cells: Box<[ResolvedCell]>,
}
impl ResolvedChunkSnapshot {
    pub fn palette(&self) -> &GridCellPalette {
        &self.palette
    }
    pub fn cells(&self) -> &[ResolvedCell] {
        &self.cells
    }
    pub fn cell(&self, [x, y, z]: [i32; 3]) -> Option<ResolvedCell> {
        if [x, y, z].iter().all(|v| (-1..=16).contains(v)) {
            Some(self.cells[((x + 1) + 18 * (y + 1) + 324 * (z + 1)) as usize])
        } else {
            None
        }
    }
    pub fn interior(&self) -> impl Iterator<Item = (P, ResolvedCell)> + '_ {
        (0..CHUNK_VOLUME).map_while(|i| {
            let p = self.token.chunk.cell(i)?;
            Some((p, self.cell(p.local())?))
        })
    }
}

/// Zero-copy slice-masked view over a [`ResolvedChunkSnapshot`], filtering interior
/// and halo cells through [`FloorLayerSlice::admits_cell`] without cloning the snapshot
/// or palette.
#[derive(Clone, Copy)]
pub(crate) struct SnapshotView<'a> {
    pub(crate) snapshot: &'a ResolvedChunkSnapshot,
    pub(crate) base_y: i32,
    pub(crate) slice: Option<FloorLayerSlice>,
}

impl<'a> SnapshotView<'a> {
    pub(crate) const fn full(snapshot: &'a ResolvedChunkSnapshot, base_y: i32) -> Self {
        Self {
            snapshot,
            base_y,
            slice: None,
        }
    }

    pub(crate) const fn sliced(
        snapshot: &'a ResolvedChunkSnapshot,
        base_y: i32,
        slice: FloorLayerSlice,
    ) -> Self {
        Self {
            snapshot,
            base_y,
            slice: Some(slice),
        }
    }

    pub(crate) fn cell(&self, local: [i32; 3]) -> Option<ResolvedCell> {
        let cell = self.snapshot.cell(local)?;
        let Some(slice) = self.slice else {
            return Some(cell);
        };
        let ResolvedCell::Occupied { anchor, .. } = cell else {
            return Some(cell);
        };
        let Some(entry) = self.snapshot.palette().get(anchor.value.palette_id) else {
            return Some(cell);
        };
        let Some(world_y) = self.base_y.checked_add(local[1]) else {
            return Some(ResolvedCell::Air);
        };
        if slice.admits_cell(world_y, anchor, entry) {
            Some(cell)
        } else {
            Some(ResolvedCell::Air)
        }
    }

    pub(crate) fn interior(&self) -> impl Iterator<Item = (P, ResolvedCell)> + '_ {
        (0..CHUNK_VOLUME).map_while(|i| {
            let p = self.snapshot.token.chunk.cell(i)?;
            Some((p, self.cell(p.local())?))
        })
    }
}

impl std::ops::Deref for SnapshotView<'_> {
    type Target = ResolvedChunkSnapshot;

    fn deref(&self) -> &Self::Target {
        self.snapshot
    }
}
pub(crate) struct Neighborhood<'a> {
    map: &'a GridMap3d,
    center: C,
    chunks: [Option<&'a Chunk16>; 27],
    unloaded: [bool; 27],
}
impl<'a> Neighborhood<'a> {
    pub(crate) fn new(map: &'a GridMap3d, center: C) -> Self {
        let mut chunks = [None; 27];
        let mut unloaded = [false; 27];
        let check_unloaded = map.has_unloaded_chunks();
        for dz in -1..=1 {
            for dy in -1..=1 {
                for dx in -1..=1 {
                    let index = ((dx + 1) + 3 * (dy + 1) + 9 * (dz + 1)) as usize;
                    if let Some(q) = center.checked_add([dx, dy, dz]) {
                        chunks[index] = map.chunk(q);
                        if check_unloaded && chunks[index].is_none() {
                            unloaded[index] = map.residency(q) == ChunkResidency::Unloaded;
                        }
                    }
                }
            }
        }
        Self {
            map,
            center,
            chunks,
            unloaded,
        }
    }

    #[inline]
    fn slot(&self, c: C) -> Option<usize> {
        let dx = i64::from(c.x) - i64::from(self.center.x);
        let dy = i64::from(c.y) - i64::from(self.center.y);
        let dz = i64::from(c.z) - i64::from(self.center.z);
        if (-1..=1).contains(&dx) && (-1..=1).contains(&dy) && (-1..=1).contains(&dz) {
            Some(((dx + 1) + 3 * (dy + 1) + 9 * (dz + 1)) as usize)
        } else {
            None
        }
    }

    #[inline]
    fn is_unloaded(&self, c: C) -> bool {
        match self.slot(c) {
            Some(i) => self.unloaded[i],
            None => self.map.residency(c) == ChunkResidency::Unloaded,
        }
    }

    #[inline]
    fn packed_in(&self, c: C, p: P) -> Option<PackedCell> {
        let ch = match self.slot(c) {
            Some(i) => self.chunks[i]?,
            None => self.map.chunk(c)?,
        };
        let i = p.index();
        ch.occupied(i).then(|| ch.cells()[i])
    }

    #[inline]
    fn packed(&self, p: P) -> Option<PackedCell> {
        self.packed_in(p.chunk_coord(), p)
    }

    #[inline]
    fn anchor_at(&self, p: P) -> Option<(P, GridCellValue)> {
        let cell = self.packed(p)?;
        if let Some(delta) = cell.offset() {
            let a = p.checked_add(delta.map(i32::from))?;
            Some((a, self.packed(a)?.value()?))
        } else {
            Some((p, cell.value()?))
        }
    }

    pub(crate) fn authored(&self, p: P) -> ResolvedCell {
        let c = p.chunk_coord();
        let empty = || {
            if self.is_unloaded(c) {
                ResolvedCell::Unavailable
            } else {
                ResolvedCell::Air
            }
        };
        let Some(cell) = self.packed_in(c, p) else {
            return empty();
        };
        if let Some(offset) = cell.offset() {
            let Some(coord) = p.checked_add(offset.map(i32::from)) else {
                return empty();
            };
            let Some(value) = self.packed(coord).and_then(PackedCell::value) else {
                return empty();
            };
            let t = self.map.topology;
            let local = value
                .orientation
                .inverse(t)
                .unwrap()
                .transform_offset(t, offset.map(|d| -i32::from(d)))
                .unwrap()
                .map(|d| d as u8);
            ResolvedCell::Occupied {
                anchor: ResolvedAnchor { coord, value },
                local,
            }
        } else if let Some(value) = cell.value() {
            ResolvedCell::Occupied {
                anchor: ResolvedAnchor { coord: p, value },
                local: [0; 3],
            }
        } else {
            empty()
        }
    }

    fn resolve_cell(&self, p: P) -> ResolvedCell {
        let original = self.authored(p);
        if self.map.rules.is_empty() {
            return original;
        }
        self.map.rules.resolve_authored(
            &self.map.palette,
            original,
            p,
            |c| !self.is_unloaded(c),
            |q| self.anchor_at(q).is_some(),
        )
    }
}

impl GridMap3d {
    pub fn publication_token(&self, c: C) -> Result<PublicationToken, E> {
        c.origin().ok_or(E::CoordinateOverflow)?;
        let s = self.ledger.stamp(c);
        if s.residency == ChunkResidency::Unloaded {
            return Err(E::ChunkUnloaded(c));
        }
        let mut h = blake3::Hasher::new();
        h.update(&self.palette_revision.to_le_bytes());
        h.update(&self.rules_revision.to_le_bytes());
        // Halo resolution looks one more cell out. Include the owner of every
        // intersecting cross-chunk piece even if it lies outside this neighborhood.
        let mut dependencies = std::collections::BTreeSet::new();
        for d in P::new(-1, -1, -1).through(P::new(1, 1, 1)) {
            if let Some(q) = c.checked_add(d.array()) {
                dependencies.insert(q);
                dependencies.extend(self.spans.owners(q).map(P::chunk_coord));
            }
        }
        for q in dependencies {
            let stamp = self.ledger.stamp(q);
            for v in q.array() {
                h.update(&v.to_le_bytes());
            }
            h.update(&stamp.residency_gen.to_le_bytes());
            h.update(&stamp.revision.to_le_bytes());
        }
        Ok(PublicationToken {
            map_incarnation: self.map_incarnation,
            rollback_epoch: self.rollback_epoch,
            chunk: c,
            residency_gen: s.residency_gen,
            chunk_revision: s.revision,
            dependency_digest: *h.finalize().as_bytes(),
        })
    }
    pub fn is_token_current(&self, t: &PublicationToken) -> bool {
        self.publication_token(t.chunk).is_ok_and(|v| v == *t)
    }
    pub fn snapshot(&self, c: C) -> Result<ResolvedChunkSnapshot, E> {
        let token = self.publication_token(c)?;
        let neighborhood = Neighborhood::new(self, c);
        self.snapshot_with_token(token, |p| Ok(neighborhood.resolve_cell(p)))
    }
    #[cfg(test)]
    pub(crate) fn snapshot_with(
        &self,
        c: C,
        resolve: impl FnMut(P) -> Result<ResolvedCell, E>,
    ) -> Result<ResolvedChunkSnapshot, E> {
        let token = self.publication_token(c)?;
        self.snapshot_with_token(token, resolve)
    }
    pub(crate) fn snapshot_with_token(
        &self,
        token: PublicationToken,
        mut resolve: impl FnMut(P) -> Result<ResolvedCell, E>,
    ) -> Result<ResolvedChunkSnapshot, E> {
        let c = token.chunk;
        let base = c.origin().ok_or(E::CoordinateOverflow)?;
        let mut cells = Vec::with_capacity(18 * 18 * 18);
        let mut external_anchors = BTreeMap::new();
        let mut palette = GridCellPalette::for_topology(self.topology);
        for z in -1..=16 {
            for y in -1..=16 {
                for x in -1..=16 {
                    let point = base.checked_add([x, y, z]);
                    let cell = point.map_or(Ok(ResolvedCell::Air), &mut resolve)?;
                    if let Some(a) = cell.anchor() {
                        if a.coord.chunk_coord() != c && Some(a.coord) != point {
                            external_anchors.insert(a.coord, a);
                        }
                        let id = a.value.palette_id;
                        let entry = self.entry(a.value)?;
                        if palette.get(id).is_none() {
                            if let Some((_, faces, _)) = entry.visual.block() {
                                for f in CubeFace::ALL {
                                    palette.bind(self.palette.binding(faces.for_face(f)));
                                }
                            }
                            palette.insert_validated(entry.clone());
                        }
                    }
                    cells.push(cell);
                }
            }
        }
        Ok(ResolvedChunkSnapshot {
            token,
            topology: self.topology,
            cell_size: self.cell_size,
            palette_revision: self.palette_revision,
            rules_revision: self.rules_revision,
            external_anchors,
            palette,
            cells: cells.into_boxed_slice(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nara_asset::AssetProductRef;

    fn assert_snapshot_eq(actual: &ResolvedChunkSnapshot, expected: &ResolvedChunkSnapshot) {
        assert_eq!(actual.token, expected.token);
        assert_eq!(actual.topology, expected.topology);
        assert_eq!(actual.cell_size, expected.cell_size);
        assert_eq!(actual.palette_revision, expected.palette_revision);
        assert_eq!(actual.rules_revision, expected.rules_revision);
        assert_eq!(actual.external_anchors, expected.external_anchors);
        assert_eq!(actual.palette(), expected.palette());
        assert_eq!(actual.cells(), expected.cells());
    }

    fn check_parity(map: &GridMap3d, chunk: C) {
        let fast = map.snapshot(chunk);
        let reference = map.snapshot_with(chunk, |p| Ok(map.resolve_cell(p)));
        match (fast, reference) {
            (Ok(a), Ok(b)) => assert_snapshot_eq(&a, &b),
            (Err(a), Err(b)) => {
                assert_eq!(std::mem::discriminant(&a), std::mem::discriminant(&b));
            }
            (a, b) => panic!("snapshot mismatch for {chunk:?}: fast={a:?} ref={b:?}"),
        }
    }

    #[test]
    fn cached_neighborhood_snapshot_matches_reference_resolve_cell() {
        let mesh = AssetProductRef::from_bytes([11; 32]).unwrap();
        let id = |n| PaletteId::new(n).unwrap();

        // 1. Cube: dense chunk, empty chunk, cross-chunk multi-cell anchors,
        //    unloaded neighbors, rules, and i32::MIN / i32::MAX overflow edges.
        let mut pal = GridCellPalette::for_topology(GridTopology::Cube);
        pal.insert(GridPaletteEntry::new(id(1), "solid", GridBlockShape::Solid))
            .unwrap();
        pal.insert(GridPaletteEntry::new(
            id(2),
            "slab",
            GridBlockShape::Slab { height: 0.5 },
        ))
        .unwrap();
        let mut big = GridPaletteEntry::new(id(3), "beam", GridBlockShape::Solid);
        big.footprint = [4, 2, 3];
        pal.insert(big).unwrap();
        let mut kit = GridPaletteEntry::new(id(4), "kit", GridBlockShape::Solid);
        kit.footprint = [3, 4, 2];
        kit.visual = VisualRepr::KitMesh {
            mesh,
            pivot_offset: Vec3::ZERO,
            visual_bounds_overshoot: Vec3::ZERO,
            double_sided: false,
        };
        pal.insert(kit).unwrap();
        let mut logical = GridPaletteEntry::new(id(5), "logical", GridBlockShape::Solid);
        logical.visual = VisualRepr::AutoTileLogical {
            ruleset_id: 9,
            fallback_shape: GridBlockShape::Solid,
            faces: FaceMaterialSlots::all(GridMaterialSlotId(1)),
            uv_scale: 1.,
        };
        pal.insert(logical).unwrap();

        let mut map = GridMap3d::new(Vec3::ONE, GridTopology::Cube, pal).unwrap();
        map.set_rules(RuleTileResolver {
            rules: vec![RuleTile {
                ruleset_id: 9,
                required: 1 << CubeFace::PosX as u8,
                forbidden: 0,
                target: id(2),
                yaw: Yaw4::Rot90,
            }],
        })
        .unwrap();

        // Empty chunk parity before any writes.
        check_parity(&map, C::default());

        let mut patch = GridMap3dPatch::new();
        // Dense corner of chunk (0,0,0) + neighbor chunks.
        for z in -1..=3 {
            for y in 0..=2 {
                for x in -1..=3 {
                    patch
                        .set_cell(&map, P::new(x, y, z), GridCellValue::new(id(1)))
                        .unwrap();
                }
            }
        }
        // AutoTileLogical on the +X edge of chunk (0,0,0) and inside halo.
        patch
            .set_cell(&map, P::new(15, 0, 5), GridCellValue::new(id(5)))
            .unwrap();
        patch
            .set_cell(&map, P::new(16, 0, 5), GridCellValue::new(id(1)))
            .unwrap();
        patch
            .set_cell(&map, P::new(15, 0, 10), GridCellValue::new(id(5)))
            .unwrap();
        // Cross-chunk multi-cell piece anchored in (-1, 0, 0) extending into (0, 0, 0).
        patch
            .place_piece(
                &map,
                P::new(-2, 8, 8),
                GridCellValue::new(id(3)),
                OverlapPolicy::Reject,
            )
            .unwrap();
        // Cross-chunk multi-cell kit anchored in (0, 0, 0) extending into (1, 0, 0).
        let mut kit_val = GridCellValue::new(id(4));
        kit_val.orientation = GridOrientation::from_yaw4(Yaw4::Rot90).with_mirror_x(true);
        patch
            .place_piece(&map, P::new(14, 6, 12), kit_val, OverlapPolicy::Reject)
            .unwrap();
        patch.apply(&mut map).unwrap();

        // Unload a neighbor chunk so halo sees Unavailable AND rule sees unknown face.
        let unloaded_neighbor = C::new(0, 0, 1);
        map.unload_chunk(unloaded_neighbor).unwrap();
        check_parity(&map, C::default());
        check_parity(&map, C::new(-1, 0, 0));
        check_parity(&map, C::new(1, 0, 0));
        // Unloaded center chunk returns ChunkUnloaded identically.
        assert!(matches!(
            map.snapshot(unloaded_neighbor),
            Err(E::ChunkUnloaded(c)) if c == unloaded_neighbor
        ));
        check_parity(&map, unloaded_neighbor);

        // Overflow-edge chunks near i32::MIN and i32::MAX.
        let min_chunk = C::new(i32::MIN / 16, 0, 0);
        let max_chunk = C::new(i32::MAX / 16, 0, 0);
        let mut edge_patch = GridMap3dPatch::new();
        edge_patch
            .set_cell(&map, min_chunk.origin().unwrap(), GridCellValue::new(id(1)))
            .unwrap();
        edge_patch
            .set_cell(
                &map,
                max_chunk.cell(CHUNK_VOLUME - 1).unwrap(),
                GridCellValue::new(id(2)),
            )
            .unwrap();
        edge_patch.apply(&mut map).unwrap();
        check_parity(&map, min_chunk);
        check_parity(&map, max_chunk);
        assert!(matches!(
            map.snapshot(C::new(i32::MAX, 0, 0)),
            Err(E::CoordinateOverflow)
        ));
        check_parity(&map, C::new(i32::MAX, 0, 0));

        // 2. Cube: AutoTileLogical at halo (-1, 0, 0) inspecting -X neighbor (-2, 0, 0)
        //    which is a follower of a [16, 1, 1] piece anchored at (-17, 0, 0) in chunk (-2, 0, 0),
        //    exercising the out-of-3x3x3 anchor lookup fallback.
        {
            let mut lpal = GridCellPalette::for_topology(GridTopology::Cube);
            lpal.insert(GridPaletteEntry::new(id(1), "solid", GridBlockShape::Solid))
                .unwrap();
            let mut beam16 = GridPaletteEntry::new(id(2), "beam16", GridBlockShape::Solid);
            beam16.footprint = [16, 1, 1];
            lpal.insert(beam16).unwrap();
            let mut logical = GridPaletteEntry::new(id(3), "logical", GridBlockShape::Solid);
            logical.visual = VisualRepr::AutoTileLogical {
                ruleset_id: 1,
                fallback_shape: GridBlockShape::Solid,
                faces: FaceMaterialSlots::all(GridMaterialSlotId(1)),
                uv_scale: 1.,
            };
            lpal.insert(logical).unwrap();
            let mut lmap = GridMap3d::new(Vec3::ONE, GridTopology::Cube, lpal).unwrap();
            lmap.set_rules(RuleTileResolver {
                rules: vec![RuleTile {
                    ruleset_id: 1,
                    required: 1 << CubeFace::NegX as u8,
                    forbidden: 0,
                    target: id(1),
                    yaw: Yaw4::Rot0,
                }],
            })
            .unwrap();
            let mut lpatch = GridMap3dPatch::new();
            lpatch
                .place_piece(
                    &lmap,
                    P::new(-17, 0, 0),
                    GridCellValue::new(id(2)),
                    OverlapPolicy::Reject,
                )
                .unwrap()
                .set_cell(&lmap, P::new(-1, 0, 0), GridCellValue::new(id(3)))
                .unwrap();
            lpatch.apply(&mut lmap).unwrap();
            let snap = lmap.snapshot(C::default()).unwrap();
            assert_eq!(
                snap.cell([-1, 0, 0])
                    .unwrap()
                    .anchor()
                    .unwrap()
                    .value
                    .palette_id,
                id(1)
            );
            check_parity(&lmap, C::default());
        }

        // 3. Hex: cross-chunk multi-cell piece anchored outside chunk 0 with external_anchors.
        for t in [GridTopology::HexPointyPrism, GridTopology::HexFlatPrism] {
            let mut hpal = GridCellPalette::for_topology(t);
            let mut long = GridPaletteEntry::new(id(1), "hex-span", GridBlockShape::Solid);
            long.footprint = [8, 1, 8];
            hpal.insert(long).unwrap();
            let mut hmap = GridMap3d::new(Vec3::ONE, t, hpal).unwrap();
            let ext_anchor = P::new(-3, 0, 0);
            GridMap3dPatch::new()
                .place_piece(
                    &hmap,
                    ext_anchor,
                    GridCellValue::new(id(1)),
                    OverlapPolicy::Reject,
                )
                .unwrap()
                .apply(&mut hmap)
                .unwrap();
            let snap = hmap.snapshot(C::default()).unwrap();
            assert!(snap.external_anchors.contains_key(&ext_anchor));
            check_parity(&hmap, C::default());
        }
    }
}
