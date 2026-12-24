use crate::{
    GridCellCoord, GridCellPalette, GridCellValue, GridChunkCoord, GridFace, GridPaletteEntry,
};
use nara_core::Vec3;
use nara_ecs::Component;
use std::collections::{BTreeMap, BTreeSet};

#[derive(Debug, thiserror::Error)]
pub enum GridMap3dError {
    #[error("cell size must be positive and finite")]
    InvalidCellSize,
    #[error("chunk size must be between 1 and 64")]
    InvalidChunkSize,
    #[error("invalid shape dimensions or UV scale for palette entry {0}")]
    InvalidEntry(u16),
    #[error("duplicate palette entry {0}")]
    DuplicateEntry(u16),
    #[error("unknown palette entry {0}")]
    UnknownEntry(u16),
    #[error("patch precondition failed at {0:?}")]
    Conflict(GridCellCoord),
    #[error("chunk revision exhausted")]
    RevisionOverflow,
    #[error("geometry cannot be represented at {0:?}")]
    InvalidGeometry(GridCellCoord),
    #[error("chunk {0:?} exceeds the geometry bake budget")]
    BakeBudgetExceeded(GridChunkCoord),
    #[error(transparent)]
    Mesh(#[from] nara_asset::model::MeshAssetError),
}

#[derive(Debug, Clone, Default)]
struct Chunk {
    members: BTreeSet<GridCellCoord>,
    revision: u64,
}

/// Sparse authored cells. Only patch application mutates cells and the derived chunk index.
#[derive(Component, Clone, Debug)]
pub struct GridMap3d {
    cell_size: Vec3,
    chunk_size: u32,
    palette: GridCellPalette,
    cells: BTreeMap<GridCellCoord, GridCellValue>,
    chunks: BTreeMap<GridChunkCoord, Chunk>,
}

impl Default for GridMap3d {
    fn default() -> Self {
        Self {
            cell_size: Vec3::ONE,
            chunk_size: 8,
            palette: GridCellPalette::default(),
            cells: BTreeMap::new(),
            chunks: BTreeMap::new(),
        }
    }
}

impl GridMap3d {
    pub fn new(
        cell_size: Vec3,
        chunk_size: u32,
        palette: GridCellPalette,
    ) -> Result<Self, GridMap3dError> {
        if !cell_size.is_finite() || cell_size.min_element() <= 0.0 {
            return Err(GridMap3dError::InvalidCellSize);
        }
        if !(1..=64).contains(&chunk_size) {
            return Err(GridMap3dError::InvalidChunkSize);
        }
        Ok(Self {
            cell_size,
            chunk_size,
            palette,
            ..Self::default()
        })
    }
    pub fn cell_size(&self) -> Vec3 {
        self.cell_size
    }
    pub fn chunk_size(&self) -> u32 {
        self.chunk_size
    }
    pub fn palette(&self) -> &GridCellPalette {
        &self.palette
    }
    pub fn insert_palette_entry(&mut self, entry: GridPaletteEntry) -> Result<(), GridMap3dError> {
        self.palette.insert(entry)
    }
    pub fn cells(&self) -> &BTreeMap<GridCellCoord, GridCellValue> {
        &self.cells
    }
    pub fn cell(&self, p: GridCellCoord) -> Option<GridCellValue> {
        self.cells.get(&p).copied()
    }
    /// Occupied coordinates in an inclusive box, ordered by X, Y, then Z.
    pub fn cells_in_box(
        &self,
        min: GridCellCoord,
        max: GridCellCoord,
    ) -> impl Iterator<Item = GridCellCoord> + '_ {
        self.cells
            .range(min..=max.max(min))
            .map(|(&p, _)| p)
            .filter(move |p| p.inside(min, max))
    }
    pub fn chunk_revision(&self, c: GridChunkCoord) -> u64 {
        self.chunks.get(&c).map_or(0, |chunk| chunk.revision)
    }
    pub fn occupied_chunks(&self) -> impl Iterator<Item = GridChunkCoord> + '_ {
        self.chunks
            .iter()
            .filter(|(_, chunk)| !chunk.members.is_empty())
            .map(|(&c, _)| c)
    }
    pub(crate) fn chunk_cells(
        &self,
        c: GridChunkCoord,
    ) -> impl Iterator<Item = (GridCellCoord, GridCellValue)> + '_ {
        self.chunks
            .get(&c)
            .into_iter()
            .flat_map(|chunk| &chunk.members)
            .map(|&p| (p, self.cells[&p]))
    }
    pub(crate) fn write(&mut self, p: GridCellCoord, v: Option<GridCellValue>) {
        let chunk = self
            .chunks
            .entry(p.chunk_coord(self.chunk_size))
            .or_default();
        if let Some(value) = v {
            self.cells.insert(p, value);
            chunk.members.insert(p);
        } else {
            self.cells.remove(&p);
            chunk.members.remove(&p);
        }
    }
    pub(crate) fn bump(&mut self, c: GridChunkCoord) {
        self.chunks.entry(c).or_default().revision += 1;
    }
    pub(crate) fn entry_at(&self, p: GridCellCoord) -> Option<&GridPaletteEntry> {
        self.palette.get(self.cell(p)?.palette_id)
    }

    /// Hash authored inputs and boundary occlusion, independently of insertion order and history.
    pub fn chunk_digest(&self, c: GridChunkCoord) -> [u8; 32] {
        let mut h = blake3::Hasher::new();
        h.update(b"nara.GridMap3d.chunk.v1");
        h.update(&self.chunk_size.to_le_bytes());
        for size in self.cell_size.to_array() {
            h.update(&size.to_le_bytes());
        }
        for axis in [c.x, c.y, c.z] {
            h.update(&axis.to_le_bytes());
        }
        let count = self
            .chunks
            .get(&c)
            .map_or(0, |chunk| chunk.members.len() as u32);
        h.update(&count.to_le_bytes());
        let mut ids = BTreeSet::new();
        for (p, v) in self.chunk_cells(c) {
            for axis in [p.x, p.y, p.z] {
                h.update(&axis.to_le_bytes());
            }
            h.update(&v.palette_id.to_le_bytes());
            h.update(&[v.orientation as u8, v.layer]);
            ids.insert(v.palette_id);
            let mut mask = [0; 6];
            if self.entry_at(p).is_some_and(GridPaletteEntry::occluder) {
                for face in GridFace::ALL {
                    if let Some(q) = p.neighbor(face)
                        && q.chunk_coord(self.chunk_size) != c
                        && let Some(other) = self.entry_at(q).filter(|e| e.occluder())
                    {
                        mask[face as usize] = 1 + other.solid_collider as u8;
                    }
                }
            }
            h.update(&mask);
        }
        h.update(&(ids.len() as u32).to_le_bytes());
        for id in ids {
            if let Some(entry) = self.palette.get(id) {
                entry.hash_into(&mut h);
            }
        }
        *h.finalize().as_bytes()
    }
}
