//! Geometry-based picking for sprites and meshes using their painter order.

use nara_core::Vec2;
use nara_ecs::{
    Entity, With, World,
    bevy_ecs::{self, message::Message},
};
use nara_render_core::{ExtractedView, RenderViewId};
use nara_render_data::{Pickable2d, RenderLayers};
use nara_scene::spatial::{ChildOf, Children, GlobalTransform2d, InheritedVisibility};

#[cfg(all(feature = "sprite-render", feature = "wgpu"))]
use crate::sprite_render::presentation::PresentedSpritePicks2d;
use crate::{
    camera::{CameraLayers2d, parallax},
    sprite::{PainterOrder, Sprite},
};

/// An orthographic pick through a single point on the 2D world plane.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RayPick2d {
    pub world_position: Vec2,
    pub layers: RenderLayers,
}

impl RayPick2d {
    #[must_use]
    pub fn cast(self, world: &World) -> Option<Entity> {
        pick_2d(world, self.world_position, self.layers)
    }

    /// Tests a point in the resolved view's target raster pixels. The camera's captured
    /// projection and layers are used, including zoom and camera rig effects.
    #[must_use]
    pub fn pick_pointer(
        world: &World,
        view: &ExtractedView,
        screen_position: Vec2,
    ) -> Option<PointerPickEvent2d> {
        let mapping = view.mapping_2d()?;
        in_viewport(view, screen_position)?;
        let world_position = view.viewport_to_world(screen_position)?;
        let layers = CameraLayers2d::for_view(world.get_resource(), view, |entity| {
            world.get::<RenderLayers>(entity).copied()
        });
        let entity = pick_with_translation(world, world_position, layers, |entity| {
            parallax::world_placement(world, entity, mapping)
        })?;
        Some(PointerPickEvent2d {
            entity,
            camera: view.camera_entity,
            view: view.id,
            screen_position,
            world_position,
        })
    }

    /// Picks submitted geometry from a successfully rendered 2D view, including an offscreen image.
    /// Use the physical target and stamp from the render report or image lease, and pass
    /// pixels in the final output, including any canvas scale and letterboxing.
    #[cfg(all(feature = "sprite-render", feature = "wgpu"))]
    #[must_use]
    pub fn pick_presented_pointer(
        world: &World,
        target: nara_render_core::RenderTarget,
        stamp: nara_render_core::RenderPresentationStamp,
        view: RenderViewId,
        screen_position: Vec2,
    ) -> Option<PointerPickEvent2d> {
        world
            .get_resource::<PresentedSpritePicks2d>()?
            .pick_target_pixel(target, stamp, view, screen_position, world.entities())
    }
}

pub(crate) fn in_viewport(view: &ExtractedView, screen_position: Vec2) -> Option<()> {
    let viewport = view.viewport;
    let x = f64::from(screen_position.x) - f64::from(viewport.physical_x);
    let y = f64::from(screen_position.y) - f64::from(viewport.physical_y);
    ((0.0..f64::from(viewport.physical_width)).contains(&x)
        && (0.0..f64::from(viewport.physical_height)).contains(&y))
    .then_some(())
}

/// Result of a successful pointer pick. [`RayPick2dPlugin`] publishes it automatically for
/// unconsumed pointer presses and touch starts; callers can also publish it manually.
#[derive(Debug, Clone, Copy, PartialEq, Message)]
pub struct PointerPickEvent2d {
    pub entity: Entity,
    pub camera: Entity,
    pub view: RenderViewId,
    pub screen_position: Vec2,
    pub world_position: Vec2,
}

#[cfg(feature = "picking-input")]
mod plugin {
    use std::collections::{BTreeMap, HashMap};

    use nara_app::{
        App, CoreStage::First, FrameIngress, FrameIntent, Plugin, PluginCategory,
        PluginDeclaration, PluginError, PluginId,
    };
    use nara_asset::Assets;
    use nara_ecs::{
        Entity, IntoScheduleConfigs, Query, Res, ResMut, Resource, SystemParam, With,
        bevy_ecs::{
            entity::Entities, entity_disabling::Disabled, message::MessageWriter, query::Allow,
        },
    };
    use nara_input::{
        ButtonTransitionPhase, INPUT_PLUGIN_ID, InputEdgeKind, InputFrame, InputSet,
        InputWindowEvent, TouchPhase,
    };
    use nara_render_core::{PresentedPoint2d, RenderPresentationStamp, WorldPointer};
    use nara_render_data::RenderLayers;
    use nara_scene::spatial::{ChildOf, Children, GlobalTransform2d, InheritedVisibility};
    use nara_window::{Window, WindowId};

    use crate::{
        camera::{CameraLayers2d, parallax::ParallaxScene},
        mesh_picking::{self, MeshPickItem},
        mesh2d::{Mesh2dAsset, skin::SkinScene},
        sprite::Sprite,
    };

    #[cfg(all(feature = "sprite-render", feature = "wgpu"))]
    use super::PresentedSpritePicks2d;
    use super::{Pickable2d, PointerPickEvent2d, hit_order};

    pub const RAY_PICK_2D_PLUGIN_ID: PluginId = PluginId::new("nara.picking-2d");

    /// Routes unconsumed pointer presses and touch starts through presented 2D views and emits
    /// [`PointerPickEvent2d`] in [`InputSet::PickWorld`] after UI arbitration.
    #[derive(Clone, Copy, Debug, Default)]
    pub struct RayPick2dPlugin;

