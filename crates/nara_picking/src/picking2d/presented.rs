//! Per-view tile geometry and the painter keys needed to compare it with submitted draws.
use super::coverage::{finite_xy_affine, mask_contains_point, placed_affine, projected_affine};
use super::hierarchy::{Hierarchy, visible_on};
use super::order::{resolve_order, sprite_order};
use super::query::in_viewport;
use super::{Pick2dPolicy, PickTileLayer2d, PickTilemapLayer2d, Pickable2d, RayPickHit2d};
use nara_asset::tilemap::TilemapMutationLog;
use nara_core::Vec2;
use nara_ecs::bevy_ecs::{system::SystemState, world::FromWorld};
use nara_ecs::{
    Entity, Query, Resource, SystemParam, With, World, bevy_ecs::entity::EntityHashMap,
};
use nara_render_2d::camera::parallax;
use nara_render_2d::sprite::{PainterHierarchyIndex, PainterOrder, Sprite};
use nara_render_2d::{camera::parallax::ParallaxScene, mesh2d::Mesh2d};
use nara_render_data::{ClipMask2d, RenderLayers};
use nara_render_frame::{ExtractedView, SpritePickPosition2d, WorldCanvasFrame};
use nara_scene::spatial::{GlobalRenderOrder2d, GlobalTransform, InheritedVisibility};
use std::sync::{Mutex, OnceLock};

/// Manual packets can be queried directly before the next input schedule.
/// Keep their first observation on the same capture path as extracted views.
#[derive(Resource)]
pub(super) struct ManualCapture(Mutex<SystemState<TileCapture<'static, 'static>>>);
impl FromWorld for ManualCapture {
    fn from_world(world: &mut World) -> Self {
        Self(Mutex::new(SystemState::new(world)))
    }
}

pub(crate) struct FlatFrame {
    view: ExtractedView,
    pub(crate) parallax: bool,
    snapshot: OnceLock<Snapshot>,
}

#[derive(Default)]
struct Snapshot {
    tiles: Vec<Tile>,
    draws: EntityHashMap<(PainterOrder, PainterPath)>,
}

type PainterPath = (u32, Vec<usize>);
type Placement = Option<parallax::ParallaxPlacement>;
struct Tile {
    entity: Entity,
    layer: PickTileLayer2d,
    global: GlobalTransform,
    pose: Placement,
    masks: Vec<(ClipMask2d, GlobalTransform, Placement)>,
    scene: GlobalRenderOrder2d,
    hierarchy: PainterPath,
}

type Layers<'w, 's> = Query<
    'w,
    's,
    (
        Entity,
        Option<&'static PickTileLayer2d>,
        &'static GlobalTransform,
        Option<&'static InheritedVisibility>,
        Option<&'static RenderLayers>,
        Option<&'static PickTilemapLayer2d>,
        Option<&'static TilemapMutationLog>,
    ),
    (
        With<Pickable2d>,
        nara_ecs::bevy_ecs::query::Or<(With<PickTileLayer2d>, With<PickTilemapLayer2d>)>,
    ),
>;

#[derive(SystemParam)]
pub(crate) struct TileCapture<'w, 's> {
    tiles: Layers<'w, 's>,
    sprites: Query<'w, 's, (Entity, &'static Sprite, &'static GlobalTransform)>,
    meshes: Query<'w, 's, (Entity, &'static Mesh2d, &'static GlobalTransform), With<Pickable2d>>,
    hierarchy: super::hierarchy::PickHierarchy<'w, 's>,
    parallax: ParallaxScene<'w, 's>,
}

impl FlatFrame {
    pub(crate) fn new(view: ExtractedView, parallax: bool) -> Self {
        Self {
            view,
            parallax,
            snapshot: OnceLock::new(),
        }
    }

    pub(crate) fn freeze(&self, sources: &TileCapture) {
        self.snapshot.get_or_init(|| {
            let has_parallax = self.parallax && !sources.parallax.is_empty();
            sources.capture(
                &self.view,
                &sources.hierarchy,
                |_| true,
                |e, mapping| {
                    has_parallax
                        .then(|| sources.parallax.placement(e, mapping))
                        .flatten()
                },
            )
        });
    }

    pub(super) fn observe(&self, world: &World) {
        if self.snapshot.get().is_none()
            && let Some(state) = world.get_resource::<ManualCapture>()
        {
            let mut state = state
                .0
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Ok(sources) = state.get(world) {
                // This cached state predates filters registered between plugin build
                // and the first schedule. Check live eligibility, hierarchy, and parallax.
                self.snapshot.get_or_init(|| {
                    sources.capture(
                        &self.view,
                        world,
                        |entity| crate::enabled_entity(world, entity).is_some(),
                        |entity, mapping| {
                            self.parallax
                                .then(|| parallax::world_placement(world, entity, mapping))
                                .flatten()
                        },
                    )
                });
            }
        }
    }

