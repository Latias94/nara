//! 3D authoring imports and transactional hot reload reconciliation.
#![forbid(unsafe_code)]
use nara_gridmap_3d::{
    GridBlockShape, GridCellCoord, GridCellValue, GridChunkCoord, GridMap3d, GridMap3dError,
    GridMap3dPatch, GridOrientation, GridPaletteEntry, PackedCell, PaletteId, VisualRepr,
};
use nara_gridmap_3d::{GridCellCoord as P, GridTopology, OverlapPolicy};
use std::collections::{BTreeMap, BTreeSet};

mod extrusion;

#[derive(Debug, thiserror::Error)]
pub enum GridMap3dCookError {
    #[error("VOX scene has no models")]
    EmptyVox,
    #[error("invalid VOX sample: {0}")]
    Vox(String),
    #[error("incompatible grid geometry or palette")]
    IncompatibleGrid,
    #[error("invalid source JSON: {0}")]
    Json(#[from] serde_json::Error),
    #[error("invalid extrusion recipe field {0}")]
    InvalidRecipe(&'static str),
    #[error(transparent)]
    Grid(#[from] GridMap3dError),
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HotReloadConflictPolicy {
    KeepLocal,
    PreferIncoming,
    RejectOnConflict,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HotReloadConflict {
    pub cell: GridCellCoord,
    pub base: Option<PackedCell>,
    pub local: Option<PackedCell>,
    pub incoming: Option<PackedCell>,
}
#[derive(Clone, Debug)]
pub enum HotReloadOutcome {
    Ready {
        patch: GridMap3dPatch,
        conflicts: Vec<HotReloadConflict>,
    },
    Rejected {
        conflicts: Vec<HotReloadConflict>,
    },
    RequiresStructuralMigration {
        palette_id: PaletteId,
        old_footprint: [u8; 3],
        new_footprint: [u8; 3],
    },
}
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Extrusion25dRecipe {
    pub terrain: Vec<ExtrusionLayer>,
    pub placements: Vec<ExtrusionPlacement>,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExtrusionLayer {
    pub name: String,
    pub origin: [i32; 2],
    pub width: u32,
    pub height: u32,
    pub cells: Vec<u32>,
    pub elevation_y: i32,
    pub extrude_height: u32,
    pub ceiling_y: Option<i32>,
    pub palette_id: PaletteId,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExtrusionPlacement {
    pub x: i32,
    pub y: i32,
    pub z: i32,
    pub palette_id: PaletteId,
    pub clear: bool,
    pub size: [u32; 3],
}

type Fields = BTreeMap<String, String>;
/// Wire-neutral sample produced by iterating a borrowed VoxScene.
pub type VoxSample<'a> = ([i32; 3], u8, u8, [u8; 4], Option<&'a Fields>);
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VoxBinding {
    pub palette_id: PaletteId,
    pub rgba: [u8; 4],
    pub material: Fields,
}
#[derive(Debug)]
pub struct VoxStamp {
    pub patch: GridMap3dPatch,
    pub bindings: BTreeMap<u8, VoxBinding>,
}

/// Reserve one solid slot per used VOX index. All fallible source and grid checks
/// precede palette installation. Applying the returned patch yields its inverse.
pub fn stamp_vox<'a, E: std::fmt::Display>(
    map: &mut GridMap3d,
    scene: impl IntoIterator<Item = Result<VoxSample<'a>, E>>,
) -> Result<VoxStamp, GridMap3dCookError> {
    let mut samples = scene
        .into_iter()
        .map(|sample| sample.map_err(|error| GridMap3dCookError::Vox(error.to_string())));
    stamp_samples(map, &mut samples)
}

fn stamp_samples(
    map: &mut GridMap3d,
    scene: &mut dyn Iterator<Item = CookResult<VoxSample<'_>>>,
) -> CookResult<VoxStamp> {
    if map.topology() != GridTopology::Cube {
        return Err(GridMap3dError::UnsupportedTopology.into());
    }
    if scene.size_hint().0 > MAX_EDITS {
        return Err(GridMap3dError::EditBudgetExceeded.into());
    }
    let mut chunks = CookChunks::new(map)?;
    let mut cells = BTreeMap::new();
    let mut bindings = BTreeMap::new();
    let mut rotations = BTreeMap::new();
    // Bound work even when many source voxels overwrite the same grid cell.
    let mut material_bytes = MAX_VOX_MATERIAL_BYTES;
    for (ordinal, sample) in scene.enumerate() {
        if ordinal >= MAX_EDITS {
            return Err(GridMap3dError::EditBudgetExceeded.into());
        }
        let ([x, y, z], r, index, rgba, properties) = sample?;
        let palette_id = PaletteId::try_new(index.into())?;
        if let std::collections::btree_map::Entry::Vacant(slot) = bindings.entry(index) {
            if let Some(fields) = properties {
                for (key, value) in fields {
                    let bytes = size_of::<(String, String)>() + key.len() + value.len();
                    material_bytes = material_bytes.checked_sub(bytes).ok_or_else(|| {
                        GridMap3dCookError::Vox("material budget exceeded".into())
                    })?;
                }
            }
            slot.insert(VoxBinding {
                palette_id,
                rgba,
                material: properties.cloned().unwrap_or_default(),
            });
        }
        let orientation = rotations
            .entry(r)
            .or_insert_with(|| GridOrientation::from_vox_rotation(r))
            .ok_or(GridMap3dError::InvalidOrientation)?;
        let p = P::new(x, y, z);
        chunks.insert(p.chunk_coord())?;
        cells.insert(p, (index, orientation));
    }
    if bindings.is_empty() {
        return Err(GridMap3dCookError::EmptyVox);
    }
    // Reserve natural slots first so remaps cannot steal another color's ID.
    let reserved: BTreeSet<_> = bindings.values().map(|v| v.palette_id).collect();
    let mut free = (1..=PaletteId::MAX_RAW)
        .filter_map(PaletteId::new)
        .filter(|id| !reserved.contains(id) && map.palette().get(*id).is_none());
    let mut additions = Vec::new();
    for (&index, binding) in &mut bindings {
        let name = format!("vox-{index}");
        if let Some(entry) = map.palette().get(binding.palette_id) {
            if entry.name == name
                && entry.footprint == [1; 3]
                && matches!(
                    entry.visual,
                    VisualRepr::ProceduralBlock {
                        shape: GridBlockShape::Solid,
                        ..
                    }
                )
            {
                continue;
            }
            binding.palette_id = free.next().ok_or(GridMap3dCookError::IncompatibleGrid)?;
        }
        additions.push(GridPaletteEntry::new(
            binding.palette_id,
            name,
            GridBlockShape::Solid,
        ));
    }
    let stage = |target: &GridMap3d| -> Result<_, GridMap3dError> {
        let mut patch = GridMap3dPatch::new();
        for (&p, &(index, orientation)) in &cells {
            let mut value = GridCellValue::new(bindings[&index].palette_id);
            value.orientation = orientation;
            patch.set_cell(target, p, value)?;
        }
        Ok(patch)
    };
    if !additions.is_empty() {
        let mut candidate = map.clone();
        for entry in &additions {
            candidate.insert_palette_entry(entry.clone())?;
        }
        stage(&candidate)?.apply(&mut candidate)?;
        for entry in additions {
            map.insert_palette_entry(entry)?;
        }
    }
    Ok(VoxStamp {
        patch: stage(map)?,
        bindings,
    })
}

// Charge both strings and their headers across all retained palette bindings.
const MAX_VOX_MATERIAL_BYTES: usize = 8 * 1024 * 1024;
const MAX_EDITS: usize = 1 << 22;
// Schema v2 bounds the whole map. Count existing and targeted chunks once,
// without relying on later cutouts or replacements to free capacity.
const MAX_COOK_CHUNKS: usize = 4_096;
struct CookChunks(BTreeSet<GridChunkCoord>);
impl CookChunks {
    fn new(map: &GridMap3d) -> CookResult<Self> {
        let mut chunks = Self(BTreeSet::new());
        for chunk in map.occupied_chunks() {
            chunks.insert(chunk)?;
        }
        Ok(chunks)
    }
    fn insert(&mut self, chunk: GridChunkCoord) -> CookResult<()> {
        if self.0.insert(chunk) && self.0.len() > MAX_COOK_CHUNKS {
            return Err(GridMap3dError::EditBudgetExceeded.into());
        }
        Ok(())
    }
    fn cover(&mut self, start: P, top: P) -> CookResult<()> {
        let min = start.chunk_coord();
        let max = top.chunk_coord();
        // Reject oversized columns in constant time before counting overlaps.
        let count = min
            .array()
            .into_iter()
            .zip(max.array())
            .fold(1usize, |n, (lo, hi)| {
                n.saturating_mul((hi - lo + 1) as usize)
            });
        if count > MAX_COOK_CHUNKS {
            return Err(GridMap3dError::EditBudgetExceeded.into());
        }
        for z in min.z..=max.z {
            for x in min.x..=max.x {
                for y in min.y..=max.y {
                    self.insert(GridChunkCoord::new(x, y, z))?;
                }
            }
        }
        Ok(())
    }
}
type CookResult<T> = Result<T, GridMap3dCookError>;

/// Prepare an optimistic transaction bound to the live map. Only patch.apply commits.
pub fn merge_gridmap_hot_reload(
    base: &GridMap3d,
    local: &GridMap3d,
    incoming: &GridMap3d,
) -> CookResult<HotReloadOutcome> {
    merge_gridmap_hot_reload_with_policy(base, local, incoming, HotReloadConflictPolicy::KeepLocal)
}
/// Reconcile connected footprints as units. An incoming piece can intersect several
/// local pieces through followers even when their anchors are all distinct.
pub fn merge_gridmap_hot_reload_with_policy(
    base: &GridMap3d,
    local: &GridMap3d,
    incoming: &GridMap3d,
    policy: HotReloadConflictPolicy,
) -> CookResult<HotReloadOutcome> {
    for old in base.palette().iter().chain(local.palette().iter()) {
        if let Some(new) = incoming.palette().get(old.id)
            && old.footprint != new.footprint
        {
            return Ok(HotReloadOutcome::RequiresStructuralMigration {
                palette_id: old.id,
                old_footprint: old.footprint,
                new_footprint: new.footprint,
            });
        }
    }
    let mut links = BTreeMap::<P, Vec<P>>::new();
    for map in [base, local, incoming] {
        if map.cell_size() != local.cell_size() || map.topology() != local.topology() {
            return Err(GridMap3dCookError::IncompatibleGrid);
        }
        if let Some(&chunk) = map.ledger().unloaded_chunks.first() {
            return Err(GridMap3dError::ChunkUnloaded(chunk).into());
        }
        for (p, cell) in map.cells() {
            links.entry(p).or_default();
            if let Some(offset) = cell.offset() {
                let anchor = p
                    .checked_add(offset.map(i32::from))
                    .ok_or(GridMap3dError::CoordinateOverflow)?;
                links.entry(anchor).or_default().push(p);
                links.entry(p).or_default().push(anchor);
            }
        }
    }
    let mut patch = GridMap3dPatch::new();
    let mut conflicts = vec![];
    while let Some((&start, _)) = links.first_key_value() {
        let mut pending = vec![start];
        let mut group = vec![];
        while let Some(p) = pending.pop() {
            if let Some(neighbors) = links.remove(&p) {
                pending.extend(neighbors);
                group.push(p)
            }
        }
        let equal =
            |a: &GridMap3d, b: &GridMap3d| group.iter().all(|&p| a.packed(p) == b.packed(p));
        if equal(base, incoming) || equal(local, incoming) {
            continue;
        }
        if !equal(base, local) {
            let before = conflicts.len();
            let conflict = |cell| HotReloadConflict {
                cell,
                base: base.packed(cell),
                local: local.packed(cell),
                incoming: incoming.packed(cell),
            };
            for &cell in &group {
                if local.anchor_at(cell) != base.anchor_at(cell)
                    && local.anchor_at(cell) != incoming.anchor_at(cell)
                {
                    conflicts.push(conflict(cell));
                }
            }
            // A mix of base and incoming cells can diverge as a whole even
            // when every resolved anchor matches one side of the merge.
            if conflicts.len() == before {
                conflicts.extend(
                    group
                        .iter()
                        .copied()
                        .filter(|&p| local.packed(p) != incoming.packed(p))
                        .map(conflict),
                );
            }
            if policy != HotReloadConflictPolicy::PreferIncoming {
                continue;
            }
        }
        for &p in &group {
            if local.packed(p).and_then(PackedCell::value).is_some() {
                patch.clear_cell(local, p)?;
            }
        }
        for p in group {
            if let Some(v) = incoming.packed(p).and_then(PackedCell::value) {
                let footprint = |m: &GridMap3d| m.palette().get(v.palette_id).map(|e| e.footprint);
                if footprint(local) != footprint(incoming) {
                    return Err(GridMap3dCookError::IncompatibleGrid);
                }
                patch.place_piece(local, p, v, OverlapPolicy::Reject)?;
            }
        }
    }
    conflicts.sort_unstable_by_key(|c| c.cell);
    if policy == HotReloadConflictPolicy::RejectOnConflict && !conflicts.is_empty() {
        return Ok(HotReloadOutcome::Rejected { conflicts });
    }
    Ok(HotReloadOutcome::Ready { patch, conflicts })
}

#[cfg(test)]
mod tests;
