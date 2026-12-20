//! Geometry-based picking for sprites and meshes using their painter order.

use nara_asset::{
    AssetServer, AssetSlot, Assets, TextureRef,
    image::{ImageAsset, ImageFormat},
};
use nara_core::Vec2;
use nara_ecs::{Component, Entity, Resource, With, World};
use nara_render_data::{CanvasGroup2d, ClipMask2d, RenderLayers};
use nara_render_frame::{ExtractedView, RenderViewId};
use nara_scene::spatial::{ChildOf, GlobalTransform2d, InheritedVisibility};

use nara_render_2d::{
    camera::{CameraLayers2d, parallax},
    sprite::{PainterOrder, Sprite, painter_hierarchy_root},
};
pub use nara_render_frame::PresentedSpriteHit2d as RayPickHit2d;
use nara_render_frame::PresentedSpritePicks2d;

use crate::pointer::{PickHit, PointerPick, PointerPickEvent};

mod mesh;
pub use mesh::{pick_mesh_2d, pick_mesh_pointer_2d};
pub use nara_render_data::Pickable2d;

/// Marker preventing a 2D entity from intercepting picks when [`Pick2dPolicy::skip_locked`] is true.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Component)]
pub struct PickLocked2d;

/// Policy governing unified 2D picking across sprites, meshes, tilemaps, masks, and locks.
#[derive(Debug, Clone, Copy, PartialEq, Resource)]
pub struct Pick2dPolicy {
    /// Skip empty tilemap cells (`cell == 0`) so clicks pass through to lower layers.
    pub skip_empty_tiles: bool,
    /// Minimum effective alpha (`0.0..=1.0`) required for a textured sprite hit when CPU RGBA8
    /// pixel data is available. `None` tests quad geometry only.
    pub alpha_threshold: Option<f32>,
    /// Reject points outside active `ClipMask2d` / `CanvasGroup2d::clip_rect` bounds on the
    /// candidate entity or its ancestors.
    pub respect_masks: bool,
    /// Skip entities carrying [`PickLocked2d`].
    pub skip_locked: bool,
}

impl Default for Pick2dPolicy {
    fn default() -> Self {
        Self {
            skip_empty_tiles: true,
            alpha_threshold: None,
            respect_masks: true,
            skip_locked: true,
        }
    }
}

impl Pick2dPolicy {
    /// Enables non-empty tile filtering, RGBA8 alpha cutoff (`0.05`), clip masks, and lock skips.
    #[must_use]
    pub const fn strict() -> Self {
        Self {
            skip_empty_tiles: true,
            alpha_threshold: Some(0.05),
            respect_masks: true,
            skip_locked: true,
        }
    }

    #[must_use]
    pub const fn with_skip_empty_tiles(mut self, skip_empty_tiles: bool) -> Self {
        self.skip_empty_tiles = skip_empty_tiles;
        self
    }

    #[must_use]
    pub const fn with_alpha_threshold(mut self, alpha_threshold: Option<f32>) -> Self {
        self.alpha_threshold = alpha_threshold;
        self
    }

    #[must_use]
    pub const fn with_respect_masks(mut self, respect_masks: bool) -> Self {
        self.respect_masks = respect_masks;
        self
    }

    #[must_use]
    pub const fn with_skip_locked(mut self, skip_locked: bool) -> Self {
        self.skip_locked = skip_locked;
        self
    }
}

/// Grid occupancy and draw-order metadata for unified 2D picking over tilemap layers.
/// Cell `0` is empty; nonzero values denote occupied tiles.
#[derive(Debug, Clone, PartialEq, Component)]
pub struct PickTileLayer2d {
    pub tile_size: Vec2,
    pub origin_x: i32,
    pub origin_y: i32,
    pub width: u32,
    pub height: u32,
    pub layer: i32,
    pub sort_key: i32,
    pub y_sort_anchor: Option<Vec2>,
    pub cells: Vec<u16>,
}

impl PickTileLayer2d {
    #[must_use]
    pub fn new(tile_size: Vec2, width: u32, height: u32, layer: i32, cells: Vec<u16>) -> Self {
        Self {
            tile_size,
            origin_x: 0,
            origin_y: 0,
            width,
            height,
            layer,
            sort_key: 0,
            y_sort_anchor: None,
            cells,
        }
    }

    #[must_use]
    pub const fn with_origin(mut self, origin_x: i32, origin_y: i32) -> Self {
        self.origin_x = origin_x;
        self.origin_y = origin_y;
        self
    }

    #[must_use]
    pub const fn with_sort_key(mut self, sort_key: i32) -> Self {
        self.sort_key = sort_key;
        self
    }

    #[must_use]
    pub const fn with_y_sort_anchor(mut self, anchor: Vec2) -> Self {
        self.y_sort_anchor = Some(anchor);
        self
    }