    pub(crate) fn pick(
        &self,
        canvas: Option<WorldCanvasFrame>,
        position: SpritePickPosition2d,
        policy: Pick2dPolicy,
        sprite: Option<RayPickHit2d>,
        eligible: impl Fn(Entity) -> bool,
    ) -> Option<RayPickHit2d> {
        let Some(snapshot) = self.snapshot.get().filter(|s| !s.tiles.is_empty()) else {
            return sprite;
        };
        let (raster, screen_position) = match position {
            SpritePickPosition2d::Raster(p) => (p, p),
            SpritePickPosition2d::Target(p) => (
                match canvas {
                    Some(canvas) => Vec2::from_array(
                        canvas
                            .mapping()
                            .panel_to_target_physical(p.as_dvec2().to_array())?,
                    ),
                    None => p,
                },
                p,
            ),
        };
        in_viewport(&self.view, raster)?;
        let point = self.view.viewport_to_world(raster)?;
        let compare =
            |(a, order_a, path_a): &(Entity, PainterOrder, &PainterPath),
             (b, order_b, path_b): &(Entity, PainterOrder, &PainterPath)| {
                order_a
                    .compare(order_b)
                    .then_with(|| path_a.cmp(path_b))
                    .then_with(|| a.index_u32().cmp(&b.index_u32()))
            };
        let tile = snapshot
            .tiles
            .iter()
            .filter_map(|tile| {
                if !eligible(tile.entity)
                    || policy.respect_masks
                        && !tile.masks.iter().all(|&(clip, ref global, pose)| {
                            mask_contains_point(clip, global, point, pose)
                        })
                {
                    return None;
                }
                let order = tile.layer.hit_order(
                    &tile.global,
                    point,
                    tile.pose,
                    policy.skip_empty_tiles,
                    (tile.scene, 0.),
                )?;
                Some((tile.entity, order, &tile.hierarchy))
            })
            .max_by(compare);
        let Some(tile) = tile else { return sprite };
        if let Some(hit) = sprite {
            // External geometry with no corresponding ECS draw has no comparable key.
            let Some((order, path)) = snapshot.draws.get(&hit.entity) else {
                return Some(hit);
            };
            if !compare(&tile, &(hit.entity, *order, path)).is_gt() {
                return Some(hit);
            }
        }
        Some(RayPickHit2d {
            entity: tile.0,
            camera: self.view.camera_entity,
            view: self.view.id,
            screen_position,
            world_position: point,
        })
    }
}

impl TileCapture<'_, '_> {
    fn capture(
        &self,
        view: &ExtractedView,
        hierarchy: &impl Hierarchy,
        enabled: impl Fn(Entity) -> bool,
        placement: impl Fn(Entity, nara_render_frame::ViewMapping2d) -> Placement,
    ) -> Snapshot {
        let mut snapshot = Snapshot::default();
        if self.tiles.is_empty() {
            return snapshot;
        }
        let layers = RenderLayers::from(view.view_layers);
        let mapping = view.mapping_2d().expect("flat view");
        let depth = hierarchy.depth_bound();
        let parent = |e| hierarchy.parent(e);
        let scene = |e| hierarchy.scene_order(e);
        let pose = |e| placement(e, mapping);
        let mut index = PainterHierarchyIndex::default();
        let mut path = |e| hierarchy.path(&mut index, e);
        for (entity, layer, global, visible, mask, link, log) in &self.tiles {
            if !enabled(entity) || !visible_on(layers, visible, mask) {
                continue;
            }
            let Some(layer) = PickTileLayer2d::freeze(layer, link, log) else {
                continue;
            };
            let mut masks = Vec::new();
            hierarchy.visit_masks(entity, |node, clip, global| {
                masks.push((clip, *global, pose(node)));
                true
            });
            snapshot.tiles.push(Tile {
                entity,
                layer,
                global: *global,
                pose: pose(entity),
                masks,
                scene: scene(entity),
                hierarchy: path(entity),
            });
        }
        if snapshot.tiles.is_empty() {
            return snapshot;
        }
        for (entity, sprite, global) in &self.sprites {
            if !enabled(entity) {
                continue;
            }
            let Some(affine) = projected_affine(global) else {
                continue;
            };
            let order = sprite_order(
                entity,
                sprite,
                placed_affine(affine, pose(entity)),
                scene(entity),
                depth,
                |_| 0.,
                |child| {
                    let (e, s, g) = self.sprites.get(parent(child)?).ok()?;
                    enabled(e).then_some(())?;
                    Some((e, s, placed_affine(finite_xy_affine(g)?, pose(e)), scene(e)))
                },
            );
            if let Some(order) = order {
                snapshot.draws.insert(entity, (order, path(entity)));
            }
        }
        for (entity, mesh, global) in &self.meshes {
            if !enabled(entity) {
                continue;
            }
            let Some(affine) = projected_affine(global) else {
                continue;
            };
            let painter = PainterOrder {
                layer: mesh.layer,
                z: mesh.z_order,
                ..Default::default()
            };
            if let Some(order) = resolve_order(
                painter,
                scene(entity),
                placed_affine(affine, pose(entity)),
                None,
                0.,
            ) {
                snapshot.draws.insert(entity, (order, path(entity)));
            }
        }
        snapshot
    }
}
