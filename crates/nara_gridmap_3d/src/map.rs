mod residency;
use crate::{GridCellCoord as P, GridChunkCoord as C, GridMap3dError as E, *};
use nara_core::Vec3;
use nara_ecs::Component;
pub use residency::UnloadedChunkGroups;
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::atomic::{AtomicU64, Ordering},
};
#[derive(Debug, thiserror::Error)]
pub enum GridMap3dError {
    #[error("missing or obstructed tactical span {0:?}")]
    InvalidTacticalSpan(TacticalSpanId),
    #[error("invalid or duplicate tactical edge {0:?}")]
    InvalidDynamicEdge(DynamicTacticalEdgeId),
    #[error("invalid tactical overlay dimensions or coordinates")]
    InvalidOverlayGeometry,
    #[error("cell dimensions must be positive and finite")]
    InvalidCellSize,
    #[error("invalid palette entry {0}")]
    InvalidEntry(u16),
    #[error("duplicate palette entry {0}")]
    DuplicateEntry(u16),
    #[error("unknown palette entry {0}")]
    UnknownEntry(u16),
    #[error("stale patch at {0:?}")]
    Conflict(P),
    #[error("map or palette changed")]
    StalePatch,
    #[error("grid counter exhausted")]
    RevisionOverflow,
    #[error("invalid geometry at {0:?}")]
    InvalidGeometry(P),
    #[error("chunk {0:?} exceeds bake budget")]
    BakeBudgetExceeded(C),
    #[error("invalid orientation for lattice")]
    InvalidOrientation,
    #[error("coordinate overflow")]
    CoordinateOverflow,
    #[error("invalid piece at {0:?}")]
    InvalidPiece(P),
    #[error("chunk {0:?} is unloaded")]
    ChunkUnloaded(C),
    #[error("chunk {0:?} is pinned")]
    ChunkPinned(C),
    #[error("occupied at {0:?}")]
    Overlap(P),
    #[error("use place_piece for a multi-cell entry")]
    MultiCellRequiresPlacePiece,
    #[error("operation exceeds edit budget")]
    EditBudgetExceeded,
    #[error("operation requires cubic topology")]
    UnsupportedTopology,
    #[error("invalid ray interval")]
    InvalidRay,
    #[error(transparent)]
    Mesh(#[from] nara_asset::model::MeshAssetError),
    #[error(transparent)]
    Assembly(#[from] nara_geometry_gen::GeometryGenError),
}
pub(crate) fn next(value: u64) -> Result<u64, E> {
    value.checked_add(1).ok_or(E::RevisionOverflow)
}
fn incarnation() -> Result<u64, E> {
    static ID: AtomicU64 = AtomicU64::new(1);
    ID.try_update(Ordering::Relaxed, Ordering::Relaxed, |i| i.checked_add(1))
        .map_err(|_| E::RevisionOverflow)
}
#[derive(Component, Debug)]
#[require(nara_scene::spatial::Transform)]
pub struct GridMap3d {
    pub(crate) topology: GridTopology,
    pub(crate) cell_size: Vec3,
    pub(crate) palette: GridCellPalette,
    pub(crate) chunks: BTreeMap<C, Chunk16>,
    pub(crate) ledger: ChunkLedger,
    pub(crate) spans: PieceSpanIndex,
    pub(crate) map_incarnation: u64,
    pub(crate) rollback_epoch: u64,
    pub(crate) palette_revision: u64,
    pub(crate) rules_revision: u64,
    pub(crate) rules: CompiledFaceRules,
}
impl Default for GridMap3d {
    fn default() -> Self {
        Self::new(Vec3::ONE, GridTopology::Cube, GridCellPalette::new())
            .expect("map incarnation exhausted")
    }
}
impl Clone for GridMap3d {
    fn clone(&self) -> Self {
        Self {
            map_incarnation: incarnation().expect("map incarnation exhausted"),
            topology: self.topology,
            cell_size: self.cell_size,
            palette: self.palette.clone(),
            chunks: self.chunks.clone(),
            ledger: self.ledger.clone(),
            spans: self.spans.clone(),
            rollback_epoch: self.rollback_epoch,
            palette_revision: self.palette_revision,
            rules_revision: self.rules_revision,
            rules: self.rules.clone(),
        }
    }
}
impl GridMap3d {
    pub fn new(
        cell_size: Vec3,
        topology: GridTopology,
        mut palette: GridCellPalette,
    ) -> Result<Self, E> {
        if !cell_size.is_finite() || cell_size.min_element() <= 0. {
            return Err(E::InvalidCellSize);
        }
        palette.validate_for(topology)?;
        Ok(Self {
            topology,
            cell_size,
            palette,
            chunks: Default::default(),
            ledger: Default::default(),
            spans: Default::default(),
            map_incarnation: incarnation()?,
            rollback_epoch: 0,
            palette_revision: 0,
            rules_revision: 0,
            rules: Default::default(),
        })
    }
    /// Map-local extent of the full chunk, including the overhang of hexagonal caps.
    pub fn chunk_local_bounds_f64(&self, coord: C) -> Result<([f64; 3], [f64; 3]), E> {
        self.topology.chunk_local_bounds_f64(coord, self.cell_size)
    }
    pub fn cell_size(&self) -> Vec3 {
        self.cell_size
    }
    pub fn topology(&self) -> GridTopology {
        self.topology
    }
    pub fn palette(&self) -> &GridCellPalette {
        &self.palette
    }
    pub fn palette_revision(&self) -> u64 {
        self.palette_revision
    }
    pub fn rules_revision(&self) -> u64 {
        self.rules_revision
    }
    pub fn ledger(&self) -> &ChunkLedger {
        &self.ledger
    }
    pub fn piece_spans(&self) -> &PieceSpanIndex {
        &self.spans
    }
    pub fn chunk(&self, c: C) -> Option<&Chunk16> {
        self.chunks.get(&c)
    }
    pub fn chunk_revision(&self, c: C) -> u64 {
        self.ledger.stamp(c).revision
    }
    pub fn advance_rollback_epoch(&mut self) -> Result<(), E> {
        self.rollback_epoch = next(self.rollback_epoch)?;
        Ok(())
    }
    pub fn insert_palette_entry(&mut self, e: GridPaletteEntry) -> Result<(), E> {
        let rev = next(self.palette_revision)?;
        self.palette.insert(e)?;
        self.palette_revision = rev;
        Ok(())
    }
    pub fn bind_material(&mut self, b: GridMaterialBinding) -> Result<(), E> {
        self.palette_revision = next(self.palette_revision)?;
        self.palette.bind(b);
        for ch in self.chunks.values_mut() {
            ch.dirty |= ChunkDirtyDomains::RENDER_TERRAIN;
        }
        Ok(())
    }
    pub fn occupied_chunks(&self) -> impl Iterator<Item = C> + '_ {
        self.chunks.keys().copied()
    }
    pub fn cells(&self) -> impl Iterator<Item = (P, PackedCell)> + '_ {
        self.chunks
            .iter()
            .flat_map(|(&c, ch)| ch.iter().map(move |(i, v)| (c.cell(i).unwrap(), v)))
    }
    /// Includes unloaded destinations that had no occupied cells.
    pub fn has_unloaded_chunks(&self) -> bool {
        !self.ledger.unloaded_chunks.is_empty()
    }
    pub fn residency(&self, c: C) -> ChunkResidency {
        self.ledger.stamp(c).residency
    }
    pub fn state(&self, p: P) -> GridCellState {
        if self.residency(p.chunk_coord()) == ChunkResidency::Unloaded {
            GridCellState::Unavailable
        } else {
            self.packed(p)
                .map_or(GridCellState::Air, GridCellState::Occupied)
        }
    }
    pub fn packed(&self, p: P) -> Option<PackedCell> {
        let ch = self.chunk(p.chunk_coord())?;
        let i = p.index();
        ch.occupied(i).then(|| ch.cells()[i])
    }
    pub fn anchor_at(&self, p: P) -> Option<(P, GridCellValue)> {
        let cell = self.packed(p)?;
        if let Some(delta) = cell.offset() {
            let a = p.checked_add(delta.map(i32::from))?;
            Some((a, self.packed(a)?.value()?))
        } else {
            Some((p, cell.value()?))
        }
    }
    pub fn cell(&self, p: P) -> Option<GridCellValue> {
        Some(self.anchor_at(p)?.1)
    }
    pub(crate) fn entry(&self, v: GridCellValue) -> Result<&GridPaletteEntry, E> {
        GridOrientation::decode(self.topology, v.orientation.raw()).ok_or(E::InvalidOrientation)?;
        self.palette
            .get(v.palette_id)
            .ok_or(E::UnknownEntry(v.palette_id.get()))
    }
    pub(crate) fn expand(
        &self,
        a: P,
        v: GridCellValue,
        mut visit: impl FnMut(P, PackedCell) -> Result<(), E>,
    ) -> Result<(), E> {
        let e = self.entry(v)?;
        if e.footprint == [1; 3] {
            return visit(a, PackedCell::anchor(v));
        }
        for local in e.offsets() {
            let d = v
                .orientation
                .transform_offset(self.topology, local)
                .ok_or(E::InvalidOrientation)?;
            let p = a.checked_add(d).ok_or(E::CoordinateOverflow)?;
            let cell = if a == p {
                PackedCell::anchor(v)
            } else {
                PackedCell::follower(d.map(|x| (-x) as i8), e.blocks_los)
                    .ok_or(E::InvalidPiece(p))?
            };
            visit(p, cell)?
        }
        Ok(())
    }
    /// Acknowledge only work built from the current generation.
    pub fn acknowledge(&mut self, token: &PublicationToken, domains: ChunkDirtyDomains) -> bool {
        if !self.is_token_current(token) {
            return false;
        }
        if let Some(chunk) = self.chunks.get_mut(&token.chunk) {
            chunk.dirty.remove(domains);
        }
        true
    }
    pub fn unload_chunk(&mut self, c: C) -> Result<UnloadedChunks, E> {
        self.unload_chunks(&[c])
    }
    pub fn unload_chunks(&mut self, coords: &[C]) -> Result<UnloadedChunks, E> {
        let set = self.transitions(coords, ChunkResidency::Unloaded)?;
        let destinations = set.into_iter().map(|c| (c, 0)).collect();
        let mut batch = UnloadedChunks::empty(self);
        self.detach_groups(destinations, std::slice::from_mut(&mut batch))?;
        Ok(batch)
    }
    /// Load empty destinations for a fresh stream.
    pub fn load_chunk(&mut self, c: C) -> Result<(), E> {
        self.load_chunks(&[c])
    }
    pub fn load_chunks(&mut self, coords: &[C]) -> Result<(), E> {
        for c in self.transitions(coords, ChunkResidency::Loaded)? {
            self.transition(c, ChunkResidency::Loaded);
        }
        Ok(())
    }
    /// Restore an evicted footprint without exposing intermediate empty chunks.
    pub fn reload_chunks(&mut self, batch: UnloadedChunks) -> Result<(), E> {
        self.validate_reload(&batch)?;
        self.install_batch(batch);
        Ok(())
    }
    fn validate_reload(&self, batch: &UnloadedChunks) -> Result<(), E> {
        if batch.incarnation != self.map_incarnation || batch.epoch != self.rollback_epoch {
            return Err(E::StalePatch);
        }
        for (&c, &g) in &batch.generations {
            let s = self.ledger.stamp(c);
            if s.residency != ChunkResidency::Unloaded || s.residency_gen != g {
                return Err(E::StalePatch);
            }
            next(s.revision)?;
            next(s.residency_gen)?;
        }
        Ok(())
    }
    fn install_batch(&mut self, batch: UnloadedChunks) {
        for &c in batch.generations.keys() {
            self.transition(c, ChunkResidency::Loaded);
        }
        for (c, mut ch) in batch.chunks {
            ch.revision = self.chunk_revision(c);
            ch.dirty = ChunkDirtyDomains::ALL;
            self.chunks.insert(c, ch);
        }
        self.spans.restore(batch.spans);
    }
    fn transitions(&self, coords: &[C], target: ChunkResidency) -> Result<BTreeSet<C>, E> {
        let mut set = BTreeSet::new();
        for &c in coords {
            c.origin().ok_or(E::CoordinateOverflow)?;
            let s = self.ledger.stamp(c);
            if s.residency != target {
                next(s.revision)?;
                next(s.residency_gen)?;
                set.insert(c);
            }
        }
        Ok(set)
    }
    fn transition(&mut self, c: C, residency: ChunkResidency) {
        let s = self.ledger.stamps.entry(c).or_default();
        s.revision += 1;
        s.residency_gen += 1;
        s.residency = residency;
        self.ledger.emptied_chunks.remove(&c);
        if residency == ChunkResidency::Unloaded {
            self.ledger.unloaded_chunks.insert(c);
        } else {
            self.ledger.unloaded_chunks.remove(&c);
        }
        for d in P::new(-1, -1, -1).through(P::new(1, 1, 1)) {
            if let Some(n) = c.checked_add(d.array())
                && let Some(ch) = self.chunks.get_mut(&n)
            {
                ch.dirty = ChunkDirtyDomains::ALL;
            }
        }
    }
}

