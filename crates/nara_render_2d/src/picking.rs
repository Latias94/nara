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
        mesh2d::Mesh2dAsset,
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
mod tests {
    use std::time::Duration;

    use nara_app::{App, CoreStage::First, RuntimeInstance};
    use nara_core::Vec2;
    use nara_ecs::{IntoScheduleConfigs, ResMut, World, bevy_ecs::message::Messages};
    use nara_input::{
        ButtonTransitionPhase, InputEdge, InputEdgeKind, InputFrame, InputPlugin, InputPointerId,
        InputSeatId, InputSet, InputWindowEvent, InputWindowId, MouseButton, TouchPhase,
    };
    use nara_render_core::{
        Color, ExtractedView, ExtractedViews, RenderTarget, RenderViewId, ViewLoadOp,
        ViewMapping2d, ViewportRect, WorldInputMapping2d,
        build_render_frame_packet_with_world_canvas,
        runtime_integration::publish_presented_world_frame,
    };
    use nara_render_data::RenderLayers;
    use nara_scene::spatial::{SpatialPlugin, Transform2d, Visibility};
    use nara_window::{Window, WindowResolution};

    use crate::sprite::Sprite;

    use super::*;

    fn mapping_2d(origin: Vec2, viewport: ViewportRect) -> ViewMapping2d {
        // World origin at viewport center, 1 physical pixel == 1 world unit (+Y up).
        ViewMapping2d::orthographic(
            nara_core::Mat3::from_translation(origin),
            viewport.physical_height as f32,
            viewport,
        )
        .unwrap()
    }

    fn consume_blocked_edge(mut input: ResMut<InputFrame>) {
        for index in 0..input.edges().len() {
            if matches!(
                input.edges()[index].kind,
                InputEdgeKind::PointerButton {
                    position: Some(pos),
                    ..
                } if pos == Vec2::new(10.0, 10.0)
            ) {
                input.consume(index);
            }
        }
    }

    fn press(position: Vec2) -> InputEdgeKind {
        InputEdgeKind::PointerButton {
            pointer: InputPointerId::PRIMARY,
            button: MouseButton::Left,
            phase: ButtonTransitionPhase::Pressed,
            position: Some(position),
        }
    }

    fn release(position: Vec2) -> InputEdgeKind {
        InputEdgeKind::PointerButton {
            pointer: InputPointerId::PRIMARY,
            button: MouseButton::Left,
            phase: ButtonTransitionPhase::Released,
            position: Some(position),
        }
    }

    fn queue_inputs(world: &mut World, kinds: impl IntoIterator<Item = InputEdgeKind>) {
        world.resource_mut::<Messages<InputEdge>>().write_batch(
            kinds
                .into_iter()
                .map(|kind| InputEdge::new(InputWindowId::PRIMARY, InputSeatId::PRIMARY, kind)),
        );
    }

    fn send(
        app: &mut App,
        exact: bool,
        kinds: impl IntoIterator<Item = InputEdgeKind>,
    ) -> Vec<PointerPickEvent2d> {
        queue_inputs(app.world_mut().unwrap(), kinds);
        if exact {
            app.step_fixed(Duration::from_millis(17)).unwrap();
        } else {
            app.update_with_delta(Duration::from_millis(17)).unwrap();
        }
        app.world_mut()
            .unwrap()
            .resource_mut::<Messages<PointerPickEvent2d>>()
            .drain()
            .collect()
    }

