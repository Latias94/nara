//! 3D authoring imports and transactional hot reload reconciliation.
#![forbid(unsafe_code)]
use nara_gridmap_3d::{
    GridBlockShape, GridCellCoord, GridCellValue, GridChunkCoord, GridMap3d, GridMap3dError,
    GridMap3dPatch, GridOrientation, GridPaletteEntry, PackedCell, PaletteId, VisualRepr,
};
use nara_gridmap_3d::{GridCellCoord as P, GridTopology, OverlapPolicy};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};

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
    if map.topology() != GridTopology::Cube {
        return Err(GridMap3dError::UnsupportedTopology.into());
    }
    let mut chunks = CookChunks::new(map)?;
    let mut cells = BTreeMap::new();
    let mut bindings = BTreeMap::new();
    let mut rotations = BTreeMap::new();
    for sample in scene {
        let ([x, y, z], r, index, rgba, properties) =
            sample.map_err(|e| GridMap3dCookError::Vox(e.to_string()))?;
        let palette_id = PaletteId::try_new(index.into())?;
        bindings.entry(index).or_insert_with(|| VoxBinding {
            palette_id,
            rgba,
            material: properties.cloned().unwrap_or_default(),
        });
        let orientation = rotations
            .entry(r)
            .or_insert_with(|| GridOrientation::from_vox_rotation(r))
            .ok_or(GridMap3dError::InvalidOrientation)?;
        let p = P::new(x, y, z);
        chunks.insert(p.chunk_coord())?;
        cells.insert(p, (index, orientation));
        if cells.len() > MAX_EDITS {
            return Err(GridMap3dError::EditBudgetExceeded.into());
        }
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
use GridMap3dCookError::InvalidRecipe as invalid;
fn array<'a>(value: &'a Value, key: &'static str) -> CookResult<&'a [Value]> {
    value[key].as_array().map(Vec::as_slice).ok_or(invalid(key))
}
fn integer(value: &Value, key: &'static str) -> CookResult<i32> {
    value
        .as_i64()
        .and_then(|n| n.try_into().ok())
        .ok_or(invalid(key))
}
fn int(value: &Value, key: &'static str, default: i32) -> CookResult<i32> {
    value.get(key).map_or(Ok(default), |v| integer(v, key))
}
fn positive(n: i32, key: &'static str) -> CookResult<u32> {
    if n > 0 {
        Ok(n as u32)
    } else {
        Err(invalid(key))
    }
}
fn id(value: &Value) -> CookResult<PaletteId> {
    u16::try_from(int(value, "palette_id", 1)?)
        .ok()
        .and_then(PaletteId::new)
        .ok_or(invalid("palette_id"))
}
fn add(x: i32, dx: i32) -> CookResult<i32> {
    x.checked_add(dx).ok_or(invalid("coordinate overflow"))
}
fn pair(value: &Value) -> CookResult<[i32; 2]> {
    let [x, z] = value.as_array().ok_or(invalid("position"))?.as_slice() else {
        return Err(invalid("position"));
    };
    Ok([integer(x, "x")?, integer(z, "z")?])
}
fn grid_units(n: i32, grid: i32) -> CookResult<i32> {
    if grid <= 0 || n % grid != 0 {
        return Err(invalid("grid alignment"));
    }
    Ok(n / grid)
}
// Both formats encode custom properties as arrays of named values.
fn fields(v: &Value) -> CookResult<Value> {
    let mut out = serde_json::Map::new();
    for key in [
        "palette_id",
        "elevation_y",
        "extrude_height",
        "ceiling_y",
        "doorway",
        "clear",
    ] {
        if let Some(field) = v.get(key) {
            out.insert(key.into(), field.clone());
        }
    }
    for (list, name, value) in [
        ("properties", "name", "value"),
        ("fieldInstances", "__identifier", "__value"),
    ] {
        if v.get(list).is_none() {
            continue;
        }
        for field in array(v, list)? {
            let key = field[name].as_str().ok_or(invalid(name))?;
            if matches!(
                key,
                "palette_id" | "elevation_y" | "extrude_height" | "ceiling_y" | "doorway" | "clear"
            ) {
                out.insert(
                    key.to_owned(),
                    field.get(value).ok_or(invalid(value))?.clone(),
                );
            }
        }
    }
    Ok(Value::Object(out))
}
fn terrain(v: &Value, origin: [i32; 2], ldtk: bool) -> CookResult<ExtrusionLayer> {
    let (w, h, data) = if ldtk {
        ("__cWid", "__cHei", "intGridCsv")
    } else {
        ("width", "height", "data")
    };
    let width = positive(integer(&v[w], w)?, w)?;
    let height = positive(integer(&v[h], h)?, h)?;
    let raw = array(v, data)?;
    if width.checked_mul(height).map(|n| n as usize) != Some(raw.len()) || raw.len() > MAX_EDITS {
        return Err(invalid("layer dimensions"));
    }
    let cells = raw
        .iter()
        .map(|n| {
            n.as_u64()
                .and_then(|n| u32::try_from(n).ok())
                .map(|n| if ldtk { n } else { n & 0x0fff_ffff })
                .ok_or(invalid(data))
        })
        .collect::<CookResult<_>>()?;
    let props = fields(v)?;
    Ok(ExtrusionLayer {
        name: v[if ldtk { "__identifier" } else { "name" }]
            .as_str()
            .unwrap_or_default()
            .to_owned(),
        origin,
        width,
        height,
        cells,
        elevation_y: int(&props, "elevation_y", 0)?,
        extrude_height: positive(int(&props, "extrude_height", 1)?, "extrude_height")?,
        ceiling_y: props
            .get("ceiling_y")
            .map(|n| integer(n, "ceiling_y"))
            .transpose()?,
        palette_id: id(&props)?,
    })
}
fn placement(
    v: &Value,
    origin: [i32; 2],
    unit: [i32; 2],
) -> CookResult<Option<ExtrusionPlacement>> {
    let props = fields(v)?;
    let flag = |key: &'static str| {
        props
            .get(key)
            .map_or(Ok(false), |v| v.as_bool().ok_or(invalid(key)))
    };
    let clear = flag("clear")?
        || flag("doorway")?
        || ["__identifier", "class", "type", "name"].iter().any(|&k| {
            v[k].as_str()
                .is_some_and(|s| s.eq_ignore_ascii_case("doorway"))
        });
    if !clear && props.get("palette_id").is_none() {
        return Ok(None);
    }
    let [x, z] = if let Some(p) = v.get("__grid").or_else(|| v.get("position")) {
        pair(p)?
    } else {
        let [px, pz] = if let Some(p) = v.get("px") {
            pair(p)?
        } else {
            [integer(&v["x"], "x")?, integer(&v["y"], "y")?]
        };
        [grid_units(px, unit[0])?, grid_units(pz, unit[1])?]
    };
    let extent = |key, grid| {
        let n = int(v, key, 0)?;
        if n == 0 {
            Ok(1)
        } else {
            positive(grid_units(n, grid)?, key)
        }
    };
    Ok(Some(ExtrusionPlacement {
        x: add(origin[0], x)?,
        z: add(origin[1], z)?,
        y: int(&props, "elevation_y", 0)?,
        palette_id: id(&props)?,
        clear,
        size: [
            extent("width", unit[0])?,
            positive(int(&props, "extrude_height", 1)?, "extrude_height")?,
            extent("height", unit[1])?,
        ],
    }))
}
enum ExtrusionEdit {
    Fill(PaletteId),
    Clear,
    Place(PaletteId),
}
impl Extrusion25dRecipe {
    /// Maps map rows to +Z. Heights are in cells and ceiling_y is an exclusive cap.
    pub fn from_json(source: &str) -> CookResult<Self> {
        let root: Value = serde_json::from_str(source)?;
        let mut out = Self::default();
        if root.get("layers").is_some() {
            let unit = [int(&root, "tilewidth", 1)?, int(&root, "tileheight", 1)?];
            for layer in array(&root, "layers")? {
                let origin = [
                    add(
                        int(layer, "x", 0)?,
                        grid_units(int(layer, "offsetx", 0)?, unit[0])?,
                    )?,
                    add(
                        int(layer, "y", 0)?,
                        grid_units(int(layer, "offsety", 0)?, unit[1])?,
                    )?,
                ];
                match layer["type"].as_str() {
                    Some("tilelayer") | None => out.terrain.push(terrain(layer, origin, false)?),
                    Some("objectgroup") => {
                        for object in array(layer, "objects")? {
                            if let Some(p) = placement(object, origin, unit)? {
                                out.placements.push(p)
                            }
                        }
                    }
                    Some("imagelayer") => {}
                    _ => return Err(invalid("layer type")),
                }
            }
        } else {
            let levels = if root.get("levels").is_some() {
                array(&root, "levels")?
            } else {
                std::slice::from_ref(&root)
            };
            for level in levels {
                for layer in array(level, "layerInstances")? {
                    let grid = int(layer, "__gridSize", 1)?;
                    let origin = [
                        grid_units(
                            add(int(level, "worldX", 0)?, int(layer, "__pxTotalOffsetX", 0)?)?,
                            grid,
                        )?,
                        grid_units(
                            add(int(level, "worldY", 0)?, int(layer, "__pxTotalOffsetY", 0)?)?,
                            grid,
                        )?,
                    ];
                    match layer["__type"].as_str() {
                        Some("IntGrid") => out.terrain.push(terrain(layer, origin, true)?),
                        Some("Entities") => {
                            for e in array(layer, "entityInstances")? {
                                if let Some(p) = placement(e, origin, [grid; 2])? {
                                    out.placements.push(p)
                                }
                            }
                        }
                        Some("Tiles" | "AutoLayer") => {}
                        _ => return Err(invalid("__type")),
                    }
                }
            }
        }
        Ok(out)
    }
    /// Preserve authored order within each pass. Carve all openings before placing kits.
    pub fn patch(&self, map: &GridMap3d) -> CookResult<GridMap3dPatch> {
        if map.topology() != GridTopology::Cube {
            return Err(GridMap3dError::UnsupportedTopology.into());
        }
        let mut chunks = CookChunks::new(map)?;
        self.visit_edits(map, |a, b, _| chunks.cover(a, b))?;
        let mut patch = GridMap3dPatch::new();
        self.visit_edits(map, |a, b, edit| {
            match edit {
                ExtrusionEdit::Fill(id) => patch.fill_box(map, a, b, GridCellValue::new(id))?,
                ExtrusionEdit::Clear => patch.clear_box(map, a, b)?,
                ExtrusionEdit::Place(id) => patch.place_piece(
                    map,
                    a,
                    GridCellValue::new(id),
                    OverlapPolicy::ReplaceWholePieces,
                )?,
            };
            Ok(())
        })?;
        Ok(patch)
    }
    // Replay the same boxes after preflight without storing a per-cell edit plan.
    fn visit_edits(
        &self,
        map: &GridMap3d,
        mut visit: impl FnMut(P, P, ExtrusionEdit) -> CookResult<()>,
    ) -> CookResult<()> {
        let mut budget = MAX_EDITS;
        let mut charge = |dims: [u32; 3]| -> CookResult<()> {
            let cost = dims
                .into_iter()
                .try_fold(1usize, |n, d| n.checked_mul(d as usize))
                .filter(|&n| n > 0)
                .ok_or(invalid("extent"))?;
            budget = budget
                .checked_sub(cost)
                .ok_or(GridMap3dError::EditBudgetExceeded)?;
            Ok(())
        };
        for layer in &self.terrain {
            if layer.width == 0
                || layer.height == 0
                || layer.width.checked_mul(layer.height).map(|n| n as usize)
                    != Some(layer.cells.len())
            {
                return Err(invalid("dimensions"));
            }
            let start = layer.elevation_y;
            let end = (i64::from(start) + i64::from(layer.extrude_height))
                .min(layer.ceiling_y.map_or(i64::MAX, i64::from));
            if end <= i64::from(start) {
                return Err(invalid("ceiling_y"));
            }
            let top = i32::try_from(end - 1).map_err(|_| invalid("height"))?;
            for (i, &tile) in layer.cells.iter().enumerate() {
                if tile == 0 {
                    continue;
                }
                charge([1, (end - i64::from(start)) as u32, 1])?;
                let x = add(layer.origin[0], (i as u32 % layer.width) as i32)?;
                let z = add(layer.origin[1], (i as u32 / layer.width) as i32)?;
                visit(
                    P::new(x, start, z),
                    P::new(x, top, z),
                    ExtrusionEdit::Fill(layer.palette_id),
                )?;
            }
        }
        for clear in [true, false] {
            for p in self.placements.iter().filter(|p| p.clear == clear) {
                let a = P::new(p.x, p.y, p.z);
                let (size, edit) = if clear {
                    (p.size, ExtrusionEdit::Clear)
                } else {
                    let entry = map
                        .palette()
                        .get(p.palette_id)
                        .ok_or(GridMap3dError::UnknownEntry(p.palette_id.get()))?;
                    (
                        entry.footprint.map(u32::from),
                        ExtrusionEdit::Place(p.palette_id),
                    )
                };
                charge(size)?;
                let b = a
                    .checked_add(size.map(|n| n as i32 - 1))
                    .ok_or(GridMap3dError::CoordinateOverflow)?;
                visit(a, b, edit)?;
            }
        }
        Ok(())
    }
}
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
    conflicts.sort_by_key(|c| c.cell);
    if policy == HotReloadConflictPolicy::RejectOnConflict && !conflicts.is_empty() {
        return Ok(HotReloadOutcome::Rejected { conflicts });
    }
    Ok(HotReloadOutcome::Ready { patch, conflicts })
}