impl GridTopology {
    /// Evaluate an extent even when the original map has since changed lattice or scale.
    pub fn chunk_local_bounds_f64(self, coord: C, size: Vec3) -> Result<([f64; 3], [f64; 3]), E> {
        let first = coord.origin().ok_or(E::CoordinateOverflow)?;
        let last = coord.cell(CHUNK_VOLUME - 1).ok_or(E::CoordinateOverflow)?;
        if !self.is_hex() {
            let upper = last.array().map(|v| i64::from(v) + 1);
            return Ok((
                self.local_origin(first, size)
                    .ok_or(E::CoordinateOverflow)?,
                self.lattice_origin(upper, size)
                    .ok_or(E::CoordinateOverflow)?,
            ));
        }
        // Both axial basis vectors are monotone in XZ.
        let ring = |cell, face| {
            self.hex_corners(cell, size, face)
                .ok_or(E::CoordinateOverflow)
        };
        let mut min = [f64::INFINITY; 3];
        let mut max = [f64::NEG_INFINITY; 3];
        for point in ring(first, HexFace::NegY)? {
            for i in 0..3 {
                min[i] = min[i].min(point[i]);
            }
        }
        for point in ring(last, HexFace::PosY)? {
            for i in 0..3 {
                max[i] = max[i].max(point[i]);
            }
        }
        Ok((min, max))
    }
}
