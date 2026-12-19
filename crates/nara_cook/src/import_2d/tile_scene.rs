//! Lower visible grid layers to a runtime scene. The primary product of the
//! same source supplies the tileset. No scene RON or JSON is shipped.

use std::collections::BTreeSet;

use nara_asset::{AssetId, AssetProductRef, ImportError};
use nara_core::{DocumentId, EntityUuid, Vec2};
use nara_reflect::ComponentSchemaCatalog;
use nara_scene::{
    authoring::{SceneDocument, SceneEntity, TilemapSource},
    components::Transform2d,
    cook::{CookedSceneOutput, cook_flattened_scene},
};

use super::{
    ImportedLdtkProject, ImportedTiledMap, LdtkLayerKind, MAX_ELEMENTS, TiledLayer, cells,
};

pub(super) fn tiled(id: AssetId, map: &ImportedTiledMap) -> Result<CookedSceneOutput, ImportError> {
    let mut scene = MapScene::new(id)?;
    let first = map.tilesets[0].first_gid;
    for (index, layer) in map.layers.iter().enumerate() {
        let TiledLayer::TileLayer {
            name,
            width,
            height,
            tiles,
            ..
        } = layer
        else {
            continue;
        };
        let mut grid = Layer::new(
            *width,
            *height,
            index,
            Vec2::new(map.tile_width as f32, map.tile_height as f32),
        )?;
        for (i, tile) in tiles.iter().enumerate() {
            if tile.gid != 0 {
                // The parser checked the GID range against MAX_TILESET_TILES.
                grid.tiles[i] = (
                    (tile.gid - first + 1) as u16,
                    Flips {
                        horizontal: tile.flip_h,
                        vertical: tile.flip_v,
                        diagonal: tile.flip_d,
                    },
                );
            }
        }
        scene.push(name, grid, Vec2::ZERO)?;
    }
    scene.finish()
}

pub(super) fn ldtk(
    id: AssetId,
    project: &ImportedLdtkProject,
) -> Result<CookedSceneOutput, ImportError> {
    let mut scene = MapScene::new(id)?;
    for level in &project.levels {
        // LDtk lists the frontmost layer first. Nara draws lower layers first.
        for (index, layer) in level.layers.iter().rev().enumerate() {
            if layer.kind == LdtkLayerKind::Entities
                || (layer.kind == LdtkLayerKind::IntGrid
                    && layer.auto_layer_tiles.is_empty()
                    && layer.grid_tiles.is_empty())
            {
                continue;
            }
            let side = layer.grid_size;
            let width = layer.columns.unwrap_or_else(|| level.px_wid.div_ceil(side));
            let height = layer.rows.unwrap_or_else(|| level.px_hei.div_ceil(side));
            let mut grid = Layer::new(width, height, index, Vec2::splat(side as f32))?;
            let name = format!("{}/{}", level.identifier, layer.identifier);
            for tile in layer.auto_layer_tiles.iter().chain(&layer.grid_tiles) {
                let [x, y] = tile.px;
                if x < 0
                    || y < 0
                    || !(x as u32).is_multiple_of(side)
                    || !(y as u32).is_multiple_of(side)
                    || x as u32 / side >= width
                    || y as u32 / side >= height
                {
                    return Err(ImportError::adapter(format!(
                        "LDtk layer '{name}' has an off-grid tile at ({x}, {y})"
                    )));
                }
                let cell = &mut grid.tiles[((y as u32 / side) * width + x as u32 / side) as usize];
                if cell.0 != 0 {
                    return Err(ImportError::adapter(format!(
                        "LDtk layer '{name}' contains stacked tiles at ({x}, {y})"
                    )));
                }
                *cell = (
                    (tile.tile_id + 1) as u16,
                    Flips {
                        horizontal: tile.flip_h,
                        vertical: tile.flip_v,
                        diagonal: false,
                    },
                );
            }
            let offset = Vec2::new(level.world_x as f32, -(level.world_y as f32));
            scene.push(&name, grid, offset)?;
        }
    }
    scene.finish()
}

#[derive(Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord)]
struct Flips {
    horizontal: bool,
    vertical: bool,
    diagonal: bool,
}

struct Layer {
    width: u32,
    height: u32,
    index: i32,
    tile_size: Vec2,
    tiles: Vec<(u16, Flips)>,
}