    fn hit_order(
        &self,
        global: &GlobalTransform2d,
        world_position: Vec2,
        placement: Option<parallax::ParallaxPlacement>,
        skip_empty_tiles: bool,
    ) -> Option<PainterOrder> {
        let affine = global.affine();
        let determinant = affine.matrix2.determinant();
        if !self.tile_size.is_finite()
            || self.tile_size.min_element() <= 0.0
            || self.width == 0
            || self.height == 0
            || !determinant.is_finite()
            || determinant == 0.0
            || !global.z().is_finite()
        {
            return None;
        }
        let origin = placement.map_or(affine.translation, |pose| pose.presented);
        let local = (affine.matrix2.as_dmat2().inverse()
            * (world_position.as_dvec2() - origin.as_dvec2()))
        .as_vec2();
        if !local.is_finite() {
            return None;
        }
        let cx = (f64::from(local.x) / f64::from(self.tile_size.x)).floor() as i64
            - i64::from(self.origin_x);
        let cy = (f64::from(local.y) / f64::from(self.tile_size.y)).floor() as i64
            - i64::from(self.origin_y);
        if !(0..i64::from(self.width)).contains(&cx) || !(0..i64::from(self.height)).contains(&cy) {
            return None;
        }
        if skip_empty_tiles {
            let index = cy as usize * self.width as usize + cx as usize;
            if self.cells.get(index).copied().unwrap_or(0) == 0 {
                return None;
            }
        }
        let sort_y = self.y_sort_anchor.map_or(0.0, |anchor| {
            let cell_center = Vec2::new(
                (self.origin_x as f32 + cx as f32 + 0.5) * self.tile_size.x,
                (self.origin_y as f32 + cy as f32 + 0.5) * self.tile_size.y,
            );
            (affine.matrix2 * (cell_center + anchor)).y + origin.y
        });
        Some(PainterOrder {
            layer: self.layer,
            z: global.z(),
            sort_key: self.sort_key,
            sort_y,
        })
    }
}

impl PickHit for RayPickHit2d {
    fn entity(&self) -> Entity {
        self.entity
    }
}

/// Optional per-camera 2D picking settings (symmetric with [`crate::RayPick3d`]).
/// 2D cameras pick by default even without this component, using `drag_threshold = 4.0`.
#[derive(Clone, Copy, Debug, PartialEq, Component)]
pub struct RayPick2d {
    /// Logical pixels of travel before a press becomes a drag instead of a click.
    pub drag_threshold: f32,
}

impl Default for RayPick2d {
    fn default() -> Self {
        Self {
            drag_threshold: 4.0,
        }
    }
}

/// An orthographic pick query through a single point on the 2D world plane.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RayPickQuery2d {
    pub world_position: Vec2,
    pub layers: RenderLayers,
}

impl RayPickQuery2d {
    #[must_use]
    pub fn cast(self, world: &World) -> Option<Entity> {
        pick_2d(world, self.world_position, self.layers)
    }

    /// Casts using an explicit [`Pick2dPolicy`] instead of the world resource or default policy.
    #[must_use]
    pub fn cast_with_policy(self, world: &World, policy: Pick2dPolicy) -> Option<Entity> {
        pick_2d_with_policy(world, self.world_position, self.layers, policy)
    }

    /// Finds the first visible collider containing this point on the selected render layers.
    #[cfg(feature = "physics-2d")]
    #[must_use]
    pub fn cast_colliders(
        self,
        world: &World,
        filter: nara_physics2d::PhysicsQueryFilter2d,
    ) -> Option<Entity> {
        world
            .get_resource::<nara_physics2d::PhysicsWorld2d>()?
            .colliders_at_point(self.world_position, filter)
            .ok()?
            .into_iter()
            .find(|&entity| {
                world.get_entity(entity).is_ok_and(|entity| {
                    !entity.contains::<nara_ecs::Disabled>()
                        && entity
                            .get::<InheritedVisibility>()
                            .is_none_or(|visibility| visibility.get())
                        && self
                            .layers
                            .intersects(entity.get::<RenderLayers>().copied().unwrap_or_default())
                })
            })
    }

    /// Tests a point in the resolved view's target raster pixels. The camera's captured
    /// projection and layers are used, including zoom and camera rig effects.
    #[must_use]
    pub fn pick_pointer(
        world: &World,
        view: &ExtractedView,
        screen_position: Vec2,
    ) -> Option<RayPickHit2d> {
        let policy = world
            .get_resource::<Pick2dPolicy>()
            .copied()
            .unwrap_or_default();
        Self::pick_pointer_with_policy(world, view, screen_position, policy)
    }

