use crate::{CHUNK_VOLUME, GridCellCoord as P, GridChunkCoord as C, PackedCell};
use std::collections::{BTreeMap, BTreeSet};
#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
pub struct ChunkDirtyDomains(u8);
impl ChunkDirtyDomains {
    pub const RENDER_TERRAIN: Self = Self(1);
    pub const RENDER_INSTANCES: Self = Self(2);
    pub const PHYSICS_COLLIDER: Self = Self(4);
    pub const NAV_TACTICAL: Self = Self(8);
    pub const NAV_MESH_TILE: Self = Self(16);
    pub const ALL: Self = Self(31);
    pub const fn contains(self, rhs: Self) -> bool {
        self.0 & rhs.0 == rhs.0
    }
    pub const fn is_empty(self) -> bool {
        self.0 == 0
    }
}
impl std::ops::BitOr for ChunkDirtyDomains {
    type Output = Self;
    fn bitor(self, rhs: Self) -> Self {
        Self(self.0 | rhs.0)
    }
}
impl std::ops::BitOrAssign for ChunkDirtyDomains {
    fn bitor_assign(&mut self, rhs: Self) {
        self.0 |= rhs.0
    }
}
#[derive(Clone, Debug)]
pub struct Chunk16 {
    cells: Box<[PackedCell; CHUNK_VOLUME]>,
    occupancy: [u64; 64],
    pub occupied_count: u16,
    pub revision: u64,
    pub dirty: ChunkDirtyDomains,
}
impl Default for Chunk16 {
    fn default() -> Self {
        Self {
            cells: Box::new([PackedCell::AIR; CHUNK_VOLUME]),
            occupancy: [0; 64],
            occupied_count: 0,
            revision: 0,
            dirty: Default::default(),
        }
    }
}
impl Chunk16 {
    pub fn cells(&self) -> &[PackedCell; CHUNK_VOLUME] {
        &self.cells
    }
    pub fn occupancy(&self) -> &[u64; 64] {
        &self.occupancy
    }
    pub fn occupied(&self, index: usize) -> bool {
        index < CHUNK_VOLUME && self.occupancy[index / 64] & (1 << (index % 64)) != 0
    }
    pub fn iter(&self) -> impl Iterator<Item = (usize, PackedCell)> + '_ {
        self.occupancy
            .iter()
            .enumerate()
            .flat_map(|(i, &bits)| {
                let mut word = bits;
                std::iter::from_fn(move || {
                    if word == 0 {
                        return None;
                    }
                    let j = word.trailing_zeros() as usize;
                    word &= word - 1;
                    Some(i * 64 + j)
                })
            })
            .map(|i| (i, self.cells[i]))
    }
    pub(crate) fn write(&mut self, i: usize, value: PackedCell) {
        let mask = 1 << (i % 64);
        let old = self.occupied(i);
        if value == PackedCell::AIR {
            self.occupancy[i / 64] &= !mask;
            self.occupied_count -= u16::from(old)
        } else {
            self.occupancy[i / 64] |= mask;
            self.occupied_count += u16::from(!old)
        }
        self.cells[i] = value;
    }
}
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ChunkResidency {
    #[default]
    Loaded,
    Unloaded,
}
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ChunkStamp {
    pub residency: ChunkResidency,
    pub residency_gen: u64,
    pub revision: u64,
}
#[derive(Clone, Debug, Default)]
pub struct ChunkLedger {
    pub(crate) stamps: BTreeMap<C, ChunkStamp>,
    pub emptied_chunks: BTreeSet<C>,
    pub unloaded_chunks: BTreeSet<C>,
}
impl ChunkLedger {
    pub fn stamp(&self, c: C) -> ChunkStamp {
        self.stamps.get(&c).copied().unwrap_or_default()
    }
}
#[derive(Clone, Debug, Default)]
pub struct PieceSpanIndex {
    spans: BTreeMap<P, BTreeSet<C>>,
    by_chunk: BTreeMap<C, BTreeSet<P>>,
}
impl PieceSpanIndex {
    pub(crate) fn iter(&self) -> impl Iterator<Item = (&P, &BTreeSet<C>)> {
        self.spans.iter()
    }
    pub(crate) fn owners(&self, c: C) -> impl Iterator<Item = P> + '_ {
        self.by_chunk.get(&c).into_iter().flatten().copied()
    }
    pub(crate) fn insert(&mut self, anchor: P, span: BTreeSet<C>) {
        self.remove(&anchor);
        for &c in &span {
            self.by_chunk.entry(c).or_default().insert(anchor);
        }
        self.spans.insert(anchor, span);
    }
    pub(crate) fn remove(&mut self, anchor: &P) -> Option<BTreeSet<C>> {
        let span = self.spans.remove(anchor)?;
        for c in &span {
            let owners = self.by_chunk.get_mut(c).expect("indexed span");
            owners.remove(anchor);
            if owners.is_empty() {
                self.by_chunk.remove(c);
            }
        }
        Some(span)
    }
    pub(crate) fn extend(&mut self, spans: impl IntoIterator<Item = (P, BTreeSet<C>)>) {
        for (p, span) in spans {
            self.insert(p, span);
        }
    }
    pub(crate) fn restore(&mut self, other: Self) {
        self.extend(other.spans);
    }
    /// Edges from each anchor chunk to the other chunks containing its followers.
    pub fn chunk_links(&self) -> impl Iterator<Item = (C, C)> + '_ {
        self.spans.iter().flat_map(|(anchor, span)| {
            let a = anchor.chunk_coord();
            span.iter()
                .copied()
                .filter(move |&b| a != b)
                .map(move |b| (a, b))
        })
    }
    pub fn pins(&self, c: C) -> usize {
        self.by_chunk.get(&c).map_or(0, BTreeSet::len)
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GridCellState {
    Air,
    Occupied(PackedCell),
    Unavailable,
}

/// Detached whole pieces. Only this map can reinstall a batch, once, while
/// every destination is still in its original unloaded generation.
#[derive(Clone, Debug)]
pub struct UnloadedChunks {
    pub(crate) incarnation: u64,
    pub(crate) epoch: u64,
    pub(crate) generations: BTreeMap<C, u64>,
    pub(crate) chunks: BTreeMap<C, Chunk16>,
    pub(crate) spans: PieceSpanIndex,
}
impl ChunkDirtyDomains {
    pub fn remove(&mut self, flags: Self) {
        self.0 &= !flags.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn reverse_owners_track_shared_chunks_and_removal() {
        let mut index = PieceSpanIndex::default();
        let c = C::new(1, 0, 0);
        let a = P::new(15, 0, 0);
        let b = P::new(15, 1, 0);
        for p in [a, b] {
            index.insert(p, BTreeSet::from([p.chunk_coord(), c]));
        }
        assert_eq!(index.owners(c).collect::<Vec<_>>(), [a, b]);
        index.remove(&a);
        assert_eq!(index.owners(c).collect::<Vec<_>>(), [b]);
        index.remove(&b);
        assert_eq!(index.owners(c).count(), 0);
        assert_eq!(index.pins(a.chunk_coord()), 0);
    }
}