#[cfg(test)]
mod tests {
    use super::*;
    fn value(n: u16) -> GridCellValue {
        GridCellValue::new(PaletteId::new(n).unwrap())
    }
    fn map(size: [u8; 3]) -> GridMap3d {
        let mut map = GridMap3d::default();
        for n in 1..=3 {
            let mut entry =
                GridPaletteEntry::new(value(n).palette_id, "block", GridBlockShape::Solid);
            if n == 3 {
                entry.footprint = size
            }
            map.insert_palette_entry(entry).unwrap();
        }
        map
    }
    fn edit(m: &mut GridMap3d, x: i32, n: u16) {
        let mut patch = GridMap3dPatch::new();
        let p = P::new(x, 0, 0);
        if n == 0 {
            patch.clear_cell(m, p).unwrap();
        } else {
            patch
                .place_piece(m, p, value(n), OverlapPolicy::ReplaceWholePieces)
                .unwrap();
        }
        patch.apply(m).unwrap();
    }
    #[test]
    fn stamp_binds_colors_and_reverses() {
        let mut map = GridMap3d::default();
        let mut props = Fields::new();
        props.insert("_rough".into(), "0.7".into());
        let a = ([1, 2, -3], 17, 2, [42; 4], Some(&props));
        let b = ([2, 2, -3], 4, 9, [77; 4], None);
        let failed_stamp = stamp_vox(&mut map, [Ok::<_, &str>(a), Err("overflow")]);
        assert!(failed_stamp.is_err());
        assert_eq!(map.palette_revision(), 0);
        let stamp = stamp_vox(&mut map, [Ok::<_, &str>(a), Ok(b)]).unwrap();
        assert_eq!(stamp.bindings[&2].material, props);
        assert_eq!(stamp.bindings[&9].rgba, [77; 4]);
        let receipt = stamp.patch.apply(&mut map).unwrap();
        assert_eq!(receipt.changed_cells, 2);
        assert_eq!(
            map.cell(P::new(1, 2, -3))
                .unwrap()
                .orientation
                .to_vox_rotation(),
            17
        );
        receipt.inverse.apply(&mut map).unwrap();
        assert_eq!(map.cells().count(), 0);
    }
    #[test]
    fn stamp_remaps_slope_without_changing_existing_piece() {
        let mut m = GridMap3d::default();
        let slope = GridPaletteEntry::new(value(1).palette_id, "vox-1", GridBlockShape::Slope);
        m.insert_palette_entry(slope.clone()).unwrap();
        edit(&mut m, 0, 1);
        let sample = ([1, 0, 0], 4, 1, [255; 4], None);
        let stamp = stamp_vox(&mut m, [Ok::<_, &str>(sample)]).unwrap();
        let id = stamp.bindings[&1].palette_id;
        assert_eq!(id, value(2).palette_id);
        assert_eq!(m.palette().get(slope.id), Some(&slope));
        assert_eq!(
            m.palette().get(id),
            Some(&GridPaletteEntry::new(id, "vox-1", GridBlockShape::Solid))
        );
        stamp.patch.apply(&mut m).unwrap();
        assert_eq!(m.cell(P::default()), Some(value(1)));
        assert_eq!(m.cell(P::new(1, 0, 0)).unwrap().palette_id, id);
    }
    #[test]
    fn stamp_reserves_natural_ids_and_reuses_only_matching_unit_solids() {
        for colors in [[1, 2, 3, 4], [4, 3, 2, 1]] {
            let mut m = GridMap3d::default();
            for (n, name, width) in [(1, "stone", 1), (3, "vox-3", 2), (4, "vox-4", 1)] {
                let mut entry =
                    GridPaletteEntry::new(value(n).palette_id, name, GridBlockShape::Solid);
                entry.footprint[0] = width;
                m.insert_palette_entry(entry).unwrap();
            }
            let stamp = stamp_vox(
                &mut m,
                colors.map(|i| Ok::<_, &str>(([i32::from(i), 0, 0], 4, i, [i; 4], None))),
            )
            .unwrap();
            stamp.patch.apply(&mut m).unwrap();
            for (index, id) in [(1, 5), (2, 2), (3, 6), (4, 4)] {
                let id = value(id).palette_id;
                assert_eq!(stamp.bindings[&index].palette_id, id);
                assert_eq!(
                    m.cell(P::new(i32::from(index), 0, 0)).unwrap().palette_id,
                    id
                );
                assert_eq!(m.palette().get(id).unwrap().name, format!("vox-{index}"));
            }
        }
    }
    #[test]
    fn stamp_rejects_sparse_chunks_before_palette_installation() {
        let mut m = GridMap3d::default();
        let samples = (0..=MAX_COOK_CHUNKS)
            .map(|i| Ok::<_, &str>(([-16 * i as i32, 0, 0], 4, 1, [255; 4], None)));
        assert!(matches!(
            stamp_vox(&mut m, samples),
            Err(GridMap3dCookError::Grid(GridMap3dError::EditBudgetExceeded))
        ));
        assert_eq!(m.palette_revision(), 0);
        assert_eq!(m.occupied_chunks().count(), 0);
    }
    #[test]
    fn extrusion_rejects_sparse_columns_and_cutouts_before_expansion() {
        let m = map([1; 3]);
        for source in [
            r#"{"layers":[{"width":1,"height":1,"data":[1],"extrude_height":4194304}]}"#,
            r#"{"layers":[{"width":1,"height":1,"data":[1],"elevation_y":-1,"extrude_height":65536}]}"#,
            r#"{"layers":[{"type":"objectgroup","objects":[{"x":0,"y":0,"clear":true,"extrude_height":4194304}]}]}"#,
        ] {
            let recipe = Extrusion25dRecipe::from_json(source).unwrap();
            assert!(matches!(
                recipe.patch(&m),
                Err(GridMap3dCookError::Grid(GridMap3dError::EditBudgetExceeded))
            ));
        }
    }
    #[test]
    fn chunk_budget_counts_existing_and_overlapping_ranges_once() {
        let mut m = map([1; 3]);
        edit(&mut m, -1, 1);
        let mut chunks = CookChunks::new(&m).unwrap();
        let end = P::new(0, 65519, 0);
        chunks.cover(P::default(), end).unwrap();
        chunks.cover(P::new(1, 0, 0), P::new(1, end.y, 0)).unwrap();
        assert!(matches!(
            chunks.cover(end, P::new(0, end.y + 1, 0)),
            Err(GridMap3dCookError::Grid(GridMap3dError::EditBudgetExceeded))
        ));
    }
    #[test]
    fn ldtk_and_tmj_apply_cutouts_after_solids() {
        let ldtk = r#"{"levels":[{"worldX":16,"layerInstances":[{"__type":"Entities","__gridSize":16,"entityInstances":[{"__identifier":"Doorway","px":[0,0],"fieldInstances":[{"__identifier":"extrude_height","__value":2}]},{"__grid":[1,0],"palette_id":3}]},{"__type":"IntGrid","__cWid":3,"__cHei":1,"__gridSize":16,"intGridCsv":[1,1,1],"extrude_height":3}]}]}"#;
        let tmj = r#"{"tilewidth":16,"tileheight":16,"layers":[{"type":"objectgroup","objects":[{"x":32,"y":0,"palette_id":3},{"x":16,"y":0,"class":"Doorway","extrude_height":2}]},{"type":"tilelayer","x":1,"width":3,"height":1,"data":[7,7,7],"properties":[{"name":"elevation_y","value":0},{"name":"extrude_height","value":5},{"name":"ceiling_y","value":3}]}]}"#;
        let mut results = vec![];
        for source in [ldtk, tmj] {
            let mut m = map([2, 1, 1]);
            let recipe = Extrusion25dRecipe::from_json(source).unwrap();
            let receipt = recipe.patch(&m).unwrap().apply(&mut m).unwrap();
            assert_eq!(m.cells().count(), 7);
            assert_eq!(m.cell(P::new(1, 1, 0)), None);
            assert_eq!(m.cell(P::new(1, 2, 0)), Some(value(1)));
            assert_eq!(
                m.anchor_at(P::new(3, 0, 0)),
                Some((P::new(2, 0, 0), value(3)))
            );
            results.push(m.cells().collect::<Vec<_>>());
            receipt.inverse.apply(&mut m).unwrap();
            assert_eq!(m.cells().count(), 0);
        }
        assert_eq!(results[0], results[1]);
    }
    #[test]
    fn local_footprint_mismatch_requires_migration_before_merge() {
        let base = map([2, 1, 1]);
        let mut local = map([1; 3]);
        let mut incoming = base.clone();
        edit(&mut local, 15, 3);
        edit(&mut incoming, 15, 3);
        assert!(matches!(
            merge_gridmap_hot_reload_with_policy(
                &base, &local, &incoming, HotReloadConflictPolicy::RejectOnConflict,
            ).unwrap(),
            HotReloadOutcome::RequiresStructuralMigration {
                palette_id,
                old_footprint: [1, 1, 1],
                new_footprint: [2, 1, 1],
            } if palette_id == value(3).palette_id
        ));
    }
    #[test]
    fn reject_partial_match_across_two_cell_piece() {
        let piece = |layer, blocks_los| {
            let mut m = GridMap3d::default();
            let mut v = value(3);
            v.layer = layer;
            let mut entry = GridPaletteEntry::new(v.palette_id, "wall", GridBlockShape::Solid);
            entry.footprint = [2, 1, 1];
            entry.blocks_los = blocks_los;
            m.insert_palette_entry(entry).unwrap();
            let mut patch = GridMap3dPatch::new();
            patch
                .place_piece(&m, P::new(15, 0, 0), v, OverlapPolicy::Reject)
                .unwrap();
            patch.apply(&mut m).unwrap();
            m
        };
        let base = piece(0, true);
        let local = piece(1, true);
        let incoming = piece(1, false);
        // The anchor matches incoming, the packed follower's LOS hint matches base.
        let follower = P::new(16, 0, 0);
        assert_eq!(local.packed(follower), base.packed(follower));
        assert_eq!(local.anchor_at(follower), incoming.anchor_at(follower));
        let HotReloadOutcome::Rejected { conflicts } = merge_gridmap_hot_reload_with_policy(
            &base,
            &local,
            &incoming,
            HotReloadConflictPolicy::RejectOnConflict,
        )
        .unwrap() else {
            panic!("expected a divergent footprint")
        };
        assert_eq!(
            conflicts,
            [HotReloadConflict {
                cell: follower,
                base: base.packed(follower),
                local: local.packed(follower),
                incoming: incoming.packed(follower),
            }]
        );
    }
    #[test]
    fn three_way_protects_local_and_merges_uncontested_edits() {
        let mut base = map([2, 1, 1]);
        edit(&mut base, 0, 1);
        edit(&mut base, 4, 1);
        let mut artist = base.clone();
        edit(&mut artist, 0, 2);
        edit(&mut artist, 4, 0);
        edit(&mut artist, 7, 1);
        for policy in [
            HotReloadConflictPolicy::KeepLocal,
            HotReloadConflictPolicy::PreferIncoming,
            HotReloadConflictPolicy::RejectOnConflict,
        ] {
            let mut live = base.clone();
            edit(&mut live, 0, 0);
            edit(&mut live, 10, 2);
            let result =
                merge_gridmap_hot_reload_with_policy(&base, &live, &artist, policy).unwrap();
            if policy == HotReloadConflictPolicy::RejectOnConflict {
                assert!(
                    matches!(result,HotReloadOutcome::Rejected{conflicts} if conflicts.len()==1)
                );
                assert!(live.cell(P::new(4, 0, 0)).is_some());
                continue;
            }
            let HotReloadOutcome::Ready { patch, conflicts } = result else {
                panic!()
            };
            assert_eq!(conflicts.len(), 1);
            assert!(conflicts[0].local.is_none());
            patch.apply(&mut live).unwrap();
            assert_eq!(
                live.cell(P::default()),
                (policy == HotReloadConflictPolicy::PreferIncoming).then_some(value(2))
            );
            assert_eq!(live.cell(P::new(4, 0, 0)), None);
            assert_eq!(live.cell(P::new(7, 0, 0)), Some(value(1)));
            assert_eq!(live.cell(P::new(10, 0, 0)), Some(value(2)));
        }
    }
    #[test]
    fn follower_conflict_structural_migration_and_failed_cook_are_atomic() {
        let base = map([3, 4, 1]);
        let mut live = base.clone();
        let mut artist = base.clone();
        edit(&mut live, 16, 2);
        edit(&mut artist, 15, 3);
        let before = live
            .publication_token(P::new(16, 0, 0).chunk_coord())
            .unwrap();
        let HotReloadOutcome::Ready { patch, conflicts } =
            merge_gridmap_hot_reload(&base, &live, &artist).unwrap()
        else {
            panic!()
        };
        assert_eq!(conflicts.len(), 1);
        assert_eq!(patch.apply(&mut live).unwrap().changed_cells, 0);
        assert!(matches!(
            merge_gridmap_hot_reload(&base, &live, &map([1; 3])).unwrap(),
            HotReloadOutcome::RequiresStructuralMigration {
                old_footprint: [3, 4, 1],
                new_footprint: [1, 1, 1],
                ..
            }
        ));
        let bad = Extrusion25dRecipe::from_json(
            r#"{"layers":[{"width":1,"height":1,"data":[1],"extrude_height":2147483647}]}"#,
        )
        .unwrap();
        assert!(bad.patch(&live).is_err());
        assert!(live.is_token_current(&before));
        let HotReloadOutcome::Ready { patch, .. } = merge_gridmap_hot_reload_with_policy(
            &base,
            &live,
            &artist,
            HotReloadConflictPolicy::PreferIncoming,
        )
        .unwrap() else {
            panic!()
        };
        patch.apply(&mut live).unwrap();
        assert_eq!(live.cells().count(), 12);
        assert_eq!(live.cell(P::new(16, 3, 0)), Some(value(3)));
    }
}