    /// Tests a point in the resolved view's target raster pixels under an explicit [`Pick2dPolicy`].
    #[must_use]
    pub fn pick_pointer_with_policy(
        world: &World,
        view: &ExtractedView,
        screen_position: Vec2,
        policy: Pick2dPolicy,
    ) -> Option<RayPickHit2d> {
        let mapping = view.mapping_2d()?;
        in_viewport(view, screen_position)?;
        let world_position = view.viewport_to_world(screen_position)?;
        let layers = CameraLayers2d::for_view(world.get_resource(), view, |entity| {
            world.get::<RenderLayers>(entity).copied()
        });
        let entity = pick_with_translation(
            world,
            world_position,
            layers,
            |entity| parallax::world_placement(world, entity, mapping),
            policy,
        )?;
        Some(RayPickHit2d {
            entity,
            camera: view.camera_entity,
            view: view.id,
            screen_position,
            world_position,
        })
    }

    /// Picks submitted geometry from a successfully rendered 2D view, including an offscreen image.
    /// Geometry is frozen at submission. Despawns and pick locks apply in painter order.
    /// Use the physical target and stamp from the render report or image lease, and pass
    /// pixels in the final output, including any canvas scale and letterboxing.
    #[must_use]
    pub fn pick_presented_pointer(
        world: &World,
        target: nara_render_frame::RenderTarget,
        stamp: nara_render_frame::RenderPresentationStamp,
        view: RenderViewId,
        screen_position: Vec2,
    ) -> Option<RayPickHit2d> {
        let skip_locked = world
            .get_resource::<Pick2dPolicy>()
            .is_none_or(|policy| policy.skip_locked);
        world
            .get_resource::<PresentedSpritePicks2d>()?
            .pick_filtered(
                target,
                stamp,
                view,
                nara_render_frame::SpritePickPosition2d::Target(screen_position),
                world.entities(),
                |entity| !skip_locked || world.get::<PickLocked2d>(entity).is_none(),
            )
    }
}

fn in_viewport(view: &ExtractedView, screen_position: Vec2) -> Option<()> {
    nara_render_frame::view::viewport_contains_pixel(view.viewport, screen_position).then_some(())
}

/// A pointer and its 2D hit through a specific displayed camera view.
pub type PointerPick2d = PointerPick<RayPickHit2d>;

/// Ordered 2D scene pointer events (`Over`, `Out`, `Down`, `Drag`, `Up`, `Click`, `Cancel`)
/// after UI and cross-dimension topmost-view arbitration.
pub type PointerPickEvent2d = PointerPickEvent<RayPickHit2d>;

mod plugin {
    use std::collections::BTreeMap;

    use nara_app::{
        App, CoreStage::First, FrameIngress, FrameIntent, Plugin, PluginCategory,
        PluginDeclaration, PluginError, PluginId,
    };
    use nara_asset::{AssetServer, Assets, image::ImageAsset};
    use nara_core::Vec2;
    use nara_ecs::{
        Entity, Has, IntoScheduleConfigs, Query, Res, ResMut, Resource, SystemParam, With,
        bevy_ecs::{
            entity::Entities, entity_disabling::Disabled, message::MessageWriter, query::Allow,
        },
    };
    use nara_input::{INPUT_PLUGIN_ID, InputFrame, InputSet, InputWindowEvent};
    use nara_render_data::{CanvasGroup2d, ClipMask2d, RenderLayers};
    use nara_render_frame::{PresentedPoint2d, RenderPresentationStamp, WorldPointer};
    use nara_scene::spatial::{ChildOf, Children, GlobalTransform2d, InheritedVisibility};
    use nara_window::{Window, WindowId};

    use nara_render_2d::{
        camera::{CameraLayers2d, parallax::ParallaxScene},
        mesh2d::{Mesh2dAsset, skin::SkinScene},
        sprite::Sprite,
    };

    use super::{
        Pick2dPolicy, PickLocked2d, PickTileLayer2d, Pickable2d, PointerPick2d, PointerPickEvent2d,
        PresentedSpritePicks2d, RayPick2d, RayPickHit2d, hit_order_with_policy,
        mask_contains_point,
        mesh::{self, MeshPickItem},
    };
    use crate::{
        focus::WindowFocus,
        pointer::{PointerKey, PointerRoutes, geometry_retired},
    };

    pub const RAY_PICK_2D_PLUGIN_ID: PluginId = PluginId::new("nara.picking-2d");

    /// Routes unconsumed pointer edges through presented 2D views and emits [`PointerPickEvent2d`]
    /// in [`InputSet::PickWorld`] after UI and cross-dimension topmost-view arbitration.
    #[derive(Clone, Copy, Debug, Default)]
    pub struct RayPick2dPlugin;

    impl Plugin for RayPick2dPlugin {
        fn declaration() -> &'static PluginDeclaration {
            const DECLARATION: PluginDeclaration =
                PluginDeclaration::new(RAY_PICK_2D_PLUGIN_ID, PluginCategory::Input)
                    .with_rollback_compatibility(nara_app::RollbackCompatibility::PresentationOnly)
                    .requires_plugins(&[INPUT_PLUGIN_ID]);
            &DECLARATION
        }

