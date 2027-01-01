//! Point and pointer picking through 2D and 3D scene views.

#![forbid(unsafe_code)]

#[cfg(any(feature = "2d", feature = "3d"))]
fn enabled_entity(
    world: &nara_ecs::World,
    entity: nara_ecs::Entity,
) -> Option<nara_ecs::EntityRef<'_>> {
    use nara_ecs::bevy_ecs::entity_disabling::DefaultQueryFilters;
    let entity = world.get_entity(entity).ok()?;
    let disabled = entity.contains::<nara_ecs::Disabled>()
        || world
            .get_resource::<DefaultQueryFilters>()
            .is_some_and(|filters| filters.disabling_ids().any(|id| entity.contains_id(id)));
    (!disabled).then_some(entity)
}

#[cfg(any(feature = "3d", test))]
mod cache;
#[cfg(any(feature = "2d", feature = "3d"))]
mod focus;
#[cfg(any(feature = "2d", feature = "3d"))]
mod origin;
#[cfg(any(feature = "2d", feature = "3d"))]
pub use origin::{OriginHistory, PickOriginLease, PickUnavailable};
#[cfg(any(feature = "2d", feature = "3d"))]
mod pointer;

#[cfg(any(feature = "2d", feature = "3d"))]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, nara_ecs::SystemSet)]
struct PickRebase2d;

#[cfg(feature = "2d")]
pub mod picking2d;
#[cfg(feature = "3d")]
pub mod picking3d;

#[cfg(any(feature = "2d", feature = "3d"))]
pub use pointer::{PickHit, PickPointer, PointerPick, PointerPickEvent};

#[cfg(feature = "2d")]
pub use picking2d::{
    Pick2dPolicy, PickLocked2d, PickTileLayer2d, PickTilemapLayer2d, Pickable2d, PointerPick2d,
    PointerPickEvent2d, RAY_PICK_2D_PLUGIN_ID, RayPick2d, RayPick2dPlugin, RayPickHit2d,
    RayPickQuery2d, pick_2d, pick_2d_with_policy, pick_mesh_2d, pick_mesh_pointer_2d,
};
#[cfg(feature = "3d")]
pub use picking3d::{
    MeshBvhCacheStats, Pickable3d, PointerPick3d, PointerPickEvent3d, RAY_PICK_3D_PLUGIN_ID,
    RayPick3d, RayPick3dPlugin, RayPickHit3d, RayPickQuery3d, clear_mesh_bvh_cache,
    mesh_bvh_cache_stats, prepare_mesh_bvh, set_mesh_bvh_cache_budget_bytes,
};

/// Installs the enabled dimensions' picking plugins. Install `nara_input::InputPlugin` in the
/// app or the same plugin batch.
#[cfg(any(feature = "2d", feature = "3d"))]
#[derive(Clone, Copy, Debug, Default)]
pub struct PickingPlugin;

#[cfg(any(feature = "2d", feature = "3d"))]
impl nara_app::PluginGroup for PickingPlugin {
    fn build(self) -> nara_app::PluginGroupBuilder {
        let plugins = nara_app::PluginGroupBuilder::new();
        #[cfg(feature = "2d")]
        let plugins = plugins.add(RayPick2dPlugin);
        #[cfg(feature = "3d")]
        let plugins = plugins.add(RayPick3dPlugin);
        plugins
    }
}

/// World and pointer queries, hit types, and plugins for the enabled picking dimensions.
pub mod prelude {
    #[cfg(feature = "3d")]
    pub use crate::{
        MeshBvhCacheStats, Pickable3d, PointerPick3d, PointerPickEvent3d, RAY_PICK_3D_PLUGIN_ID,
        RayPick3d, RayPick3dPlugin, RayPickHit3d, RayPickQuery3d, clear_mesh_bvh_cache,
        mesh_bvh_cache_stats, prepare_mesh_bvh, set_mesh_bvh_cache_budget_bytes,
    };
    #[cfg(feature = "2d")]
    pub use crate::{
        Pick2dPolicy, PickLocked2d, PickTileLayer2d, PickTilemapLayer2d, Pickable2d, PointerPick2d,
        PointerPickEvent2d, RAY_PICK_2D_PLUGIN_ID, RayPick2d, RayPick2dPlugin, RayPickHit2d,
        RayPickQuery2d, pick_2d, pick_2d_with_policy, pick_mesh_2d, pick_mesh_pointer_2d,
        pick_tilemap_layer,
    };
    #[cfg(any(feature = "2d", feature = "3d"))]
    pub use crate::{PickPointer, PickingPlugin, PointerPick, PointerPickEvent};
}

