//! Lower Tiled and LDtk maps to a runtime scene with stable source-derived entity UUIDs,
//! Y-up layer offsets, visibility handling, and configurable semantic lowering.
//! Each plane selects one exact tileset product. No scene RON or JSON is shipped.

use nara_asset::tilemap::{TileGridProjection2d, TileSetAsset};
use nara_scene::components::{Spline2d, TilemapTerrainIntent};
use std::collections::BTreeSet;

use nara_asset::{AssetId, AssetProductRef, ImportError};
use nara_core::{DocumentId, EntityUuid, Vec2};
use nara_reflect::{ComponentCodecError, ComponentSchema, ComponentSchemaCatalog, Schema};
use nara_scene::{
    Name, Tags, Visibility,
    authoring::{ColliderSource, SceneDocument, SceneEntity, TilemapSource},
    components::{TileOrientations, Transform},
    cook::{CookedSceneOutput, cook_flattened_scene},
};

// The column set is shared by both lowerers. The scene encoder supplies Name.
pub(super) fn scene_column_schemas() -> Result<[ComponentSchema; 9], ComponentCodecError> {
    Ok([
        Name::type_schema()?,
        Spline2d::type_schema()?,
        TilemapTerrainIntent::type_schema()?,
        Transform::type_schema()?,
        TilemapSource::type_schema()?,
        TileOrientations::type_schema()?,
        ColliderSource::type_schema()?,
        Tags::type_schema()?,
        Visibility::type_schema()?,
    ])
}

use super::{
    Import2dError, MAX_ELEMENTS, MAX_SOURCE_BYTES, MapImportSemanticReport, SemanticImportMode,
    SemanticRole, UnmappedSemanticItem, cells,
};

mod ldtk;
mod tiled;

pub use ldtk::lower_ldtk_scene;
pub(super) use ldtk::{attach_rules, lower_ldtk_with_sets};
pub use tiled::lower_tiled_scene;

/// Cooked tilemap scene paired with its structured semantic lowering and unmapped report.
#[derive(Debug)]
pub struct LoweredMapScene {
    pub scene: CookedSceneOutput,
    pub report: MapImportSemanticReport,
}

fn y_up_offset(x: f64, y: f64) -> Vec2 {
    let wx = x as f32;
    let wy = -(y as f32);
    Vec2::new(
        if wx == 0.0 { 0.0 } else { wx },
        if wy == 0.0 { 0.0 } else { wy },
    )
}

#[derive(Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord)]
struct Flips {
    horizontal: bool,
    vertical: bool,
    diagonal: bool,
}

struct Layer {
    projection: TileGridProjection2d,
    product: AssetProductRef,
    origin: [i32; 2],
    intent: Option<TilemapTerrainIntent>,
    width: u32,
    height: u32,
    index: i32,
    tile_size: Vec2,
    tiles: Vec<(u16, Flips)>,
}

impl Layer {
    fn into_grid(self) -> (TilemapSource, TileOrientations) {
        let mut cells = vec![0; self.tiles.len()];
        let mut orientations = TileOrientations::default();
        let width = self.width as usize;
        for (i, (tile, flips)) in self.tiles.into_iter().enumerate() {
            let row = self.height as usize - 1 - i / width;
            let index = row * width + i % width;
            cells[index] = tile;
            // Tiled swaps screen axes before H/V. In Y-up coordinates the swap is
            // (-y, -x), i.e. mirror X then turn CCW. Move H/V before the turn.
            if flips.diagonal {
                orientations.set(index, !flips.vertical, flips.horizontal, 1);
            } else {
                orientations.set(index, flips.horizontal, flips.vertical, 0);
            }
        }
        (
            TilemapSource {
                projection: self.projection,
                tileset: self.product,
                tile_size: self.tile_size,
                width: self.width,
                height: self.height,
                origin_x: self.origin[0],
                origin_y: self.origin[1],
                layer: self.index,
                cells: cells.into(),
            },
            orientations,
        )
    }
}

struct MapScene {
    id: AssetId,
    document: SceneDocument,
    cells_left: usize,
    text_left: usize,
    seen_uuids: BTreeSet<EntityUuid>,
    report: MapImportSemanticReport,
}

