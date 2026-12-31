//! Tiled and LDtk extrusion recipes and their bounded grid edit passes.

use super::{
    CookChunks, CookResult, Extrusion25dRecipe, ExtrusionLayer, ExtrusionPlacement,
    GridMap3dCookError, MAX_EDITS, P,
};
use GridMap3dCookError::InvalidRecipe as invalid;
use nara_gridmap_3d::{
    GridCellValue, GridMap3d, GridMap3dError, GridMap3dPatch, GridTopology, OverlapPolicy,
    PaletteId,
};
use serde_json::Value;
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
    // These fields can only be numbers or booleans. Never clone arbitrary JSON subtrees.
    let mut out = serde_json::Map::new();
    let mut insert = |key: &str, value: &Value| {
        out.insert(
            key.to_owned(),
            match value {
                Value::Bool(_) | Value::Number(_) => value.clone(),
                _ => Value::Null,
            },
        );
    };
    const KEYS: [&str; 6] = [
        "palette_id",
        "elevation_y",
        "extrude_height",
        "ceiling_y",
        "doorway",
        "clear",
    ];
    for key in KEYS {
        if let Some(field) = v.get(key) {
            insert(key, field);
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
            if KEYS.contains(&key) {
                insert(key, field.get(value).ok_or(invalid(value))?);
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
        // Bound the complete JSON tree, including ignored layers and custom fields.
        if source.len() > crate::import_2d::MAX_SOURCE_BYTES {
            return Err(invalid("source byte limit"));
        }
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
        self.visit_edits(map, &mut |a, b, _| chunks.cover(a, b))?;
        let mut patch = GridMap3dPatch::new();
        self.visit_edits(map, &mut |a, b, edit| {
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
        visit: &mut dyn FnMut(P, P, ExtrusionEdit) -> CookResult<()>,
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