    #[test]
    fn ray_pick_2d_replays_focus_from_the_start_of_the_frame() {
        use nara_window::{PrimaryWindow, WindowEvent, WindowPlugin, push_window_driver_event};

        for focused in [true, false] {
            let window = Window {
                resolution: WindowResolution::new(100, 100),
                focused,
                ..Default::default()
            };
            let mut app = App::new();
            app.add_plugins((
                WindowPlugin {
                    primary_window: Some(window.clone()),
                },
                SpatialPlugin,
                InputPlugin,
                RayPick2dPlugin,
            ))
            .unwrap();
            let world = app.world_mut().unwrap();
            let window_entity = world
                .query_filtered::<Entity, With<PrimaryWindow>>()
                .single(world)
                .unwrap();
            let camera = world.spawn_empty().id();
            let sprite = world
                .spawn((
                    Sprite::from_color(Vec2::splat(80.0), Color::WHITE),
                    Transform2d::IDENTITY,
                    Pickable2d,
                ))
                .id();
            let viewport = ViewportRect::new(0, 0, 100, 100).unwrap();
            let mut views = ExtractedViews::default();
            views.push(ExtractedView {
                id: RenderViewId::try_acquire().unwrap(),
                camera_entity: camera,
                target: RenderTarget::PrimaryWindow,
                viewport,
                mapping: mapping_2d(Vec2::ZERO, viewport).into(),
                order: 0,
                load: ViewLoadOp::Clear(Color::BLACK),
            });
            let mut runtime = RuntimeInstance::start(app).unwrap();
            runtime.drive(Duration::ZERO).unwrap();
            let packet = build_render_frame_packet_with_world_canvas(
                runtime.generation(),
                1,
                Some(window.id),
                [&window],
                &views,
                None,
            )
            .unwrap()
            .unwrap();
            runtime
                .apply_command(move |world: &mut World| {
                    publish_presented_world_frame(
                        world,
                        &packet,
                        Some(WorldInputMapping2d::identity()),
                    );
                })
                .unwrap();

            let before = Vec2::new(45.0, 50.0);
            let after = Vec2::new(55.0, 50.0);
            let focus_edge = InputEdgeKind::Window(InputWindowEvent::Focused(!focused));
            let kinds = if focused {
                vec![press(before), focus_edge]
            } else {
                vec![
                    press(before),
                    release(before),
                    focus_edge,
                    press(after),
                    release(after),
                ]
            };
            runtime
                .with_driver_scope(|scope| {
                    scope.apply_command(move |world: &mut World| queue_inputs(world, kinds));
                    push_window_driver_event(
                        scope,
                        WindowEvent::Focused {
                            window_id: window.id,
                            focused: !focused,
                        },
                    )
                    .unwrap();
                })
                .unwrap();
            runtime.drive(Duration::ZERO).unwrap();
            assert_eq!(
                runtime
                    .world()
                    .get::<Window>(window_entity)
                    .unwrap()
                    .focused,
                !focused
            );
            let hits = runtime
                .with_driver_scope(|scope| {
                    scope.with_world_mut(|world| {
                        world
                            .resource_mut::<Messages<PointerPickEvent2d>>()
                            .drain()
                            .collect::<Vec<_>>()
                    })
                })
                .unwrap()
                .output;
            assert_eq!(hits.len(), 1);
            assert_eq!(hits[0].entity, sprite);
            assert_eq!(
                hits[0].screen_position,
                if focused { before } else { after }
            );
            runtime.finish().unwrap();
        }
    }