impl MapScene {
    fn new(id: AssetId) -> Result<Self, ImportError> {
        let document = DocumentId::try_from_uuid(id.as_uuid()).map_err(ImportError::adapter)?;
        Ok(Self {
            id,
            document: SceneDocument::new(document),
            cells_left: MAX_ELEMENTS,
            // Allow names and IDs to repeat in scene keys, rows and diagnostics.
            text_left: 4 * MAX_SOURCE_BYTES,
            seen_uuids: BTreeSet::new(),
            report: MapImportSemanticReport::default(),
        })
    }

    fn new_layer(
        &mut self,
        width: u32,
        height: u32,
        index: usize,
        tile_size: Vec2,
        product: AssetProductRef,
    ) -> Result<Layer, ImportError> {
        let count = cells(width, height).map_err(ImportError::adapter)?;
        self.cells_left = self
            .cells_left
            .checked_sub(count)
            .ok_or_else(|| ImportError::adapter("tilemap exceeds expanded cell budget"))?;
        Ok(Layer {
            width,
            height,
            product,
            origin: [0, -(height as i32)],
            projection: TileGridProjection2d::Orthogonal,
            intent: None,
            index: index as i32,
            tile_size,
            tiles: vec![(0, Flips::default()); count],
        })
    }

    fn charge_text(&mut self, bytes: usize) -> Result<(), ImportError> {
        self.text_left = self
            .text_left
            .checked_sub(bytes)
            .ok_or_else(|| ImportError::adapter("tilemap exceeds expanded text budget"))?;
        Ok(())
    }

    fn unmapped(&mut self, item: UnmappedSemanticItem) -> Result<(), ImportError> {
        self.charge_text(
            item.layer_name.len()
                + item.layer_id.len()
                + item.item_id.as_ref().map_or(0, String::len)
                + item.item_name.len()
                + item.item_type.len(),
        )?;
        self.report.unmapped.push(item);
        Ok(())
    }

    fn semantic_tags(
        &mut self,
        role: SemanticRole,
        rule_tags: &[String],
        source_tags: &[String],
    ) -> Result<Tags, ImportError> {
        let mut tags = match role {
            SemanticRole::Spawn => Tags::single("spawn"),
            SemanticRole::Trigger => Tags::from(["trigger", "sensor"].as_slice()),
            SemanticRole::Blocker => Tags::from(["blocker", "solid"].as_slice()),
            SemanticRole::Ignore => Tags::new(),
        };
        for tag in rule_tags.iter().chain(source_tags) {
            if !tag.is_empty() {
                self.charge_text(tag.len())?;
                tags.insert(tag.clone());
            }
        }
        Ok(tags)
    }

    fn record_role(&mut self, role: SemanticRole) {
        match role {
            SemanticRole::Spawn => self.report.spawns += 1,
            SemanticRole::Trigger => self.report.triggers += 1,
            SemanticRole::Blocker => self.report.blockers += 1,
            SemanticRole::Ignore => self.report.ignored_items += 1,
        }
    }

    fn new_entity(&mut self, key: &str, name: &str) -> Result<SceneEntity, ImportError> {
        if self.document.entities.len() >= nara_scene::authoring::prefab::MAX_EXPANDED_ENTITIES {
            return Err(ImportError::adapter(
                "tilemap exceeds expanded entity budget",
            ));
        }
        self.charge_text(key.len() + name.len())?;
        Ok(SceneEntity::new(self.derive_uuid(key)?, name))
    }

    fn derive_uuid(&mut self, key: &str) -> Result<EntityUuid, ImportError> {
        let uuid = AssetProductRef::named(self.id, key)
            .and_then(|r| r.product().as_subproduct())
            .ok_or(ImportError::EmptyProductName)?;
        let entity_id = EntityUuid::try_from_uuid(uuid).map_err(ImportError::adapter)?;
        if !self.seen_uuids.insert(entity_id) {
            return Err(ImportError::adapter(format!(
                "derived duplicate tilemap entity UUID {entity_id} for key '{key}'"
            )));
        }
        Ok(entity_id)
    }