impl Layer {
    fn new(width: u32, height: u32, index: usize, tile_size: Vec2) -> Result<Self, ImportError> {
        let count = cells(width, height).map_err(ImportError::adapter)?;
        Ok(Self {
            width,
            height,
            index: index as i32,
            tile_size,
            tiles: vec![(0, Flips::default()); count],
        })
    }

    // TilemapSource stores indices only. Group cells with the same orientation
    // and apply one transform per group, reversing the permutation of positions.
    fn oriented(&self, id: AssetId, flips: Flips, offset: Vec2) -> (TilemapSource, Transform2d) {
        let size = self.tile_size * Vec2::new(self.width as f32, self.height as f32);
        let mut transform = Transform2d::from_translation(offset);
        if flips.horizontal {
            transform.scale.x = -1.0;
            transform.translation.x += size.x;
        }
        if flips.vertical {
            transform.scale.y = -1.0;
            transform.translation.y -= size.y;
        }
        // Tiled swaps screen axes before horizontal and vertical reflections.
        let (width, height, tile_size) = if flips.diagonal {
            transform.rotation = std::f32::consts::FRAC_PI_2;
            transform.scale = Vec2::new(-transform.scale.y, transform.scale.x);
            (
                self.height,
                self.width,
                Vec2::new(self.tile_size.y, self.tile_size.x),
            )
        } else {
            (self.width, self.height, self.tile_size)
        };
        let mut cells = vec![0; self.tiles.len()];
        for (i, &(tile, orientation)) in self.tiles.iter().enumerate() {
            if tile == 0 || orientation != flips {
                continue;
            }
            let mut x = i as u32 % self.width;
            let mut y = i as u32 / self.width;
            if flips.horizontal {
                x = self.width - 1 - x;
            }
            if flips.vertical {
                y = self.height - 1 - y;
            }
            if flips.diagonal {
                std::mem::swap(&mut x, &mut y);
            }
            // Exported rows count down from the top left. Scene rows grow in +Y.
            cells[((height - 1 - y) * width + x) as usize] = tile;
        }
        (
            TilemapSource {
                tileset: id,
                tile_size,
                width,
                height,
                origin_x: 0,
                origin_y: -(height as i32),
                layer: self.index,
                cells: cells.into(),
            },
            transform,
        )
    }
}

struct MapScene {
    id: AssetId,
    document: SceneDocument,
    remaining: usize,
}

impl MapScene {
    fn new(id: AssetId) -> Result<Self, ImportError> {
        let document = DocumentId::try_from_uuid(id.as_uuid()).map_err(ImportError::adapter)?;
        Ok(Self {
            id,
            document: SceneDocument::new(document),
            remaining: MAX_ELEMENTS,
        })
    }

    fn push(&mut self, name: &str, layer: Layer, offset: Vec2) -> Result<(), ImportError> {
        let mut orientations: BTreeSet<_> = layer
            .tiles
            .iter()
            .filter_map(|&(tile, flips)| (tile != 0).then_some(flips))
            .collect();
        if orientations.is_empty() {
            orientations.insert(Flips::default());
        }
        // Bound sparse LDtk layers and transformed grids in aggregate.
        self.remaining = self
            .remaining
            .checked_sub(layer.tiles.len() * orientations.len())
            .ok_or_else(|| ImportError::adapter("tilemap exceeds expanded cell budget"))?;
        for flips in orientations {
            let (grid, transform) = layer.oriented(self.id, flips, offset);
            let key = format!("tilemap/layer/{}", self.document.entities.len());
            let uuid = AssetProductRef::named(self.id, &key)
                .and_then(|r| r.product().as_subproduct())
                .ok_or(ImportError::EmptyProductName)?;
            let mut row = SceneEntity::new(
                EntityUuid::try_from_uuid(uuid).map_err(ImportError::adapter)?,
                name,
            );
            row.set(&transform).map_err(ImportError::adapter)?;
            row.set(&grid).map_err(ImportError::adapter)?;
            self.document.entities.push(row);
        }
        Ok(())
    }

    fn finish(self) -> Result<CookedSceneOutput, ImportError> {
        cook_flattened_scene(&self.document, &ComponentSchemaCatalog::default())
            .map_err(ImportError::adapter)
    }
}
