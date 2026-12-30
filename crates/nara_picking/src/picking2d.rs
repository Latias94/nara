//! Geometry-based picking for sprites and meshes using their painter order.

use nara_asset::{
    AssetServer, AssetSlot, Assets, TextureRef,
    image::{ImageAsset, ImageFormat, f16_to_f32},
};
use nara_core::{Affine2, Vec2};
use nara_ecs::{Component, Entity, Resource, With, World};
use nara_render_data::{CanvasGroup2d, ClipMask2d, RenderLayers};
use nara_render_frame::{ExtractedView, RenderViewId};
use nara_scene::spatial::{
    ChildOf, GlobalRenderOrder2d, GlobalTransform, InheritedVisibility, RenderOrder2d,
    effective_sub_order_2d,
};

use nara_render_2d::{
    camera::parallax,
    sprite::{PainterHierarchyIndex, PainterOrder, Sprite},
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
        global: &GlobalTransform,
        world_position: Vec2,
        placement: Option<parallax::ParallaxPlacement>,
        skip_empty_tiles: bool,
        (order, shift_y): (GlobalRenderOrder2d, f64),
    ) -> Option<PainterOrder> {
        let affine = placed_affine(projected_affine(global)?, placement);
        if !self.tile_size.is_finite()
            || self.tile_size.min_element() <= 0.0
            || self.width == 0
            || self.height == 0
        {
            return None;
        }
        let local = affine.matrix2.as_dmat2().inverse()
            * (world_position.as_dvec2() - affine.translation.as_dvec2());
        if !local.is_finite() {
            return None;
        }
        let cx = ((local.x / f64::from(self.tile_size.x)).floor() as i64)
            .saturating_sub(i64::from(self.origin_x));
        let cy = ((local.y / f64::from(self.tile_size.y)).floor() as i64)
            .saturating_sub(i64::from(self.origin_y));
        if !(0..i64::from(self.width)).contains(&cx) || !(0..i64::from(self.height)).contains(&cy) {
            return None;
        }
        if skip_empty_tiles {
            let index = (cy as usize)
                .checked_mul(self.width as usize)?
                .checked_add(cx as usize)?;
            if self.cells.get(index).copied().unwrap_or(0) == 0 {
                return None;
            }
        }
        let anchor = self.y_sort_anchor.map(|anchor| {
            let cell_center = Vec2::new(
                (self.origin_x as f32 + cx as f32 + 0.5) * self.tile_size.x,
                (self.origin_y as f32 + cy as f32 + 0.5) * self.tile_size.y,
            );
            cell_center + anchor
        });
        resolve_order(
            PainterOrder {
                layer: self.layer,
                sort_key: self.sort_key,
                ..Default::default()
            },
            order,
            affine,
            anchor,
            shift_y,
        )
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
        let layers = RenderLayers::from(view.view_layers);
        let parallax = parallax::enabled(world, view);
        let entity = pick_with_translation(
            world,
            world_position,
            layers,
            |entity| {
                parallax
                    .then(|| parallax::world_placement(world, entity, mapping))
                    .flatten()
            },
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

    /// Check the capture epoch of an externally retained packet before picking its frozen geometry.
    pub fn try_pick_presented_pointer(
        world: &World,
        target: nara_render_frame::RenderTarget,
        stamp: nara_render_frame::RenderPresentationStamp,
        view: RenderViewId,
        screen_position: Vec2,
        epoch: u64,
    ) -> Result<Option<RayPickHit2d>, crate::PickUnavailable> {
        world
            .get_resource::<crate::OriginHistory>()
            .ok_or(crate::PickUnavailable::MissingPresentation)?
            .require_epoch(epoch)?;
        Ok(Self::pick_presented_pointer(
            world,
            target,
            stamp,
            view,
            screen_position,
        ))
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
        App,
        CoreStage::{Extract, First},
        FrameIngress, FrameIntent, Plugin, PluginCategory, PluginDeclaration, PluginError,
        PluginId, RealTime,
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
    use nara_render_frame::{
        PresentedPoint2d, RenderPresentationStamp, RenderViewId, ViewMapping2d, WorldPointer,
        view::{AdditionalViews, RenderExtractSet, ViewDimension},
    };
    use nara_scene::{
        WorldOriginOffset3d, WorldOriginRebase, WorldOriginRebaseEvent, WorldOriginRebasePoses3d,
        spatial::{
            ChildOf, Children, GlobalRenderOrder2d, GlobalTransform, InheritedVisibility,
            OriginRebaseHandlerSet, RenderOrder2d, SpatialExtractSet,
        },
    };
    use nara_window::{Window, WindowId};

    use nara_render_2d::{
        camera::parallax::ParallaxScene,
        mesh2d::{Mesh2dAsset, skin::SkinScene},
        sprite::Sprite,
    };

    use super::{
        Pick2dPolicy, PickLocked2d, PickTileLayer2d, Pickable2d, PointerPick2d, PointerPickEvent2d,
        PresentedSpritePicks2d, RayPick2d, RayPickHit2d, finite_xy_affine, mask_contains_point,
        mesh::{self, MeshPickItem},
        placed_affine, projected_affine, sprite_contains_point, sprite_order,
    };
    use crate::{
        focus::WindowFocus,
        origin::{self, CaptureRebase, OriginDomains, OriginHistory, PresentationShift, subtract},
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
            origin::install(app)?;
            app.init_resource::<PickWindows2d>()?
                .init_resource::<PointerRoutes<RayPickHit2d>>()?
                .init_resource::<PresentedSpritePicks2d>()?
                .add_message::<PointerPickEvent2d>()?
                .add_systems(
                    WorldOriginRebase,
                    rebase_pointer_routes
                        .after(CaptureRebase)
                        .in_set(OriginRebaseHandlerSet::Picking)
                        .in_set(crate::PickRebase2d),
                )?
                .configure_sets(
                    Extract,
                    RenderExtractSet::Views.in_set(SpatialExtractSet::MergeViews),
                )?
                .add_systems(
                    Extract,
                    (capture_parallax, publish_pick_origin)
                        .chain()
                        .after(SpatialExtractSet::FlatViews)
                        .before(SpatialExtractSet::MergeViews)
                        .in_set(RenderExtractSet::AdditionalViews),
                )?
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
        captured: BTreeMap<u64, PickOrigin>,
        // CPU-only packets have no submitted geometry. Keep policy changes until
        // the displayed windows have advanced past the corresponding extraction.
        without_parallax: BTreeMap<u64, Vec<RenderViewId>>,
    }

    #[derive(Clone, Copy, PartialEq)]
    struct PickOrigin {
        offset: [f64; 3],
        cursor: u64,
    }

    fn capture_parallax(
        prepared: Option<Res<nara_render_2d::PreparedFlatViews>>,
        pointer: WorldPointer,
        windows: Query<&Window>,
        now: Res<RealTime>,
        mut state: ResMut<PickWindows2d>,
    ) {
        if let Some(prepared) = prepared {
            let fixed = prepared.views_without_parallax();
            let previous = state
                .without_parallax
                .last_key_value()
                .map_or(&[][..], |(_, ids)| ids.as_slice());
            if fixed != previous {
                state.without_parallax.insert(now.frame, fixed.to_vec());
            }
            if state.without_parallax.len() > 1 {
                let oldest = windows
                    .iter()
                    .filter_map(|window| pointer.presentation_stamp(window.id))
                    .filter(|stamp| stamp.submission_id.is_none())
                    .map(|stamp| stamp.frame_index)
                    .min()
                    .unwrap_or(now.frame);
                if let Some((&keep, _)) = state.without_parallax.range(..=oldest).next_back() {
                    state.without_parallax.retain(|&frame, _| frame >= keep);
                }
            }
        }
    }

    fn publish_pick_origin(
        views: Option<ResMut<AdditionalViews>>,
        origin: Option<Res<WorldOriginOffset3d>>,
        history: Res<OriginHistory>,
        now: Res<RealTime>,
        mut state: ResMut<PickWindows2d>,
    ) {
        if let (Some(mut views), Some(origin)) = (views, origin)
            && views
                .views(ViewDimension::TwoD)
                .is_some_and(|views| !views.is_empty())
        {
            views.set_world_origin_offset(origin.accumulated_offset);
            let sample = PickOrigin {
                offset: origin.accumulated_offset,
                cursor: history.cursor(),
            };
            // Store one entry per origin epoch. A packet may be presented after a rebase
            // that ran before the host had published any views for that window.
            if state
                .captured
                .last_key_value()
                .is_none_or(|(_, previous)| *previous != sample)
            {
                state.captured.insert(now.frame, sample);
            }
        }
    }

    fn rebase_pointer_routes(
        event: Res<WorldOriginRebaseEvent>,
        poses: Res<WorldOriginRebasePoses3d>,
        mut state: ResMut<PickWindows2d>,
        mut routes: ResMut<PointerRoutes<RayPickHit2d>>,
        history: Res<OriginHistory>,
    ) {
        routes.for_each_pick_mut(|pick| {
            pick.hit.world_position = poses
                .translate_position(
                    pick.hit.entity,
                    pick.hit.world_position.extend(0.0),
                    -event.delta,
                )
                .truncate();
        });
        state
            .captured
            .retain(|_, sample| history.is_live(sample.cursor));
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
            &'static GlobalTransform,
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
            &'static GlobalTransform,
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
            Option<&'static GlobalTransform>,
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
        orders: Query<'w, 's, &'static GlobalRenderOrder2d, (With<RenderOrder2d>, Allow<Disabled>)>,
    }

    impl PickHierarchy<'_, '_> {
        fn scene_order(&self, entity: Entity, max_depth: usize) -> GlobalRenderOrder2d {
            if self.orders.is_empty() {
                return GlobalRenderOrder2d::default();
            }
            let mut current = entity;
            for _ in 0..max_depth {
                if let Ok(&order) = self.orders.get(current) {
                    return if current == entity {
                        order
                    } else {
                        GlobalRenderOrder2d {
                            sub_order: order.sub_order,
                            ..Default::default()
                        }
                    };
                }
                let Ok(parent) = self.parents.get(current) else {
                    break;
                };
                current = parent.parent();
            }
            Default::default()
        }
    }

    #[derive(SystemParam)]
    struct PickSources<'w, 's> {
        cameras: Query<
            'w,
            's,
            (
                &'static RayPick2d,
                Option<&'static nara_render_data::Camera>,
            ),
        >,
        sprites: PickableSpriteQuery<'w, 's>,
        sprite_parents: Query<'w, 's, (&'static Sprite, &'static GlobalTransform)>,
        locked: Query<'w, 's, (), (With<PickLocked2d>, Allow<Disabled>)>,
        tile_layers: PickableTileLayerQuery<'w, 's>,
        meshes: Query<'w, 's, (MeshPickItem<'static>, Has<PickLocked2d>), With<Pickable2d>>,
        assets: PickAssets<'w>,
        skin_scene: SkinScene<'w, 's>,
        hierarchy: PickHierarchy<'w, 's>,
        entities: &'w Entities,
        parallax: ParallaxScene<'w, 's>,
        presented: Option<Res<'w, PresentedSpritePicks2d>>,
        origins: OriginDomains<'w, 's>,
        history: Res<'w, OriginHistory>,
        world_origin: Option<Res<'w, WorldOriginOffset3d>>,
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
                match event {
                    InputWindowEvent::Focused(value) => state.focus.set(window, value),
                    InputWindowEvent::ApplicationSuspended => state.focus.suspend(),
                    _ => {}
                }
            },
            |state, _index, key, logical_position| {
                resolve_pointer(&pointer, &sources, state, key, logical_position)
            },
            |camera| {
                sources
                    .cameras
                    .get(camera)
                    .ok()
                    .filter(|(_, camera)| camera.is_none_or(|c| c.flat().is_some()))
                    .map_or(4.0, |(pick, _)| pick.drag_threshold)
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
        let captured = state
            .captured
            .range(..=projected.frame_index)
            .next_back()
            .map(|(_, sample)| *sample);
        let retained = sources
            .history
            .window_origin(window, projected.presentation)
            .map(|(cursor, offset)| PickOrigin { cursor, offset });
        let shift = captured
            .or(retained)
            .map_or_else(
                || Ok(PresentationShift::default()),
                |origin| {
                    let current = sources
                        .world_origin
                        .as_ref()
                        .map_or([0.0; 3], |offset| offset.accumulated_offset);
                    sources
                        .history
                        .since(origin.cursor, subtract(origin.offset, current))
                },
            )
            .ok()?;
        Some(PointerPick2d {
            window,
            camera: projected.camera,
            view: projected.view,
            seat,
            pointer: source,
            logical_position,
            hit: sources.pick(
                projected,
                shift,
                state
                    .without_parallax
                    .range(..=projected.frame_index)
                    .next_back()
                    .is_none_or(|(_, fixed)| !fixed.contains(&projected.view)),
            )?,
        })
    }

    impl PickSources<'_, '_> {
        fn masks_allow(
            &self,
            entity: Entity,
            projection_for: &impl Fn(Entity) -> Option<PresentedPoint2d>,
            has_parallax: bool,
            max_depth: usize,
        ) -> bool {
            let mut cursor = Some(entity);
            let mut depth = 0;
            while let Some(current) = cursor {
                if let Ok((clip_mask, canvas_group, Some(global))) =
                    self.hierarchy.ancestors.get(current)
                    && (clip_mask.is_some()
                        || canvas_group.is_some_and(|group| group.clip_rect.is_some()))
                {
                    let Some(projected) = projection_for(current) else {
                        return false;
                    };
                    let pose = has_parallax
                        .then(|| self.parallax.placement(current, projected.mapping))
                        .flatten();
                    if let Some(clip) = clip_mask
                        && !mask_contains_point(*clip, global, projected.world_position, pose)
                    {
                        return false;
                    }
                    if let Some(size) = canvas_group.and_then(|group| group.clip_rect) {
                        let clip = ClipMask2d {
                            size,
                            corner_radius: 0.0,
                            inverted: false,
                        };
                        if !mask_contains_point(clip, global, projected.world_position, pose) {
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

        fn pick(
            &self,
            projected: PresentedPoint2d,
            shift: PresentationShift,
            parallax_enabled: bool,
        ) -> Option<RayPickHit2d> {
            let policy = self.assets.policy.as_deref().copied().unwrap_or_default();
            let displacement = |entity| shift.for_entity(entity, &self.origins);
            let shift_point = |point: Vec2, shift: [f64; 3]| {
                Vec2::new(
                    (f64::from(point.x) + shift[0]) as f32,
                    (f64::from(point.y) + shift[1]) as f32,
                )
            };
            if projected.presentation.submission_id.is_some() {
                let mut hit = self.presented.as_deref()?.pick_filtered(
                    projected.target,
                    projected.presentation,
                    projected.view,
                    nara_render_frame::SpritePickPosition2d::Raster(projected.screen_position),
                    self.entities,
                    |entity| !policy.skip_locked || !self.locked.contains(entity),
                )?;
                hit.world_position = shift_point(hit.world_position, displacement(hit.entity));
                return hit.world_position.is_finite().then_some(hit);
            }
            let layers = RenderLayers::from(projected.view_layers);
            if !projected.world_position.is_finite() || layers.is_empty() {
                return None;
            }
            let has_parallax = parallax_enabled && !self.parallax.is_empty();
            let projection_for = |entity| {
                let shift = displacement(entity);
                if shift[0] == 0.0 && shift[1] == 0.0 {
                    return Some(projected);
                }
                let mut matrix = projected.mapping.clip_to_world_matrix();
                matrix.z_axis = shift_point(matrix.z_axis.truncate(), shift).extend(1.0);
                Some(PresentedPoint2d {
                    world_position: shift_point(projected.world_position, shift),
                    mapping: ViewMapping2d::from_orthographic_half_extents(matrix, Vec2::ONE)?,
                    ..projected
                })
            };
            let max_depth = self.entities.len() as usize;
            let mut index = super::PainterHierarchyIndex::default();
            let mut hierarchy = |entity| {
                let mut path = Vec::new();
                let root = index.root_with(
                    entity,
                    &mut path,
                    max_depth,
                    |child| self.hierarchy.parents.get(child).ok().map(ChildOf::parent),
                    |parent| self.hierarchy.children.get(parent).ok(),
                );
                (root, path)
            };
            let images = self.assets.images.as_deref();
            let server = self.assets.server.as_deref();
            let sprite_hits = self.sprites.iter().filter_map(
                |(entity, sprite, global, visibility, sprite_layers, locked)| {
                    let projected = projection_for(entity)?;
                    if (policy.skip_locked && locked)
                        || visibility.is_some_and(|visibility| !visibility.get())
                        || !layers.intersects(sprite_layers.copied().unwrap_or_default())
                        || (policy.respect_masks
                            && !self.masks_allow(entity, &projection_for, has_parallax, max_depth))
                    {
                        return None;
                    }
                    let pose = has_parallax
                        .then(|| self.parallax.placement(entity, projected.mapping))
                        .flatten();
                    let affine = placed_affine(projected_affine(global)?, pose);
                    if !sprite_contains_point(
                        sprite,
                        affine,
                        projected.world_position,
                        images,
                        server,
                        policy,
                    ) {
                        return None;
                    }
                    let order = sprite_order(
                        entity,
                        sprite,
                        affine,
                        self.hierarchy.scene_order(entity, max_depth),
                        max_depth,
                        |source| -displacement(source)[1],
                        |child| {
                            let parent = self.hierarchy.parents.get(child).ok()?.parent();
                            let (sprite, global) = self.sprite_parents.get(parent).ok()?;
                            let pose = has_parallax
                                .then(|| {
                                    self.parallax
                                        .placement(parent, projection_for(parent)?.mapping)
                                })
                                .flatten();
                            let affine = placed_affine(finite_xy_affine(global)?, pose);
                            Some((
                                parent,
                                sprite,
                                affine,
                                self.hierarchy.scene_order(parent, max_depth),
                            ))
                        },
                    )?;
                    Some((entity, order))
                },
            );
            let tile_hits = self.tile_layers.iter().filter_map(
                |(entity, tile_layer, global, visibility, tile_layers, locked)| {
                    let projected = projection_for(entity)?;
                    if (policy.skip_locked && locked)
                        || visibility.is_some_and(|visibility| !visibility.get())
                        || !layers.intersects(tile_layers.copied().unwrap_or_default())
                        || (policy.respect_masks
                            && !self.masks_allow(entity, &projection_for, has_parallax, max_depth))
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
                        (
                            self.hierarchy.scene_order(entity, max_depth),
                            -displacement(entity)[1],
                        ),
                    )?;
                    Some((entity, order))
                },
            );
            let mesh_hits = self.meshes.iter().filter_map(|(item, locked)| {
                let entity = item.0;
                let projected = projection_for(entity)?;
                if (policy.skip_locked && locked)
                    || (policy.respect_masks
                        && !self.masks_allow(entity, &projection_for, has_parallax, max_depth))
                {
                    return None;
                }
                mesh::hit_order(
                    self.assets.mesh_assets.as_deref()?,
                    item,
                    projected.world_position,
                    layers,
                    (
                        self.hierarchy.scene_order(entity, max_depth),
                        -displacement(entity)[1],
                    ),
                    |entity| {
                        has_parallax
                            .then(|| self.parallax.placement(entity, projected.mapping))
                            .flatten()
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
                .and_then(|(entity, _)| {
                    Some(RayPickHit2d {
                        entity,
                        camera: projected.camera,
                        view: projected.view,
                        screen_position: projected.screen_position,
                        world_position: projection_for(entity)?.world_position,
                    })
                })
        }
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
        if let Some(global) = world.get::<GlobalTransform>(current) {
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
    let mut index = PainterHierarchyIndex::default();
    let mut compare = |(left, left_order): &(Entity, PainterOrder),
                       (right, right_order): &(Entity, PainterOrder)| {
        left_order.compare(right_order).then_with(|| {
            hierarchy_order(&mut index, world, *left)
                .cmp(&hierarchy_order(&mut index, world, *right))
                .then_with(|| left.index_u32().cmp(&right.index_u32()))
        })
    };
    let images = world.get_resource::<Assets<ImageAsset>>();
    let server = world.get_resource::<AssetServer>();
    let mut sprite_sources = world.try_query::<(&Sprite, &GlobalTransform)>();
    let sprite = world
        .try_query_filtered::<(
            Entity,
            &Sprite,
            &GlobalTransform,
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
                    let affine = placed_affine(projected_affine(global)?, placement(entity));
                    if !sprite_contains_point(
                        sprite,
                        affine,
                        world_position,
                        images,
                        server,
                        policy,
                    ) {
                        return None;
                    }
                    let order = sprite_order(
                        entity,
                        sprite,
                        affine,
                        scene_order(world, entity),
                        world.entities().len() as usize,
                        |_| 0.0,
                        |child| {
                            let parent = world.get::<ChildOf>(child)?.parent();
                            let (sprite, global) =
                                sprite_sources.as_mut()?.get(world, parent).ok()?;
                            let affine =
                                placed_affine(finite_xy_affine(global)?, placement(parent));
                            Some((parent, sprite, affine, scene_order(world, parent)))
                        },
                    )?;
                    Some((entity, order))
                })
                .max_by(&mut compare)
        });
    let tile_layer = world
        .try_query_filtered::<(
            Entity,
            &PickTileLayer2d,
            &GlobalTransform,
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
                        (scene_order(world, entity), 0.0),
                    )?;
                    Some((entity, order))
                })
                .max_by(&mut compare)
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
        .max_by(&mut compare)
        .map(|(entity, _)| entity)
}

fn finite_xy_affine(global: &GlobalTransform) -> Option<Affine2> {
    let (origin, x, y, _) = global.affine_2d_axes();
    (origin.is_finite() && x.is_finite() && y.is_finite()).then(|| Affine2::from_cols(x, y, origin))
}

fn projected_affine(global: &GlobalTransform) -> Option<Affine2> {
    let affine = finite_xy_affine(global)?;
    let basis = affine.matrix2.as_dmat2();
    (basis.determinant() != 0.0).then_some(affine)
}

fn placed_affine(mut affine: Affine2, placement: Option<parallax::ParallaxPlacement>) -> Affine2 {
    if let Some(pose) = placement {
        affine.translation = pose.presented;
    }
    affine
}

fn scene_order(world: &World, entity: Entity) -> GlobalRenderOrder2d {
    world
        .get::<RenderOrder2d>(entity)
        .and_then(|_| world.get::<GlobalRenderOrder2d>(entity))
        .copied()
        .unwrap_or_else(|| GlobalRenderOrder2d {
            sub_order: effective_sub_order_2d(world, entity),
            ..Default::default()
        })
}

fn resolve_order(
    mut painter: PainterOrder,
    scene: GlobalRenderOrder2d,
    affine: Affine2,
    local_anchor: Option<Vec2>,
    shift_y: f64,
) -> Option<PainterOrder> {
    painter.layer = painter.layer.saturating_add(scene.layer);
    painter.z = (scene.sub_order + painter.z) + 0.0;
    painter.sort_key = scene.sort_group.unwrap_or(painter.sort_key);
    painter.sort_y = scene
        .y_sort_offset
        .map(|offset| affine.matrix2.y_axis.y * offset)
        .or_else(|| local_anchor.map(|anchor| affine.transform_vector2(anchor).y))
        .map_or(0.0, |offset| {
            ((f64::from(affine.translation.y) + shift_y) as f32) + offset
        })
        + 0.0;
    (painter.z.is_finite() && painter.sort_y.is_finite()).then_some(painter)
}

fn sprite_order<'a>(
    mut entity: Entity,
    mut sprite: &'a Sprite,
    affine: Affine2,
    mut scene: GlobalRenderOrder2d,
    max_depth: usize,
    shift_y: impl Fn(Entity) -> f64,
    mut parent: impl FnMut(Entity) -> Option<(Entity, &'a Sprite, Affine2, GlobalRenderOrder2d)>,
) -> Option<PainterOrder> {
    let order = |entity, sprite: &Sprite, affine, scene| {
        resolve_order(
            PainterOrder {
                layer: sprite.layer,
                sort_key: sprite.sort_key,
                ..Default::default()
            },
            scene,
            affine,
            sprite.y_sort_anchor,
            shift_y(entity),
        )
    };
    let mut painter = order(entity, sprite, affine, scene)?;
    for _ in 0..max_depth {
        if !sprite.inherit_sort
            || sprite.layer != 0
            || scene.layer != 0
            || scene.sort_group.is_some()
            || scene.y_sort_offset.is_some()
            || sprite.y_sort_anchor.is_some()
        {
            break;
        }
        let Some((parent_entity, parent_sprite, parent_affine, parent_scene)) = parent(entity)
        else {
            break;
        };
        let Some(parent_order) = order(parent_entity, parent_sprite, parent_affine, parent_scene)
        else {
            break;
        };
        if sprite.sort_key != 0 && sprite.sort_key != parent_order.sort_key {
            break;
        }
        painter = PainterOrder {
            z: painter.z,
            ..parent_order
        };
        (entity, sprite, scene) = (parent_entity, parent_sprite, parent_scene);
    }
    Some(painter)
}

fn sprite_contains_point(
    sprite: &Sprite,
    affine: Affine2,
    world_position: Vec2,
    images: Option<&Assets<ImageAsset>>,
    server: Option<&AssetServer>,
    policy: Pick2dPolicy,
) -> bool {
    let half_size = sprite.visible_size().abs() * 0.5;
    if !half_size.is_finite() || half_size.min_element() <= 0.0 {
        return false;
    }
    let relative = (affine.matrix2.as_dmat2().inverse()
        * (world_position.as_dvec2() - affine.translation.as_dvec2()))
    .as_vec2()
        - sprite.local_center();
    if !relative.is_finite() || !relative.abs().cmple(half_size).all() {
        return false;
    }
    policy.alpha_threshold.is_none_or(|threshold| {
        sprite_alpha_passes(sprite, relative, half_size, threshold, images, server)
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
    if !image.format().is_uncompressed() {
        return true;
    }
    let logical_extent = image.extent();
    if logical_extent.width == 0 || logical_extent.height == 0 {
        return true;
    }
    let mip = image.resident_base_mip();
    if mip.extent.width == 0 || mip.extent.height == 0 {
        return true;
    }
    let bytes_per_pixel = usize::from(image.format().bytes_per_block() as u8);
    let expected = (mip.extent.width as usize)
        .checked_mul(mip.extent.height as usize)
        .and_then(|count| count.checked_mul(bytes_per_pixel));
    if expected.is_none_or(|len| mip.bytes.len() < len) {
        return true;
    }
    let local = Vec2::new(relative.x, -relative.y) / half_size * sprite.visible_size().signum();
    let uv = sprite
        .texture_uv_at(local, logical_extent)
        .clamp(Vec2::ZERO, Vec2::ONE);
    let [u, v] = uv.to_array();
    let px = ((u * mip.extent.width as f32).floor() as i64)
        .clamp(0, i64::from(mip.extent.width) - 1) as usize;
    let py = ((v * mip.extent.height as f32).floor() as i64)
        .clamp(0, i64::from(mip.extent.height) - 1) as usize;
    let texel = py * mip.extent.width as usize + px;
    let texel_alpha = match image.format() {
        ImageFormat::Rgba8 => f32::from(mip.bytes[texel * 4 + 3]) / 255.0,
        ImageFormat::Rgba16Float => {
            let offset = texel * 8 + 6;
            let value = f16_to_f32(u16::from_le_bytes([
                mip.bytes[offset],
                mip.bytes[offset + 1],
            ]));
            if value.is_finite() {
                value.clamp(0.0, 1.0)
            } else {
                0.0
            }
        }
        _ => 1.0,
    };
    let effective_alpha = texel_alpha * sprite.material.tint.a.clamp(0.0, 1.0);
    effective_alpha >= threshold
}

fn mask_contains_point(
    clip: ClipMask2d,
    global: &GlobalTransform,
    world_position: Vec2,
    placement: Option<parallax::ParallaxPlacement>,
) -> bool {
    let Some(affine) = projected_affine(global).map(|affine| placed_affine(affine, placement))
    else {
        return false;
    };
    let half = clip.size.as_dvec2() * 0.5;
    let basis = affine.matrix2.as_dmat2();
    if !half.is_finite() || half.min_element() <= 0.0 {
        return clip.inverted;
    }
    let local = basis.inverse() * (world_position.as_dvec2() - affine.translation.as_dvec2());
    if !local.is_finite() {
        return false;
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

pub(crate) fn hierarchy_order(
    index: &mut PainterHierarchyIndex,
    world: &World,
    entity: Entity,
) -> (u32, Vec<usize>) {
    let mut path = Vec::new();
    let root = index.root(world, entity, &mut path);
    (root, path)
}

#[cfg(test)]
mod hdr_alpha_pick_tests {
    use super::*;
    use nara_asset::image::{ImageColorSpace, ImageExtent, f32_to_f16};

    #[test]
    fn strict_2d_picking_honors_rgba16f_alpha_channel() {
        let mut pixels = Vec::with_capacity(2 * 8);
        for px in [[10.0_f32, 2.0, 1.0, 0.0], [10.0, 2.0, 1.0, 1.0]] {
            for lane in px {
                pixels.extend_from_slice(&f32_to_f16(lane).to_le_bytes());
            }
        }
        let image = ImageAsset::new(
            ImageExtent::new(2, 1),
            ImageFormat::Rgba16Float,
            ImageColorSpace::Linear,
            pixels,
        )
        .unwrap();
        let sprite = Sprite::from_image(TextureRef::inline(image), Vec2::new(20.0, 10.0));
        let mut world = World::new();
        let entity = world
            .spawn((sprite, GlobalTransform::IDENTITY, Pickable2d))
            .id();
        assert_eq!(
            pick_2d_with_policy(
                &world,
                Vec2::new(-5.0, 0.0),
                RenderLayers::DEFAULT,
                Pick2dPolicy::strict()
            ),
            None
        );
        assert_eq!(
            pick_2d_with_policy(
                &world,
                Vec2::new(5.0, 0.0),
                RenderLayers::DEFAULT,
                Pick2dPolicy::strict()
            ),
            Some(entity)
        );
    }
}