        fn build(&self, app: &mut App) -> Result<(), PluginError> {
            app.init_resource::<PickWindows2d>()?
                .init_resource::<PointerRoutes<RayPickHit2d>>()?
                .init_resource::<PresentedSpritePicks2d>()?
                .add_message::<PointerPickEvent2d>()?
                .add_systems(
                    First,
                    (
                        capture_window_focus
                            .before(FrameIngress)
                            .before(InputSet::ProjectInput),
                        dispatch_2d_picks.in_set(InputSet::PickWorld),
                    ),
                )?
                .add_systems(
                    FrameIntent,
                    (
                        capture_window_focus.before(InputSet::ProjectInput),
                        dispatch_2d_picks.in_set(InputSet::PickWorld),
                    ),
                )?;
            Ok(())
        }
    }

    #[derive(Default, Resource)]
    struct PickWindows2d {
        focus: WindowFocus,
        stale: BTreeMap<WindowId, RenderPresentationStamp>,
    }

    fn capture_window_focus(
        input: Res<InputFrame>,
        windows: Query<(Entity, &Window)>,
        mut state: ResMut<PickWindows2d>,
    ) {
        // Full frames dispatch in First. Exact fixed steps capture and dispatch in FrameIntent.
        if input.is_resolved() {
            return;
        }
        state.focus.capture(&windows);
    }

    type PickableSpriteQuery<'w, 's> = Query<
        'w,
        's,
        (
            Entity,
            &'static Sprite,
            &'static GlobalTransform2d,
            Option<&'static InheritedVisibility>,
            Option<&'static RenderLayers>,
            Has<PickLocked2d>,
        ),
        With<Pickable2d>,
    >;

    type PickableTileLayerQuery<'w, 's> = Query<
        'w,
        's,
        (
            Entity,
            &'static PickTileLayer2d,
            &'static GlobalTransform2d,
            Option<&'static InheritedVisibility>,
            Option<&'static RenderLayers>,
            Has<PickLocked2d>,
        ),
        With<Pickable2d>,
    >;

    type AncestorStateQuery<'w, 's> = Query<
        'w,
        's,
        (
            Option<&'static ClipMask2d>,
            Option<&'static CanvasGroup2d>,
            Option<&'static GlobalTransform2d>,
            Option<&'static Sprite>,
        ),
        Allow<Disabled>,
    >;

    #[derive(SystemParam)]
    struct PickAssets<'w> {
        mesh_assets: Option<Res<'w, Assets<Mesh2dAsset>>>,
        images: Option<Res<'w, Assets<ImageAsset>>>,
        server: Option<Res<'w, AssetServer>>,
        policy: Option<Res<'w, Pick2dPolicy>>,
    }

    #[derive(SystemParam)]
    struct PickHierarchy<'w, 's> {
        parents: Query<'w, 's, &'static ChildOf, Allow<Disabled>>,
        children: Query<'w, 's, &'static Children, Allow<Disabled>>,
        ancestors: AncestorStateQuery<'w, 's>,
    }

    #[derive(SystemParam)]
    struct PickSources<'w, 's> {
        camera_layers: Option<Res<'w, CameraLayers2d>>,
        cameras: Query<'w, 's, &'static RayPick2d>,
        render_layers: Query<'w, 's, &'static RenderLayers>,
        sprites: PickableSpriteQuery<'w, 's>,
        locked: Query<'w, 's, (), (With<PickLocked2d>, Allow<Disabled>)>,
        tile_layers: PickableTileLayerQuery<'w, 's>,
        meshes: Query<'w, 's, (MeshPickItem<'static>, Has<PickLocked2d>), With<Pickable2d>>,
        assets: PickAssets<'w>,
        skin_scene: SkinScene<'w, 's>,
        hierarchy: PickHierarchy<'w, 's>,
        entities: &'w Entities,
        parallax: ParallaxScene<'w, 's>,
        presented: Option<Res<'w, PresentedSpritePicks2d>>,
    }

    fn dispatch_2d_picks(
        input: Res<InputFrame>,
        pointer: WorldPointer<'_, '_>,
        sources: PickSources,
        mut state: ResMut<PickWindows2d>,
        mut routes: ResMut<PointerRoutes<RayPickHit2d>>,
        mut events: MessageWriter<PointerPickEvent2d>,
    ) {
        if input.is_resolved() {
            return;
        }
        state
            .stale
            .retain(|window, stamp| pointer.presentation_stamp(*window) == Some(*stamp));
        routes.prune(
            sources.entities,
            |window, pick| pointer.is_2d_view_presented(window, pick.view),
            &mut events,
        );
        routes.dispatch_edges(
            &input,
            &mut *state,
            |state, window, event| {
                if geometry_retired(event)
                    && let Some(stamp) = pointer.presentation_stamp(window)
                {
                    state.stale.insert(window, stamp);
                }
                if let InputWindowEvent::Focused(value) = event {
                    state.focus.set(window, value);
                }
            },
            |state, _index, key, logical_position| {
                resolve_pointer(&pointer, &sources, state, key, logical_position)
            },
            |camera| {
                sources
                    .cameras
                    .get(camera)
                    .map_or(4.0, |camera| camera.drag_threshold)
            },
            &mut events,
        );
        routes.refresh_hover(
            |key, logical_position| {
                resolve_pointer(&pointer, &sources, &state, key, logical_position)
            },
            &mut events,
        );
    }

    fn resolve_pointer(
        pointer: &WorldPointer<'_, '_>,
        sources: &PickSources<'_, '_>,
        state: &PickWindows2d,
        (window, seat, source): PointerKey,
        logical_position: Vec2,
    ) -> Option<PointerPick2d> {
        if state.stale.contains_key(&window) || !state.focus.is_focused(window) {
            return None;
        }
        let projected = pointer.topmost_point_2d(window, logical_position)?;
        Some(PointerPick2d {
            window,
            camera: projected.camera,
            view: projected.view,
            seat,
            pointer: source,
            logical_position,
            hit: RayPickHit2d {
                entity: sources.pick(projected)?,
                camera: projected.camera,
                view: projected.view,
                screen_position: projected.screen_position,
                world_position: projected.world_position,
            },
        })
    }

    impl PickSources<'_, '_> {
        fn masks_allow(
            &self,
            entity: Entity,
            world_position: Vec2,
            projected: PresentedPoint2d,
            has_parallax: bool,
            max_depth: usize,
        ) -> bool {
            let mut cursor = Some(entity);
            let mut depth = 0;
            while let Some(current) = cursor {
                if let Ok((clip_mask, canvas_group, Some(global), _)) =
                    self.hierarchy.ancestors.get(current)
                {
                    let pose = has_parallax
                        .then(|| self.parallax.placement(current, projected.mapping))
                        .flatten();
                    if let Some(clip) = clip_mask
                        && !mask_contains_point(*clip, global, world_position, pose)
                    {
                        return false;
                    }
                    if let Some(size) = canvas_group.and_then(|group| group.clip_rect) {
                        let clip = ClipMask2d {
                            size,
                            corner_radius: 0.0,
                            inverted: false,
                        };
                        if !mask_contains_point(clip, global, world_position, pose) {
                            return false;
                        }
                    }
                }
                depth += 1;
                if depth > max_depth {
                    break;
                }
                cursor = self
                    .hierarchy
                    .parents
                    .get(current)
                    .ok()
                    .map(ChildOf::parent);
            }
            true
        }

        fn pick(&self, projected: PresentedPoint2d) -> Option<Entity> {
            let policy = self.assets.policy.as_deref().copied().unwrap_or_default();
            if projected.presentation.submission_id.is_some() {
                return self
                    .presented
                    .as_deref()?
                    .pick_filtered(
                        projected.target,
                        projected.presentation,
                        projected.view,
                        nara_render_frame::SpritePickPosition2d::Raster(projected.screen_position),
                        self.entities,
                        |entity| !policy.skip_locked || !self.locked.contains(entity),
                    )
                    .map(|hit| hit.entity);
            }
            let layers = CameraLayers2d::for_view_id(
                self.camera_layers.as_deref(),
                projected.view,
                projected.camera,
                |entity| self.render_layers.get(entity).ok().copied(),
            );
            if !projected.world_position.is_finite() || layers.is_empty() {
                return None;
            }
            let has_parallax = !self.parallax.is_empty();
            let max_depth = self.entities.len() as usize;
            let hierarchy = |entity| {
                hierarchy_order_queries(
                    &self.hierarchy.parents,
                    &self.hierarchy.children,
                    max_depth,
                    entity,
                )
            };
            let images = self.assets.images.as_deref();
            let server = self.assets.server.as_deref();
            let sprite_hits = self.sprites.iter().filter_map(
                |(entity, sprite, global, visibility, sprite_layers, locked)| {
                    if (policy.skip_locked && locked)
                        || visibility.is_some_and(|visibility| !visibility.get())
                        || !layers.intersects(sprite_layers.copied().unwrap_or_default())
                        || (policy.respect_masks
                            && !self.masks_allow(
                                entity,
                                projected.world_position,
                                projected,
                                has_parallax,
                                max_depth,
                            ))
                    {
                        return None;
                    }
                    let pose = has_parallax
                        .then(|| self.parallax.placement(entity, projected.mapping))
                        .flatten();
                    let inherited_parent = (sprite.inherit_sort && sprite.y_sort_anchor.is_none())
                        .then(|| {
                            let parent = self.hierarchy.parents.get(entity).ok()?.parent();
                            let (_, _, Some(parent_global), Some(parent_sprite)) =
                                self.hierarchy.ancestors.get(parent).ok()?
                            else {
                                return None;
                            };
                            let parent_pose = has_parallax
                                .then(|| self.parallax.placement(parent, projected.mapping))
                                .flatten();
                            Some((parent_sprite, parent_global, parent_pose))
                        })
                        .flatten();
                    let order = hit_order_with_policy(
                        sprite,
                        global,
                        projected.world_position,
                        pose,
                        inherited_parent,
                        images,
                        server,
                        policy,
                    )?;
                    Some((entity, order))
                },
            );
            let tile_hits = self.tile_layers.iter().filter_map(
                |(entity, tile_layer, global, visibility, tile_layers, locked)| {
                    if (policy.skip_locked && locked)
                        || visibility.is_some_and(|visibility| !visibility.get())
                        || !layers.intersects(tile_layers.copied().unwrap_or_default())
                        || (policy.respect_masks
                            && !self.masks_allow(
                                entity,
                                projected.world_position,
                                projected,
                                has_parallax,
                                max_depth,
                            ))
                    {
                        return None;
                    }
                    let pose = has_parallax
                        .then(|| self.parallax.placement(entity, projected.mapping))
                        .flatten();
                    let order = tile_layer.hit_order(
                        global,
                        projected.world_position,
                        pose,
                        policy.skip_empty_tiles,
                    )?;
                    Some((entity, order))
                },
            );
            let mesh_hits = self.meshes.iter().filter_map(|(item, locked)| {
                let entity = item.0;
                if (policy.skip_locked && locked)
                    || (policy.respect_masks
                        && !self.masks_allow(
                            entity,
                            projected.world_position,
                            projected,
                            has_parallax,
                            max_depth,
                        ))
                {
                    return None;
                }
                mesh::hit_order(
                    self.assets.mesh_assets.as_deref()?,
                    item,
                    projected.world_position,
                    layers,
                    |entity| {
                        self.parallax
                            .placement(entity, projected.mapping)
                            .map(|pose| pose.presented)
                    },
                    |entity, host, mesh| self.skin_scene.palette(entity, host, mesh).ok(),
                )
            });
            sprite_hits
                .chain(tile_hits)
                .chain(mesh_hits)
                .max_by(|(left, left_order), (right, right_order)| {
                    left_order.compare(right_order).then_with(|| {
                        hierarchy(*left)
                            .cmp(&hierarchy(*right))
                            .then_with(|| left.index_u32().cmp(&right.index_u32()))
                    })
                })
                .map(|(entity, _)| entity)
        }
    }

    fn hierarchy_order_queries(
        parents: &Query<&ChildOf, Allow<Disabled>>,
        children: &Query<&Children, Allow<Disabled>>,
        max_depth: usize,
        mut entity: Entity,
    ) -> (u32, Vec<usize>) {
        let initial = entity.index_u32();
        let mut path = Vec::new();
        while let Ok(parent) = parents.get(entity).map(ChildOf::parent) {
            let Some(index) = children
                .get(parent)
                .ok()
                .and_then(|kids| kids.iter().position(|child| *child == entity))
            else {
                break;
            };
            path.push(index);
            entity = parent;
            if path.len() >= max_depth {
                return (initial, Vec::new());
            }
        }
        path.reverse();
        (entity.index_u32(), path)
    }
}