    fn push_tile_layer(
        &mut self,
        name: &str,
        base_key: &str,
        layer: Layer,
        offset: Vec2,
        visible: bool,
        set: Option<&TileSetAsset>,
    ) -> Result<(), ImportError> {
        self.report.visual_layers += 1;
        if !visible {
            self.report.hidden_visual_layers += 1;
        }
        let mut layer = layer;
        let intent = layer.intent.take();
        let (mut grid, orientations) = layer.into_grid();
        if let (Some(intent), Some(set)) = (&intent, set) {
            grid.cells = intent
                .resolve_tilemap(&grid, set)
                .map_err(ImportError::adapter)?
                .into();
        }
        let mut row = self.new_entity(base_key, name)?;
        row.set(&Transform::from_xy(offset.x, offset.y))
            .map_err(ImportError::adapter)?;
        row.set(&grid).map_err(ImportError::adapter)?;
        if let Some(intent) = intent {
            row.set(&intent).map_err(ImportError::adapter)?;
        }
        if !orientations.words.0.is_empty() {
            row.set(&orientations).map_err(ImportError::adapter)?;
        }
        if !visible {
            row.set(&Visibility::Hidden).map_err(ImportError::adapter)?;
        }
        self.document.entities.push(row);
        Ok(())
    }

    fn push_semantic_entity(
        &mut self,
        key: &str,
        name: &str,
        transform: Transform,
        collider: Option<ColliderSource>,
        tags: Tags,
        visible: bool,
    ) -> Result<(), ImportError> {
        let mut row = self.new_entity(key, name)?;
        row.set(&transform).map_err(ImportError::adapter)?;
        if let Some(collider) = collider {
            row.set(&collider).map_err(ImportError::adapter)?;
        }
        if !tags.is_empty() {
            row.set(&tags).map_err(ImportError::adapter)?;
        }
        if !visible {
            row.set(&Visibility::Hidden).map_err(ImportError::adapter)?;
        }
        self.document.entities.push(row);
        Ok(())
    }

    fn finish(self, mode: SemanticImportMode) -> Result<LoweredMapScene, ImportError> {
        if mode == SemanticImportMode::Strict && self.report.has_unmapped() {
            return Err(ImportError::adapter(Import2dError::UnmappedSemantics {
                report: Box::new(self.report),
            }));
        }
        let scene = cook_flattened_scene(&self.document, &ComponentSchemaCatalog::default())
            .map_err(ImportError::adapter)?;
        Ok(LoweredMapScene {
            scene,
            report: self.report,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::import_2d::{
        MapImportSemanticConfig, TiledLayer, UnmappedSemanticKind, UnmappedSemanticReason,
        import_tiled_json,
    };

    fn asset() -> AssetId {
        "0193a100-1111-7000-8000-000000000001".parse().unwrap()
    }

    #[test]
    fn failed_layer_reservation_leaves_the_remaining_cells_available() {
        let mut scene = MapScene::new(asset()).unwrap();
        scene.cells_left = 2;
        let product = AssetProductRef::primary(asset());
        assert!(scene.new_layer(3, 1, 0, Vec2::ONE, product).is_err());
        let layer = scene.new_layer(1, 2, 0, Vec2::ONE, product).unwrap();
        assert_eq!(layer.origin, [0, -2]);
        assert!(scene.new_layer(1, 1, 1, Vec2::ONE, product).is_err());
    }

    #[test]
    fn repeated_layer_context_is_charged_for_every_diagnostic() {
        let mut scene = MapScene::new(asset()).unwrap();
        let item = UnmappedSemanticItem {
            kind: UnmappedSemanticKind::LdtkEntity,
            layer_name: "map/spawns".into(),
            layer_id: "layer".into(),
            item_id: None,
            item_name: "hero".into(),
            item_type: "spawn".into(),
            reason: UnmappedSemanticReason::VisualOnlyMode,
        };
        scene.text_left = 2 * (item.layer_name.len() + item.layer_id.len());
        scene.unmapped(item.clone()).unwrap();
        assert!(scene.unmapped(item).is_err());
        assert_eq!(scene.report.unmapped_count(), 1);
    }

    #[test]
    fn edited_dense_height_is_validated_before_negating_the_origin() {
        let mut map = import_tiled_json(br#"{
            "orientation":"orthogonal","width":1,"height":1,"tilewidth":1,"tileheight":1,
            "tilesets":[{"firstgid":1,"name":"base","tilewidth":1,"tileheight":1,"columns":1,"tilecount":1}],
            "layers":[{"id":1,"type":"tilelayer","name":"ground","data":[1]}]
        }"#).unwrap();
        let TiledLayer::TileLayer { height, .. } = &mut map.layers[0] else {
            panic!()
        };
        *height = 1 << 31;
        assert!(lower_tiled_scene(asset(), &map, &MapImportSemanticConfig::default()).is_err());
    }
}