    #[test]
    fn ray_pick_2d_plugin_routes_presses_respects_ui_layers_dpi_and_stale_windows() {
        let runtime = RuntimeInstance::start(App::new()).unwrap();
        let generation = runtime.generation();
        runtime.finish().unwrap();

        let mut app = App::new();
        app.add_plugins((SpatialPlugin, InputPlugin, RayPick2dPlugin))
            .unwrap();
        #[cfg(all(feature = "sprite-render", feature = "wgpu"))]
        app.add_plugins((
            nara_render_core::RenderPlugin::default(),
            nara_render_core::image::ImagePreparePlugin,
            crate::sprite_render::SpriteRenderPlugin,
        ))
        .unwrap();
        app.add_systems(First, consume_blocked_edge.in_set(InputSet::RouteUi))
            .unwrap();

        let world = app.world_mut().unwrap();
        // 200x200 physical window at 2x DPI => 100x100 logical coordinates.
        let window = Window {
            resolution: WindowResolution::new(200, 200).with_scale_factor(2.0),
            focused: true,
            ..Default::default()
        };
        world.spawn(window.clone());

        let base_camera = world.spawn(RenderLayers::layer(0)).id();
        let overlay_camera = world.spawn(RenderLayers::layer(1)).id();
        let base_view = RenderViewId::try_acquire().unwrap();
        let overlay_view = RenderViewId::try_acquire().unwrap();

        let bottom = world
            .spawn((
                Sprite::from_color(Vec2::splat(200.0), Color::WHITE).with_layer(0),
                Transform2d::IDENTITY,
                Pickable2d,
            ))
            .id();
        let top = world
            .spawn((
                Sprite::from_color(Vec2::splat(80.0), Color::WHITE).with_layer(2),
                Transform2d::IDENTITY,
                Pickable2d,
            ))
            .id();
        // Hidden sprite above `top` must be ignored.
        world.spawn((
            Sprite::from_color(Vec2::splat(200.0), Color::WHITE).with_layer(9),
            Transform2d::IDENTITY,
            Visibility::Hidden,
            Pickable2d,
        ));
        // Overlay sprite on layer 1, only visible in `overlay_view` covering the right half.
        let overlay_sprite = world
            .spawn((
                Sprite::from_color(Vec2::splat(100.0), Color::WHITE),
                Transform2d::IDENTITY,
                RenderLayers::layer(1),
                Pickable2d,
            ))
            .id();

        let full_vp = ViewportRect::new(0, 0, 200, 200).unwrap();
        let right_vp = ViewportRect::new(100, 0, 100, 200).unwrap();
        let mut views = ExtractedViews::default();
        views.push(ExtractedView {
            id: base_view,
            camera_entity: base_camera,
            target: RenderTarget::PrimaryWindow,
            viewport: full_vp,
            mapping: mapping_2d(Vec2::ZERO, full_vp).into(),
            order: 0,
            load: ViewLoadOp::Clear(Color::BLACK),
        });
        views.push(ExtractedView {
            id: overlay_view,
            camera_entity: overlay_camera,
            target: RenderTarget::PrimaryWindow,
            viewport: right_vp,
            mapping: mapping_2d(Vec2::ZERO, right_vp).into(),
            order: 1,
            load: ViewLoadOp::Load,
        });
        let packet = build_render_frame_packet_with_world_canvas(
            generation,
            1,
            Some(window.id),
            [&window],
            &views,
            None,
        )
        .unwrap()
        .unwrap();
        assert!(packet.presentation_stamp().submission_id.is_none());
        publish_presented_world_frame(world, &packet, Some(WorldInputMapping2d::identity()));
        app.step_fixed(Duration::from_millis(17)).unwrap();

        // 1. Left half center (logical 45, 50 => physical 90, 100 => world (-10, 0)) hits `top`.
        let hits = send(
            &mut app,
            false,
            [press(Vec2::new(45.0, 50.0)), release(Vec2::new(45.0, 50.0))],
        );
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].entity, top);
        assert_eq!(hits[0].camera, base_camera);
        assert_eq!(hits[0].view, base_view);
        assert_eq!(hits[0].screen_position, Vec2::new(90.0, 100.0));
        assert!((hits[0].world_position - Vec2::new(-10.0, 0.0)).length() < 1e-3);

        // 2. Outer left (logical 15, 50 => physical 30, 100 => world (-70, 0)) hits `bottom`.
        let hits = send(
            &mut app,
            true,
            [InputEdgeKind::Touch {
                id: 7,
                phase: TouchPhase::Started,
                position: Vec2::new(15.0, 50.0),
                force: None,
            }],
        );
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].entity, bottom);

        // 3. Right half (logical 75, 50 => physical 150, 100) is covered by `overlay_view` (layer 1).
        let hits = send(
            &mut app,
            false,
            [press(Vec2::new(75.0, 50.0)), release(Vec2::new(75.0, 50.0))],
        );
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].entity, overlay_sprite);
        assert_eq!(hits[0].camera, overlay_camera);
        assert_eq!(hits[0].view, overlay_view);

        // 4. UI-consumed edge at (10, 10) emits nothing, whereas an unconsumed press at the
        // neighboring point (12, 10) hits `bottom` (proving consumption, not duplicate press).
        let hits = send(
            &mut app,
            false,
            [press(Vec2::new(10.0, 10.0)), release(Vec2::new(10.0, 10.0))],
        );
        assert!(hits.is_empty());
        let hits = send(
            &mut app,
            false,
            [press(Vec2::new(12.0, 10.0)), release(Vec2::new(12.0, 10.0))],
        );
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].entity, bottom);

        // 5. Window focus loss blocks picking; resize marks frame stale until next present.
        let hits = send(
            &mut app,
            true,
            [
                InputEdgeKind::Window(InputWindowEvent::Focused(false)),
                press(Vec2::new(45.0, 50.0)),
                release(Vec2::new(45.0, 50.0)),
            ],
        );
        assert!(hits.is_empty());
        let point = Vec2::new(45.0, 50.0);
        assert!(send(&mut app, true, [press(point), release(point)]).is_empty());
        let hits = send(
            &mut app,
            false,
            [
                InputEdgeKind::Window(InputWindowEvent::Focused(true)),
                InputEdgeKind::Window(InputWindowEvent::Resized {
                    logical_size: Vec2::new(120.0, 100.0),
                }),
                press(Vec2::new(45.0, 50.0)),
                release(Vec2::new(45.0, 50.0)),
            ],
        );
        assert!(hits.is_empty());
    }
}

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