    impl Plugin for RayPick2dPlugin {
        fn declaration() -> &'static PluginDeclaration {
            const DECLARATION: PluginDeclaration =
                PluginDeclaration::new(RAY_PICK_2D_PLUGIN_ID, PluginCategory::Input)
                    .requires_plugins(&[INPUT_PLUGIN_ID]);
            &DECLARATION
        }

        fn build(&self, app: &mut App) -> Result<(), PluginError> {
            app.init_resource::<PickWindows2d>()?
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
        focus: HashMap<WindowId, bool>,
        window_focus: HashMap<WindowId, (Entity, bool)>,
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
        // Capture before window ingress applies the batch of focus changes.
        let state = &mut *state;
        state.window_focus.retain(|id, (entity, _)| {
            windows
                .get(*entity)
                .is_ok_and(|(_, window)| window.id == *id)
        });
        state
            .focus
            .retain(|id, _| state.window_focus.contains_key(id));
        for (entity, window) in &windows {
            let observed = (entity, window.focused);
            if state.window_focus.insert(window.id, observed) != Some(observed) {
                state.focus.insert(window.id, window.focused);
            }
        }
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
        render_layers: Query<'w, 's, &'static RenderLayers>,
        sprites: PickableSpriteQuery<'w, 's>,
        meshes: Query<'w, 's, MeshPickItem<'static>, With<Pickable2d>>,
        mesh_assets: Option<Res<'w, Assets<Mesh2dAsset>>>,
        skin_scene: SkinScene<'w, 's>,
        parents: Query<'w, 's, &'static ChildOf, Allow<Disabled>>,
        children: Query<'w, 's, &'static Children, Allow<Disabled>>,
        entities: &'w Entities,
        parallax: ParallaxScene<'w, 's>,
        #[cfg(all(feature = "sprite-render", feature = "wgpu"))]
        presented: Option<Res<'w, PresentedSpritePicks2d>>,
    }

    fn dispatch_2d_picks(
        input: Res<InputFrame>,
        pointer: WorldPointer<'_, '_>,
        sources: PickSources,
        mut state: ResMut<PickWindows2d>,
        mut events: MessageWriter<PointerPickEvent2d>,
    ) {
        if input.is_resolved() {
            return;
        }
        state
            .stale
            .retain(|window, stamp| pointer.presentation_stamp(*window) == Some(*stamp));
        for (index, edge) in input.edges().iter().enumerate() {
            let window = WindowId::new(edge.window.get());
            if let InputEdgeKind::Window(event) = edge.kind {
                if geometry_retired(event)
                    && let Some(stamp) = pointer.presentation_stamp(window)
                {
                    state.stale.insert(window, stamp);
                }
                if let InputWindowEvent::Focused(value) = event {
                    state.focus.insert(window, value);
                }
                continue;
            }
            if input.is_consumed(index) || state.stale.contains_key(&window) {
                continue;
            }
            let logical_position = match edge.kind {
                InputEdgeKind::PointerButton {
                    phase: ButtonTransitionPhase::Pressed,
                    position: Some(position),
                    ..
                }
                | InputEdgeKind::Touch {
                    phase: TouchPhase::Started,
                    position,
                    ..
                } => position,
                _ => continue,
            };
            if !state.focus.get(&window).copied().unwrap_or(false) {
                continue;
            }
            let Some(projected) = pointer.point_2d(window, logical_position) else {
                continue;
            };
            if let Some(entity) = sources.pick(projected) {
                events.write(PointerPickEvent2d {
                    entity,
                    camera: projected.camera,
                    view: projected.view,
                    screen_position: projected.screen_position,
                    world_position: projected.world_position,
                });
            }
        }
    }

    impl PickSources<'_, '_> {
        fn pick(&self, projected: PresentedPoint2d) -> Option<Entity> {
            if projected.presentation.submission_id.is_some() {
                #[cfg(all(feature = "sprite-render", feature = "wgpu"))]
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
                #[cfg(not(all(feature = "sprite-render", feature = "wgpu")))]
                return None;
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
                mesh_picking::hit_order(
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
                    left_order.cmp(right_order).then_with(|| {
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

    fn geometry_retired(event: InputWindowEvent) -> bool {
        matches!(
            event,
            InputWindowEvent::Resized { .. }
                | InputWindowEvent::ScaleFactorChanged { .. }
                | InputWindowEvent::CloseRequested
                | InputWindowEvent::SurfaceRetired
        )
    }
}

#[cfg(feature = "picking-input")]
pub use plugin::{RAY_PICK_2D_PLUGIN_ID, RayPick2dPlugin};

#[cfg(all(test, feature = "picking-input"))]
#[path = "../tests/unit/picking/tests.rs"]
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
        left_order.cmp(right_order).then_with(|| {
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
    let mesh = crate::mesh_picking::pick_mesh(world, world_position, layers, |entity| {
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
    let root = hierarchy_root(world, entity, &mut path);
    (root, path)
}

pub(crate) fn hierarchy_root(world: &World, mut entity: Entity, path: &mut Vec<usize>) -> u32 {
    let initial = entity.index_u32();
    path.clear();
    while let Some(parent) = world.get::<ChildOf>(entity).map(ChildOf::parent) {
        let Some(index) = world
            .get::<Children>(parent)
            .and_then(|children| children.iter().position(|child| *child == entity))
        else {
            break;
        };
        path.push(index);
        entity = parent;
        if path.len() >= world.entities().len() as usize {
            path.clear();
            return initial;
        }
    }
    path.reverse();
    entity.index_u32()
}
