//! Editable tiled terrain. Coordinates are in grid cells, one world unit per cell.
//! Tiles share their border vertices. Foliage has one stable slot per cell.
use std::collections::BTreeSet;

mod corridor;
pub use corridor::{TerrainSplineCorridor, bake_spline_corridor_into_heightfield};

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum TerrainBrushKind {
    Raise,
    Lower,
    Flatten,
    Smooth,
    WeightLayer(u8),
    EraseFoliage,
    RestoreFoliage,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TerrainBrushStroke {
    pub kind: TerrainBrushKind,
    pub center: [f32; 2],
    pub radius: f32,
    /// Height delta for sculpting, blend factor for smoothing, flattening and painting.
    pub strength: f32,
    pub flatten_height: f32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum TerrainBrushError {
    #[error("invalid terrain dimensions or navigation radius")]
    InvalidGrid,
    #[error("invalid brush parameters or result")]
    InvalidStroke,
    #[error("patch does not match this grid or current values")]
    Conflict,
    #[error("invalid terrain snapshot")]
    InvalidSnapshot,
}

/// Inclusive sample coordinates, ordered X then Z.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TerrainDirtyRect {
    pub min: [u32; 2],
    pub max: [u32; 2],
}

impl TerrainDirtyRect {
    fn expanded(self, margin: u32, last: [u32; 2]) -> Self {
        Self {
            min: self.min.map(|v| v.saturating_sub(margin)),
            max: std::array::from_fn(|i| self.max[i].saturating_add(margin).min(last[i])),
        }
    }

    fn points(self) -> impl Iterator<Item = [u32; 2]> {
        (self.min[1]..=self.max[1])
            .flat_map(move |z| (self.min[0]..=self.max[0]).map(move |x| [x, z]))
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TerrainDirtyPropagation {
    pub affected_tiles: BTreeSet<[u32; 2]>,
    pub normal_rect: Option<TerrainDirtyRect>,
    pub physics_rect: Option<TerrainDirtyRect>,
    pub nav_rect: Option<TerrainDirtyRect>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TerrainSample {
    pub height: f32,
    /// Four splat channels with a total weight of 255.
    pub weights: [u8; 4],
}

impl TerrainSample {
    fn paint(&mut self, layer: usize, amount: f32) {
        // Transfer whole bytes to conserve the normalized channel sum.
        let mut transferred = 0;
        for (i, w) in self.weights.iter_mut().enumerate() {
            if i != layer {
                let delta = (f32::from(*w) * amount).round() as u8;
                *w -= delta;
                transferred += delta;
            }
        }
        self.weights[layer] += transferred;
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SeededFoliage {
    pub id: u32,
    pub position: [f32; 2],
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TerrainDelta<T> {
    pub index: u32,
    pub before: T,
    pub after: T,
}

impl<T: Copy> TerrainDelta<T> {
    fn destination(&self, undo: bool) -> T {
        if undo { self.before } else { self.after }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct TerrainStrokePatch {
    spec: GridSpec,
    samples: Vec<TerrainDelta<TerrainSample>>,
    deletes: Vec<TerrainDelta<bool>>,
    pub dirty: TerrainDirtyPropagation,
}

impl TerrainStrokePatch {
    pub fn sample_deltas(&self) -> &[TerrainDelta<TerrainSample>] {
        &self.samples
    }

    pub fn foliage_deltas(&self) -> &[TerrainDelta<bool>] {
        &self.deletes
    }

    pub fn is_empty(&self) -> bool {
        self.samples.is_empty() && self.deletes.is_empty()
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct GridSpec {
    tiles: [u32; 2],
    tile_cells: u32,
    nav_radius: f32,
}

impl GridSpec {
    fn last(self) -> [u32; 2] {
        self.tiles.map(|v| v * self.tile_cells)
    }

    fn count(self) -> Result<usize, TerrainBrushError> {
        use TerrainBrushError::InvalidGrid;
        if !self.nav_radius.is_finite()
            || self.nav_radius < 0.0
            || self.tile_cells == 0
            || self.tiles.contains(&0)
        {
            return Err(InvalidGrid);
        }
        let mut count = 1u32;
        for tiles in self.tiles {
            let cells = tiles.checked_mul(self.tile_cells).ok_or(InvalidGrid)?;
            count = count
                .checked_mul(cells.checked_add(1).ok_or(InvalidGrid)?)
                .ok_or(InvalidGrid)?;
        }
        // Bound allocations and keep integral cell coordinates representable as f32.
        if count > 1 << 24 {
            return Err(InvalidGrid);
        }
        Ok(count as usize)
    }

    fn index(self, [x, z]: [u32; 2]) -> u32 {
        z * (self.last()[0] + 1) + x
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct EditableTerrainGrid {
    spec: GridSpec,
    samples: Vec<TerrainSample>,
    foliage_seed: u64,
    deleted_foliage_ids: BTreeSet<u32>,
}

impl EditableTerrainGrid {
    pub fn new(
        tiles: [u32; 2],
        tile_cells: u32,
        nav_radius: f32,
        foliage_seed: u64,
    ) -> Result<Self, TerrainBrushError> {
        let spec = GridSpec {
            tiles,
            tile_cells,
            nav_radius,
        };
        let samples = vec![
            TerrainSample {
                height: 0.0,
                weights: [255, 0, 0, 0]
            };
            spec.count()?
        ];
        Ok(Self {
            spec,
            samples,
            foliage_seed,
            deleted_foliage_ids: BTreeSet::new(),
        })
    }

    pub fn tile_sample(&self, tile: [u32; 2], local: [u32; 2]) -> Option<TerrainSample> {
        let size = self.spec.tile_cells;
        if (0..2).any(|i| tile[i] >= self.spec.tiles[i] || local[i] > size) {
            return None;
        }
        let p = std::array::from_fn(|i| tile[i] * size + local[i]);
        Some(self.samples[self.spec.index(p) as usize])
    }

    pub fn foliage_seed(&self) -> u64 {
        self.foliage_seed
    }

    pub fn reseed(&mut self, seed: u64) {
        self.foliage_seed = seed;
    }

    pub fn deleted_foliage_ids(&self) -> &BTreeSet<u32> {
        &self.deleted_foliage_ids
    }

    fn tree(&self, [x, z]: [u32; 2]) -> SeededFoliage {
        let id = z * self.spec.last()[0] + x;
        // SplitMix64 jitter is independent of traversal order and manual deletions.
        let mut v = self
            .foliage_seed
            .wrapping_add((u64::from(id) + 1).wrapping_mul(0x9e3779b97f4a7c15));
        v = (v ^ (v >> 30)).wrapping_mul(0xbf58476d1ce4e5b9);
        v = (v ^ (v >> 27)).wrapping_mul(0x94d049bb133111eb);
        v ^= v >> 31;
        let jitter = |a: u64| 0.25 + (a as u16) as f32 / 131072.0;
        SeededFoliage {
            id,
            position: [x as f32 + jitter(v), z as f32 + jitter(v >> 32)],
        }
    }

    pub fn foliage(&self) -> impl Iterator<Item = SeededFoliage> {
        TerrainDirtyRect {
            min: [0; 2],
            max: self.spec.last().map(|v| v - 1),
        }
        .points()
        .map(|p| self.tree(p))
        .filter(|tree| !self.deleted_foliage_ids.contains(&tree.id))
    }

    /// Build every delta against the unchanged grid, including the smoothing kernel.
    pub fn apply_stroke(
        &mut self,
        stroke: TerrainBrushStroke,
    ) -> Result<TerrainStrokePatch, TerrainBrushError> {
        use TerrainBrushKind::*;
        if !stroke.center.into_iter().all(f32::is_finite)
            || !stroke.radius.is_finite()
            || stroke.radius <= 0.0
            || !stroke.strength.is_finite()
            || stroke.strength < 0.0
            || !stroke.flatten_height.is_finite()
            || matches!(stroke.kind, WeightLayer(4..))
        {
            return Err(TerrainBrushError::InvalidStroke);
        }
        let mut patch = TerrainStrokePatch {
            spec: self.spec,
            samples: Vec::new(),
            deletes: Vec::new(),
            dirty: TerrainDirtyPropagation::default(),
        };
        let foliage = matches!(stroke.kind, EraseFoliage | RestoreFoliage);
        let last = self.spec.last().map(|v| v - u32::from(foliage));
        let bounds = TerrainDirtyRect {
            min: stroke.center.map(|v| (v - stroke.radius).floor() as u32),
            max: std::array::from_fn(|i| {
                ((stroke.center[i] + stroke.radius).ceil() as u32).min(last[i])
            }),
        };
        for p in bounds.points() {
            let tree = foliage.then(|| self.tree(p));
            let position = tree.map_or_else(|| p.map(|v| v as f32), |tree| tree.position);
            let distance = (stroke.center[0] - position[0]).hypot(stroke.center[1] - position[1]);
            if distance >= stroke.radius {
                continue;
            }
            if let Some(tree) = tree {
                let index = tree.id;
                let before = self.deleted_foliage_ids.contains(&index);
                let after = stroke.kind == EraseFoliage;
                if before == after {
                    continue;
                }
                patch.deletes.push(TerrainDelta {
                    index,
                    before,
                    after,
                });
            } else {
                let index = self.spec.index(p);
                let before = self.samples[index as usize];
                let amount = stroke.strength * (1.0 - distance / stroke.radius);
                let mut after = before;
                match stroke.kind {
                    Raise => after.height += amount,
                    Lower => after.height -= amount,
                    Flatten | Smooth => {
                        let target = if stroke.kind == Flatten {
                            stroke.flatten_height
                        } else {
                            self.mean_height(p)
                        };
                        let t = f64::from(amount.min(1.0));
                        after.height =
                            (f64::from(before.height) * (1.0 - t) + f64::from(target) * t) as f32;
                    }
                    WeightLayer(layer) => after.paint(usize::from(layer), amount.min(1.0)),
                    EraseFoliage | RestoreFoliage => unreachable!(),
                }
                if !after.height.is_finite() {
                    return Err(TerrainBrushError::InvalidStroke);
                }
                if before == after {
                    continue;
                }
                patch.samples.push(TerrainDelta {
                    index,
                    before,
                    after,
                });
            }
            patch.dirty.include(self.spec, p, foliage);
        }
        self.redo_patch(&patch)?;
        Ok(patch)
    }

    fn mean_height(&self, p: [u32; 2]) -> f32 {
        let kernel = TerrainDirtyRect { min: p, max: p }.expanded(1, self.spec.last());
        let mut total = 0.0;
        let mut count = 0.0;
        for point in kernel.points() {
            total += f64::from(self.samples[self.spec.index(point) as usize].height);
            count += 1.0;
        }
        (total / count) as f32
    }

    pub fn undo_patch(&mut self, patch: &TerrainStrokePatch) -> Result<(), TerrainBrushError> {
        self.replay(patch, true)
    }

    pub fn redo_patch(&mut self, patch: &TerrainStrokePatch) -> Result<(), TerrainBrushError> {
        self.replay(patch, false)
    }

    fn replay(&mut self, patch: &TerrainStrokePatch, undo: bool) -> Result<(), TerrainBrushError> {
        if patch.spec != self.spec
            || patch
                .samples
                .iter()
                .any(|d| self.samples[d.index as usize] != d.destination(!undo))
            || patch
                .deletes
                .iter()
                .any(|d| self.deleted_foliage_ids.contains(&d.index) != d.destination(!undo))
        {
            return Err(TerrainBrushError::Conflict);
        }
        for d in &patch.samples {
            self.samples[d.index as usize] = d.destination(undo);
        }
        for d in &patch.deletes {
            if d.destination(undo) {
                self.deleted_foliage_ids.insert(d.index);
            } else {
                self.deleted_foliage_ids.remove(&d.index);
            }
        }
        Ok(())
    }

    /// Versioned little-endian snapshot. Deleted slot IDs follow the fixed-size sample array.
    pub fn to_bytes(&self) -> Vec<u8> {
        let mut out = b"NTG1".to_vec();
        for value in [
            self.spec.tiles[0],
            self.spec.tiles[1],
            self.spec.tile_cells,
            self.spec.nav_radius.to_bits(),
        ] {
            out.extend(value.to_le_bytes());
        }
        out.extend(self.foliage_seed.to_le_bytes());
        for sample in &self.samples {
            out.extend(sample.height.to_le_bytes());
            out.extend(sample.weights);
        }
        out.extend((self.deleted_foliage_ids.len() as u32).to_le_bytes());
        for id in &self.deleted_foliage_ids {
            out.extend(id.to_le_bytes());
        }
        out
    }

    pub fn from_bytes(bytes: &[u8]) -> Result<Self, TerrainBrushError> {
        use TerrainBrushError::InvalidSnapshot;
        let mut bytes = bytes.strip_prefix(b"NTG1").ok_or(InvalidSnapshot)?;
        fn word(bytes: &mut &[u8]) -> Result<u32, TerrainBrushError> {
            let (value, rest) = bytes.split_first_chunk().ok_or(InvalidSnapshot)?;
            *bytes = rest;
            Ok(u32::from_le_bytes(*value))
        }
        let spec = GridSpec {
            tiles: [word(&mut bytes)?, word(&mut bytes)?],
            tile_cells: word(&mut bytes)?,
            nav_radius: f32::from_bits(word(&mut bytes)?),
        };
        let (seed, rest) = bytes.split_first_chunk().ok_or(InvalidSnapshot)?;
        let foliage_seed = u64::from_le_bytes(*seed);
        bytes = rest;
        let count = spec.count()?;
        let raw = bytes.split_off(..count * 8).ok_or(InvalidSnapshot)?;
        let deletes = word(&mut bytes)? as usize;
        if deletes.checked_mul(4) != Some(bytes.len()) {
            return Err(InvalidSnapshot);
        }
        let mut deleted_foliage_ids = BTreeSet::new();
        let [width, depth] = spec.last();
        for _ in 0..deletes {
            let id = word(&mut bytes)?;
            if id >= width * depth || !deleted_foliage_ids.insert(id) {
                return Err(InvalidSnapshot);
            }
        }
        let mut samples = Vec::with_capacity(count);
        for chunk in raw.as_chunks::<8>().0 {
            let mut sample = chunk.as_slice();
            let height = f32::from_bits(word(&mut sample)?);
            let weights = word(&mut sample)?.to_le_bytes();
            if !height.is_finite() || weights.map(u16::from).into_iter().sum::<u16>() != 255 {
                return Err(InvalidSnapshot);
            }
            samples.push(TerrainSample { height, weights });
        }
        Ok(Self {
            spec,
            samples,
            foliage_seed,
            deleted_foliage_ids,
        })
    }
}

impl TerrainDirtyPropagation {
    fn include_rects(&mut self, p: [u32; 2], last: [u32; 2], radius: u32, foliage: bool) {
        let point = TerrainDirtyRect { min: p, max: p };
        let union = |dst: &mut Option<TerrainDirtyRect>, next: TerrainDirtyRect| {
            let rect = dst.get_or_insert(next);
            for i in 0..2 {
                rect.min[i] = rect.min[i].min(next.min[i]);
                rect.max[i] = rect.max[i].max(next.max[i]);
            }
        };
        union(&mut self.physics_rect, point);
        union(&mut self.nav_rect, point.expanded(radius, last));
        if !foliage {
            union(&mut self.normal_rect, point.expanded(1, last));
        }
    }

    fn include(&mut self, spec: GridSpec, p: [u32; 2], foliage: bool) {
        let last = spec.last().map(|v| v - u32::from(foliage));
        let radius = spec.nav_radius.ceil() as u32;
        let normal = u32::from(!foliage);
        self.include_rects(p, last, radius, foliage);
        // Union actual per-point halos. A bounding box alone would dirty untouched corners.
        // A border vertex belongs to both tiles, whereas a tree belongs to a single cell.
        let halo = TerrainDirtyRect { min: p, max: p }.expanded(normal.max(radius), last);
        let tiles = TerrainDirtyRect {
            min: halo.min.map(|v| v.saturating_sub(normal) / spec.tile_cells),
            max: std::array::from_fn(|i| (halo.max[i] / spec.tile_cells).min(spec.tiles[i] - 1)),
        };
        self.affected_tiles.extend(tiles.points());
    }
}
