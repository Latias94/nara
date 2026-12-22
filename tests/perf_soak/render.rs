use super::*;
use nara_core::{Affine3A, Vec2, Vec3};
use nara_render_2d::{MultiMesh2d, MultiMesh2dInstance, MultiMesh2dInstances};
use nara_render_3d::{
    Camera3d, MultiMesh3dInstance, MultiMesh3dInstances, camera::install_camera3d_extraction,
};
use nara_render_core::{
    Extent2d, RenderImage2d, RenderImagePacket, RenderImageTargets, RenderTarget, ViewDimension,
    view::AdditionalViews,
};
use nara_scene::spatial::SpatialPlugin;
use std::time::Duration;

#[test]
fn render() {
    benchmark(workload);
}

fn workload(bench: &mut Bench) {
    let mut app = App::new();
    app.add_plugin(SpatialPlugin).unwrap();
    install_camera3d_extraction(&mut app).unwrap();
    let image = RenderImage2d::allocate_handle().unwrap();
    let mut targets = RenderImageTargets::default();
    targets.insert(RenderImagePacket::new(image, Extent2d::new(800, 600).unwrap()).unwrap());
    app.insert_resource(targets).unwrap();
    // Startup installs persistent observers. Count them in the camera teardown baseline.
    app.update_with_delta(Duration::ZERO).unwrap();
    // Bevy batches freed indices. Exercise a full recycling cycle before measuring
    // retained render memory so growing the world's entity metadata is accounted for separately.
    let world = app.world_mut().unwrap();
    let baseline = world.entity_count();
    let mut indices = std::collections::HashSet::new();
    loop {
        let id = world.spawn_empty().id();
        assert!(world.despawn(id));
        if !indices.insert(id.index()) {
            break;
        }
        assert!(
            indices.len() <= 256,
            "entity allocator failed to recycle indices"
        );
    }
    assert_eq!(world.entity_count(), baseline);
    let mut run = |measure: Option<&mut Bench>| {
        let camera = app
            .world_mut()
            .unwrap()
            .spawn(Camera3d::default().with_target(RenderTarget::Image(image)))
            .id();
        let mut mesh = MultiMesh2d::default().with_instances(
            MultiMesh2dInstances::new(
                (0..1000)
                    .map(|i| MultiMesh2dInstance {
                        translation: Vec2::new((i % 40) as f32, (i / 40) as f32),
                        ..Default::default()
                    })
                    .collect::<Vec<_>>(),
            )
            .unwrap(),
        );
        let mut slots =
            MultiMesh3dInstances::new(vec![MultiMesh3dInstance::default(); 1000]).unwrap();
        let mut frame = 0u32;
        let camera2d = nara_render_2d::Camera2d::default();
        let pose = nara_scene::spatial::GlobalTransform::default();
        let mut tick = || {
            app.update_with_delta(Duration::ZERO).unwrap();
            let views = app
                .world()
                .resource::<AdditionalViews>()
                .views(ViewDimension::ThreeD)
                .unwrap();
            assert_eq!(views.len(), 1);
            assert_eq!(views[0].camera_entity, camera);
            let screen = camera2d
                .world_to_screen(
                    mesh.visible_instances()[999].translation,
                    &pose,
                    views[0].viewport,
                )
                .unwrap();
            assert!(screen.is_finite());
            let offset = (frame / 2) as f32;
            let changed = slots
                .sync_slots(
                    0,
                    mesh.visible_instances()
                        .iter()
                        .map(|s| MultiMesh3dInstance {
                            transform: Affine3A::from_translation(Vec3::new(
                                s.translation.x,
                                s.translation.y,
                                -10. - offset,
                            )),
                            ..Default::default()
                        }),
                )
                .unwrap();
            assert_eq!(changed, if frame.is_multiple_of(2) { 1000 } else { 0 });
            frame += 1;
            std::hint::black_box(slots.as_slice());
            std::hint::black_box(mesh.instances.local_bounds(mesh.size));
        };
        // Fill the 512-entry revision history, alternating changed and unchanged frames.
        for _ in 0..if measure.is_some() { 1024 } else { 8 } {
            tick();
        }
        if let Some(bench) = measure {
            bench.steady("render", 120, 0, 0, tick);
        }
        mesh.instances = MultiMesh2dInstances::default();
        slots = MultiMesh3dInstances::default();
        assert!(mesh.visible_instances().is_empty() && slots.as_slice().is_empty());
        assert!(app.world_mut().unwrap().despawn(camera));
        app.update_with_delta(Duration::ZERO).unwrap();
        assert_eq!(app.world().entity_count(), baseline);
        assert!(
            app.world()
                .resource::<AdditionalViews>()
                .views(ViewDimension::ThreeD)
                .unwrap()
                .is_empty()
        );
    };
    run(Some(bench));
    bench.soak("render", 3, || run(None));
}