#[cfg(all(test, any(feature = "2d", feature = "3d")))]
mod tests {
    use super::prelude::*;
    use nara_app::{App, Plugin};
    use nara_input::InputPlugin;

    #[test]
    fn picking_group_installs_the_enabled_dimensions() {
        let mut app = App::new();
        app.add_plugins((PickingPlugin, InputPlugin)).unwrap();
        #[cfg(feature = "2d")]
        assert!(app.has_plugin(RayPick2dPlugin::declaration().id));
        #[cfg(feature = "3d")]
        assert!(app.has_plugin(RayPick3dPlugin::declaration().id));
    }

    #[cfg(all(feature = "2d", feature = "3d"))]
    #[test]
    fn overlapping_2d_and_3d_views_arbitrate_exclusively_to_the_topmost_view() {
        use std::sync::Arc;
        use std::time::Duration;

        use nara_app::RuntimeInstance;
        use nara_asset::{
            AssetPlugin,
            model::{MeshAsset, MeshAttributes},
        };
        use nara_core::{Mat3, Mat4, Vec2, Vec3};
        use nara_ecs::Messages;
        use nara_input::{
            ButtonTransitionPhase, InputEdge, InputEdgeKind, InputPointerId, InputSeatId,
            InputWindowId, MouseButton,
        };
        use nara_render_2d::sprite::Sprite;
        use nara_render_data_3d::Mesh3d;
        use nara_render_frame::{
            Color, ExtractedView, ExtractedViews, RenderTarget, RenderViewId, ViewLoadOp,
            ViewMapping2d, ViewMapping3d, ViewportRect, WorldInputMapping2d,
            build_render_frame_packet_with_world_canvas,
            runtime_integration::publish_presented_world_frame,
        };
        use nara_scene::spatial::{SpatialPlugin, Transform};
        use nara_window::{Window, WindowResolution};

        let unit_quad = Arc::new(
            MeshAsset::new(
                vec![
                    Vec3::new(-1.0, -1.0, 0.0),
                    Vec3::new(1.0, -1.0, 0.0),
                    Vec3::new(1.0, 1.0, 0.0),
                    Vec3::new(-1.0, 1.0, 0.0),
                ],
                vec![0, 1, 2, 0, 2, 3],
                MeshAttributes::default(),
            )
            .unwrap(),
        );

        for top_is_3d in [false, true] {
            let runtime = RuntimeInstance::start(App::new()).unwrap();
            let generation = runtime.generation();
            runtime.finish().unwrap();

            let mut app = App::new();
            app.add_plugins((AssetPlugin, SpatialPlugin, InputPlugin, PickingPlugin))
                .unwrap();
            let world = app.world_mut().unwrap();
            let window = Window {
                resolution: WindowResolution::new(100, 100),
                focused: true,
                ..Default::default()
            };
            world.spawn(window.clone());
            let cam_2d = world.spawn_empty().id();
            let cam_3d = world.spawn(RayPick3d::default()).id();
            let sprite = world
                .spawn((
                    Sprite::from_color(Vec2::splat(100.0), Color::WHITE),
                    Transform::IDENTITY,
                    Pickable2d,
                ))
                .id();
            let mesh = world
                .spawn((
                    Mesh3d::from_mesh(Arc::clone(&unit_quad)),
                    Transform::from_translation(Vec3::Z * 0.5),
                    Pickable3d::Triangles,
                ))
                .id();

            let vp = ViewportRect::new(0, 0, 100, 100).unwrap();
            let mapping_2d = ViewMapping2d::orthographic(Mat3::IDENTITY, 100.0, vp).unwrap();
            let mapping_3d = ViewMapping3d::new(Mat4::IDENTITY).unwrap();

            let mut views = ExtractedViews::default();
            let view_2d = ExtractedView {
                view_layers: nara_core::RenderLayerMask::DEFAULT,
                id: RenderViewId::try_acquire().unwrap(),
                camera_entity: cam_2d,
                target: RenderTarget::PrimaryWindow,
                viewport: vp,
                mapping: mapping_2d.into(),
                order: if top_is_3d { 0 } else { 1 },
                load: if top_is_3d {
                    ViewLoadOp::Clear(Color::BLACK)
                } else {
                    ViewLoadOp::Load
                },
            };
            let view_3d = ExtractedView {
                view_layers: nara_core::RenderLayerMask::DEFAULT,
                id: RenderViewId::try_acquire().unwrap(),
                camera_entity: cam_3d,
                target: RenderTarget::PrimaryWindow,
                viewport: vp,
                mapping: mapping_3d.into(),
                order: if top_is_3d { 1 } else { 0 },
                load: if top_is_3d {
                    ViewLoadOp::Load
                } else {
                    ViewLoadOp::Clear(Color::BLACK)
                },
            };
            if top_is_3d {
                views.push(view_2d);
                views.push(view_3d);
            } else {
                views.push(view_3d);
                views.push(view_2d);
            }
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
            let mut history = world.resource_mut::<crate::OriginHistory>();
            let lease = history.lease();
            history.bind_presentation(&packet, &lease).unwrap();
            publish_presented_world_frame(world, &packet, Some(WorldInputMapping2d::identity()));
            app.step_fixed(Duration::from_millis(17)).unwrap();

            let center = Vec2::new(50.0, 50.0);
            app.world_mut()
                .unwrap()
                .resource_mut::<Messages<InputEdge>>()
                .write_batch([
                    InputEdge::new(
                        InputWindowId::PRIMARY,
                        InputSeatId::PRIMARY,
                        InputEdgeKind::PointerButton {
                            pointer: InputPointerId::PRIMARY,
                            button: MouseButton::Left,
                            phase: ButtonTransitionPhase::Pressed,
                            position: Some(center),
                        },
                    ),
                    InputEdge::new(
                        InputWindowId::PRIMARY,
                        InputSeatId::PRIMARY,
                        InputEdgeKind::PointerButton {
                            pointer: InputPointerId::PRIMARY,
                            button: MouseButton::Left,
                            phase: ButtonTransitionPhase::Released,
                            position: Some(center),
                        },
                    ),
                ]);
            app.update_with_delta(Duration::from_millis(17)).unwrap();

            let clicks_2d: Vec<_> = app
                .world_mut()
                .unwrap()
                .resource_mut::<Messages<PointerPickEvent2d>>()
                .drain()
                .filter(|e| matches!(e, PointerPickEvent2d::Click { .. }))
                .collect();
            let clicks_3d: Vec<_> = app
                .world_mut()
                .unwrap()
                .resource_mut::<Messages<PointerPickEvent3d>>()
                .drain()
                .filter(|e| matches!(e, PointerPickEvent3d::Click { .. }))
                .collect();

            if top_is_3d {
                assert!(
                    clicks_2d.is_empty(),
                    "lower 2D view must not fire underneath a topmost 3D view"
                );
                assert_eq!(clicks_3d.len(), 1);
                assert_eq!(clicks_3d[0].pick().hit.entity, mesh);
            } else {
                assert!(
                    clicks_3d.is_empty(),
                    "lower 3D view must not fire underneath a topmost 2D view"
                );
                assert_eq!(clicks_2d.len(), 1);
                assert_eq!(clicks_2d[0].pick().hit.entity, sprite);
            }
        }
    }
}
