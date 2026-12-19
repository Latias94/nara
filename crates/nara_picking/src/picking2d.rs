//! Geometry-based picking for sprites and meshes using their painter order.

use nara_core::Vec2;
use nara_ecs::{Component, Entity, With, World};
use nara_render_data::RenderLayers;
use nara_render_frame::{ExtractedView, RenderViewId};
use nara_scene::spatial::{GlobalTransform2d, InheritedVisibility};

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
        let mapping = view.mapping_2d()?;
        in_viewport(view, screen_position)?;
        let world_position = view.viewport_to_world(screen_position)?;
        let layers = CameraLayers2d::for_view(world.get_resource(), view, |entity| {
            world.get::<RenderLayers>(entity).copied()
        });
        let entity = pick_with_translation(world, world_position, layers, |entity| {
            parallax::world_placement(world, entity, mapping)
        })?;
        Some(RayPickHit2d {
            entity,
            camera: view.camera_entity,
            view: view.id,
            screen_position,
            world_position,
        })
    }

    /// Picks submitted geometry from a successfully rendered 2D view, including an offscreen image.
    /// Eligibility is frozen at submission. Despawned entities are skipped in painter order.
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
        world
            .get_resource::<PresentedSpritePicks2d>()?
            .pick_target_pixel(target, stamp, view, screen_position, world.entities())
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
    use nara_asset::Assets;
    use nara_core::Vec2;
    use nara_ecs::{
        Entity, IntoScheduleConfigs, Query, Res, ResMut, Resource, SystemParam, With,
        bevy_ecs::{
            entity::Entities, entity_disabling::Disabled, message::MessageWriter, query::Allow,
        },
    };
    use nara_input::{INPUT_PLUGIN_ID, InputFrame, InputSet, InputWindowEvent};
    use nara_render_data::RenderLayers;
    use nara_render_frame::{PresentedPoint2d, RenderPresentationStamp, WorldPointer};
    use nara_scene::spatial::{ChildOf, Children, GlobalTransform2d, InheritedVisibility};
    use nara_window::{Window, WindowId};

    use nara_render_2d::{
        camera::{CameraLayers2d, parallax::ParallaxScene},
        mesh2d::{Mesh2dAsset, skin::SkinScene},
        sprite::Sprite,
    };

    use super::{
        Pickable2d, PointerPick2d, PointerPickEvent2d, PresentedSpritePicks2d, RayPick2d,
        RayPickHit2d, hit_order,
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
        ),
        With<Pickable2d>,
    >;

    #[derive(SystemParam)]
    struct PickSources<'w, 's> {
        camera_layers: Option<Res<'w, CameraLayers2d>>,
        cameras: Query<'w, 's, &'static RayPick2d>,
        render_layers: Query<'w, 's, &'static RenderLayers>,
        sprites: PickableSpriteQuery<'w, 's>,
        meshes: Query<'w, 's, MeshPickItem<'static>, With<Pickable2d>>,
        mesh_assets: Option<Res<'w, Assets<Mesh2dAsset>>>,
        skin_scene: SkinScene<'w, 's>,
        parents: Query<'w, 's, &'static ChildOf, Allow<Disabled>>,
        children: Query<'w, 's, &'static Children, Allow<Disabled>>,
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
        fn pick(&self, projected: PresentedPoint2d) -> Option<Entity> {
            if projected.presentation.submission_id.is_some() {
                return self
                    .presented
                    .as_deref()?
                    .pick_raster(
                        projected.target,
                        projected.presentation,
                        projected.view,
                        projected.screen_position,
                        self.entities,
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
            let hierarchy =
                |entity| hierarchy_order_queries(&self.parents, &self.children, max_depth, entity);
            let sprite_hits = self.sprites.iter().filter_map(
                |(entity, sprite, global, visibility, sprite_layers)| {
                    if visibility.is_some_and(|visibility| !visibility.get())
                        || !layers.intersects(sprite_layers.copied().unwrap_or_default())
                    {
                        return None;
                    }
                    let pose = has_parallax
                        .then(|| self.parallax.placement(entity, projected.mapping))
                        .flatten();
                    let order = hit_order(sprite, global, projected.world_position, pose)?;
                    Some((entity, order))
                },
            );
            let mesh_hits = self.meshes.iter().filter_map(|item| {
                mesh::hit_order(
                    self.mesh_assets.as_deref()?,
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

/// Returns the topmost visible [`Pickable2d`] sprite or mesh containing a world point.
/// Use after spatial propagation to query the completed transforms and inherited visibility.
#[must_use]
pub fn pick_2d(world: &World, world_position: Vec2, layers: RenderLayers) -> Option<Entity> {
    pick_with_translation(world, world_position, layers, |_| None)
}

fn pick_with_translation(
    world: &World,
    world_position: Vec2,
    layers: RenderLayers,
    placement: impl Fn(Entity) -> Option<parallax::ParallaxPlacement>,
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
                    {
                        return None;
                    }
                    let order = hit_order(sprite, global, world_position, placement(entity))?;
                    Some((entity, order))
                })
                .max_by(compare)
        });
    let mesh = mesh::pick_mesh(world, world_position, layers, |entity| {
        placement(entity).map(|pose| pose.presented)
    });
    sprite
        .into_iter()
        .chain(mesh)
        .max_by(compare)
        .map(|(entity, _)| entity)
}

fn hit_order(
    sprite: &Sprite,
    global: &GlobalTransform2d,
    world_position: Vec2,
    placement: Option<parallax::ParallaxPlacement>,
) -> Option<PainterOrder> {
    let affine = global.affine();
    let determinant = affine.matrix2.determinant();
    let half_size = sprite.size.abs() * 0.5;
    if !half_size.is_finite()
        || half_size.min_element() <= 0.0
        || !determinant.is_finite()
        || determinant == 0.0
        || !global.z().is_finite()
    {
        return None;
    }
    let origin = placement.map_or(affine.translation, |pose| pose.presented);
    let relative = affine.matrix2.inverse() * (world_position - origin) - sprite.local_center();
    relative.abs().cmple(half_size).all().then(|| PainterOrder {
        layer: sprite.layer,
        z: global.z(),
        sort_key: sprite.sort_key,
        sort_y: sprite
            .y_sort_anchor
            .map_or(0.0, |anchor| (affine.matrix2 * anchor).y + origin.y),
    })
}

pub(crate) fn hierarchy_order(world: &World, entity: Entity) -> (u32, Vec<usize>) {
    let mut path = Vec::new();
    let root = painter_hierarchy_root(world, entity, &mut path);
    (root, path)
}