pub use plugin::{RAY_PICK_2D_PLUGIN_ID, RayPick2dPlugin};

#[cfg(test)]
#[path = "../tests/unit/picking2d/tests.rs"]
mod tests;

/// Returns the topmost visible [`Pickable2d`] sprite, mesh, or tile layer containing a world point.
/// Use after spatial propagation to query the completed transforms and inherited visibility.
#[must_use]
pub fn pick_2d(world: &World, world_position: Vec2, layers: RenderLayers) -> Option<Entity> {
    let policy = world
        .get_resource::<Pick2dPolicy>()
        .copied()
        .unwrap_or_default();
    pick_with_translation(world, world_position, layers, |_| None, policy)
}

/// Returns the topmost visible [`Pickable2d`] sprite, mesh, or tile layer under an explicit
/// [`Pick2dPolicy`].
#[must_use]
pub fn pick_2d_with_policy(
    world: &World,
    world_position: Vec2,
    layers: RenderLayers,
    policy: Pick2dPolicy,
) -> Option<Entity> {
    pick_with_translation(world, world_position, layers, |_| None, policy)
}

pub(crate) fn entity_passes_policy(
    world: &World,
    entity: Entity,
    world_position: Vec2,
    placement: impl Fn(Entity) -> Option<parallax::ParallaxPlacement>,
    policy: Pick2dPolicy,
) -> bool {
    if policy.skip_locked && world.get::<PickLocked2d>(entity).is_some() {
        return false;
    }
    if !policy.respect_masks {
        return true;
    }
    let max_depth = world.entities().len() as usize;
    let mut cursor = Some(entity);
    let mut depth = 0;
    while let Some(current) = cursor {
        if let Some(global) = world.get::<GlobalTransform2d>(current) {
            let pose = placement(current);
            if let Some(&clip) = world.get::<ClipMask2d>(current)
                && !mask_contains_point(clip, global, world_position, pose)
            {
                return false;
            }
            if let Some(size) = world
                .get::<CanvasGroup2d>(current)
                .and_then(|group| group.clip_rect)
            {
                let clip = ClipMask2d {
                    size,
                    corner_radius: 0.0,
                    inverted: false,
                };
                if !mask_contains_point(clip, global, world_position, pose) {
                    return false;
                }
            }
        }
        depth += 1;
        if depth > max_depth {
            break;
        }
        cursor = world.get::<ChildOf>(current).map(ChildOf::parent);
    }
    true
}

fn pick_with_translation(
    world: &World,
    world_position: Vec2,
    layers: RenderLayers,
    placement: impl Fn(Entity) -> Option<parallax::ParallaxPlacement>,
    policy: Pick2dPolicy,
) -> Option<Entity> {
    if !world_position.is_finite() || layers.is_empty() {
        return None;
    }
    let compare = |(left, left_order): &(Entity, PainterOrder),
                   (right, right_order): &(Entity, PainterOrder)| {
        left_order.compare(right_order).then_with(|| {
            hierarchy_order(world, *left)
                .cmp(&hierarchy_order(world, *right))
                .then_with(|| left.index_u32().cmp(&right.index_u32()))
        })
    };
    let images = world.get_resource::<Assets<ImageAsset>>();
    let server = world.get_resource::<AssetServer>();
    let sprite = world
        .try_query_filtered::<(
            Entity,
            &Sprite,
            &GlobalTransform2d,
            Option<&InheritedVisibility>,
        ), With<Pickable2d>>()
        .and_then(|mut sprites| {
            sprites
                .iter(world)
                .filter_map(|(entity, sprite, global, visibility)| {
                    if visibility.is_some_and(|visibility| !visibility.get())
                        || !layers.intersects(
                            world
                                .get::<RenderLayers>(entity)
                                .copied()
                                .unwrap_or_default(),
                        )
                        || !entity_passes_policy(world, entity, world_position, &placement, policy)
                    {
                        return None;
                    }
                    let inherited_parent = (sprite.inherit_sort && sprite.y_sort_anchor.is_none())
                        .then(|| {
                            let parent = world.get::<ChildOf>(entity)?.parent();
                            let parent_sprite = world.get::<Sprite>(parent)?;
                            let parent_global = world.get::<GlobalTransform2d>(parent)?;
                            Some((parent_sprite, parent_global, placement(parent)))
                        })
                        .flatten();
                    let order = hit_order_with_policy(
                        sprite,
                        global,
                        world_position,
                        placement(entity),
                        inherited_parent,
                        images,
                        server,
                        policy,
                    )?;
                    Some((entity, order))
                })
                .max_by(compare)
        });
    let tile_layer = world
        .try_query_filtered::<(
            Entity,
            &PickTileLayer2d,
            &GlobalTransform2d,
            Option<&InheritedVisibility>,
        ), With<Pickable2d>>()
        .and_then(|mut tile_layers| {
            tile_layers
                .iter(world)
                .filter_map(|(entity, tile_layer, global, visibility)| {
                    if visibility.is_some_and(|visibility| !visibility.get())
                        || !layers.intersects(
                            world
                                .get::<RenderLayers>(entity)
                                .copied()
                                .unwrap_or_default(),
                        )
                        || !entity_passes_policy(world, entity, world_position, &placement, policy)
                    {
                        return None;
                    }
                    let order = tile_layer.hit_order(
                        global,
                        world_position,
                        placement(entity),
                        policy.skip_empty_tiles,
                    )?;
                    Some((entity, order))
                })
                .max_by(compare)
        });
    let mesh = mesh::pick_mesh(
        world,
        world_position,
        layers,
        |entity| placement(entity).map(|pose| pose.presented),
        |entity| entity_passes_policy(world, entity, world_position, &placement, policy),
    );
    sprite
        .into_iter()
        .chain(tile_layer)
        .chain(mesh)
        .max_by(compare)
        .map(|(entity, _)| entity)
}

#[allow(clippy::too_many_arguments)]
fn hit_order_with_policy(
    sprite: &Sprite,
    global: &GlobalTransform2d,
    world_position: Vec2,
    placement: Option<parallax::ParallaxPlacement>,
    inherited_parent: Option<(
        &Sprite,
        &GlobalTransform2d,
        Option<parallax::ParallaxPlacement>,
    )>,
    images: Option<&Assets<ImageAsset>>,
    server: Option<&AssetServer>,
    policy: Pick2dPolicy,
) -> Option<PainterOrder> {
    let affine = global.affine();
    let determinant = affine.matrix2.determinant();
    let half_size = sprite.visible_size().abs() * 0.5;
    if !half_size.is_finite()
        || half_size.min_element() <= 0.0
        || !determinant.is_finite()
        || determinant == 0.0
        || !global.z().is_finite()
    {
        return None;
    }
    let origin = placement.map_or(affine.translation, |pose| pose.presented);
    let relative = (affine.matrix2.as_dmat2().inverse()
        * (world_position.as_dvec2() - origin.as_dvec2()))
    .as_vec2()
        - sprite.local_center();
    if !relative.is_finite() || !relative.abs().cmple(half_size).all() {
        return None;
    }
    if let Some(threshold) = policy.alpha_threshold
        && !sprite_alpha_passes(sprite, relative, half_size, threshold, images, server)
    {
        return None;
    }
    if let Some((parent_sprite, parent_global, parent_pose)) = inherited_parent
        && parent_sprite.sort_key == sprite.sort_key
    {
        let parent_affine = parent_global.affine();
        let parent_origin = parent_pose.map_or(parent_affine.translation, |pose| pose.presented);
        return Some(PainterOrder {
            layer: parent_sprite.layer,
            z: parent_global.z(),
            sort_key: sprite.sort_key,
            sort_y: parent_sprite.y_sort_anchor.map_or(0.0, |anchor| {
                (parent_affine.matrix2 * anchor).y + parent_origin.y
            }),
        });
    }
    Some(PainterOrder {
        layer: sprite.layer,
        z: global.z(),
        sort_key: sprite.sort_key,
        sort_y: sprite
            .y_sort_anchor
            .map_or(0.0, |anchor| (affine.matrix2 * anchor).y + origin.y),
    })
}

fn sprite_alpha_passes(
    sprite: &Sprite,
    relative: Vec2,
    half_size: Vec2,
    threshold: f32,
    images: Option<&Assets<ImageAsset>>,
    server: Option<&AssetServer>,
) -> bool {
    if !threshold.is_finite() || threshold <= 0.0 {
        return true;
    }
    let Some(TextureRef::Image(slot)) = sprite.material.texture.as_ref() else {
        return true;
    };
    let image = match slot {
        AssetSlot::Inline(image) => Some(image.as_ref()),
        AssetSlot::Handle(handle) => images.and_then(|assets| assets.get(*handle)),
        AssetSlot::Product(product) => server
            .and_then(|server| server.get_product_handle::<ImageAsset>(*product))
            .and_then(|handle| images?.get(handle)),
    };
    let Some(image) = image else {
        return true;
    };
    if image.format() != ImageFormat::Rgba8 {
        return true;
    }
    let extent = image.extent();
    if extent.width == 0 || extent.height == 0 {
        return true;
    }
    let pixels = image.pixels();
    let expected = (extent.width as usize)
        .checked_mul(extent.height as usize)
        .and_then(|count| count.checked_mul(4));
    if expected.is_none_or(|len| pixels.len() < len) {
        return true;
    }
    let local = Vec2::new(relative.x, -relative.y) / half_size * sprite.visible_size().signum();
    let uv = sprite
        .texture_uv_at(local, extent)
        .clamp(Vec2::ZERO, Vec2::ONE);
    let [u, v] = uv.to_array();
    let px =
        ((u * extent.width as f32).floor() as i64).clamp(0, i64::from(extent.width) - 1) as usize;
    let py =
        ((v * extent.height as f32).floor() as i64).clamp(0, i64::from(extent.height) - 1) as usize;
    let texel_alpha = f32::from(pixels[(py * extent.width as usize + px) * 4 + 3]) / 255.0;
    let effective_alpha = texel_alpha * sprite.material.tint.a.clamp(0.0, 1.0);
    effective_alpha >= threshold
}

fn mask_contains_point(
    clip: ClipMask2d,
    global: &GlobalTransform2d,
    world_position: Vec2,
    placement: Option<parallax::ParallaxPlacement>,
) -> bool {
    let affine = global.affine();
    let half = clip.size.as_dvec2() * 0.5;
    let basis = affine.matrix2.as_dmat2();
    let determinant = basis.determinant();
    if !half.is_finite()
        || half.min_element() <= 0.0
        || !determinant.is_finite()
        || determinant == 0.0
    {
        return clip.inverted;
    }
    let origin = placement.map_or(affine.translation, |pose| pose.presented);
    let local = basis.inverse() * (world_position.as_dvec2() - origin.as_dvec2());
    if !local.is_finite() {
        return clip.inverted;
    }
    let radius = if clip.corner_radius.is_finite() {
        f64::from(clip.corner_radius).clamp(0.0, half.min_element())
    } else {
        0.0
    };
    let inner = half - Vec2::ONE.as_dvec2() * radius;
    let q = local.abs() - inner;
    let distance = q.max(Vec2::ZERO.as_dvec2()).length() + q.max_element().min(0.0) - radius;
    (distance <= 0.0) != clip.inverted
}

pub(crate) fn hierarchy_order(world: &World, entity: Entity) -> (u32, Vec<usize>) {
    let mut path = Vec::new();
    let root = painter_hierarchy_root(world, entity, &mut path);
    (root, path)
}
