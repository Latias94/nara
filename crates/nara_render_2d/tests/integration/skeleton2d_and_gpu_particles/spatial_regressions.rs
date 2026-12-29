use nara_app::{RuntimeControl, RuntimeControlRequestResult};
use nara_core::Quat;
use nara_render_2d::lighting::Unlit2d;
use nara_scene::spatial::{FloatingOrigin3d, WorldOriginOffset3d};

use super::*;

fn stationary_particle() -> GpuParticleEmitter2d {
    GpuParticleEmitter2d {
        max_particles: 1,
        initial_burst: 1,
        one_shot: true,
        lifetime_min: 10.0,
        lifetime_max: 10.0,
        speed_min: 0.0,
        speed_max: 0.0,
        gravity: Vec2::ZERO,
        start_size: 1.0,
        end_size: 1.0,
        start_color: Color::WHITE,
        end_color: Color::WHITE,
        ..Default::default()
    }
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn paused_single_step_keeps_the_extracted_lights_clips_parallax_order_and_gpu_particles() {
    use nara_render_2d::{MultiMesh2d, MultiMesh2dInstance, MultiMesh2dInstances};

    let (mut app, target) = fixture();
    let world = app.world_mut().unwrap();
    world.spawn((
        camera(target, Color::BLACK),
        Lighting2d {
            ambient: Color::BLACK,
        },
    ));
    world.spawn((
        Sprite::from_color(Vec2::splat(4.0), Color::WHITE),
        Transform::from_xy(-5.0, 2.0),
    ));
    world.spawn((
        PointLight2d::default().with_radius(4.0),
        Transform::from_xy(-6.0, 2.0),
    ));
    world.spawn((
        LightOccluder2d::rect(Vec2::new(0.2, 0.45)),
        Transform::from_xy(-4.7, 2.0),
    ));

    let clip = world
        .spawn((
            ParallaxLayer2d {
                offset: Vec2::new(5.0, 2.0),
                factor: Vec2::ZERO,
            },
            ClipMask2d {
                size: Vec2::splat(2.0),
                ..Default::default()
            },
        ))
        .id();
    let white = add_asset(
        world,
        Mesh2dAsset::try_rect(Vec2::splat(4.0), [1.0; 4]).unwrap(),
    )
    .unwrap();
    world.spawn((Mesh2d::new(white), Unlit2d, ChildOf(clip)));

    let mesh = Vec2::new(0.0, -3.0);
    let multi = Vec2::new(5.0, -3.0);
    let particle = Vec2::new(0.0, 5.0);
    let sprites = [(mesh, 2.0), (multi, 2.0), (particle, 0.5)].map(|(point, size)| {
        world
            .spawn((
                Sprite::from_color(Vec2::splat(size), Color::rgb(1.0, 0.0, 0.0)),
                Transform::from_xy(point.x, point.y),
                Unlit2d,
            ))
            .id()
    });
    let green = add_asset(
        world,
        Mesh2dAsset::try_rect(Vec2::splat(2.0), [0.0, 1.0, 0.0, 0.5]).unwrap(),
    )
    .unwrap();
    world.spawn((
        Mesh2d::new(green),
        Transform::from_xy(mesh.x, mesh.y),
        Unlit2d,
    ));
    let instances = MultiMesh2dInstances::new([MultiMesh2dInstance {
        color: Color::rgba(0.0, 1.0, 0.0, 0.5),
        ..Default::default()
    }])
    .unwrap();
    world.spawn((
        MultiMesh2d::default()
            .with_size(Vec2::splat(2.0))
            .with_instances(instances)
            .with_lit(false),
        Transform::from_xy(multi.x, multi.y),
    ));
    world.spawn((
        stationary_particle(),
        Transform::from_xy(particle.x, particle.y),
    ));
    let new_parent = world.spawn_empty().id();

    let mut runner = runner(app, target);
    drop(runner.step_frames(5, STEP).unwrap());
    assert!(matches!(
        runner.runtime_mut().request_control(RuntimeControl::Pause),
        RuntimeControlRequestResult::Accepted(_)
    ));
    let captured = runner.step(Duration::ZERO).unwrap();
    let before = runner.readback_primary(&captured).unwrap();
    let stamp = captured
        .report
        .presented_packet(RenderFrameTarget::Image(target))
        .unwrap()
        .captured_time();
    assert!(at(&before, Vec2::new(-5.7, 2.0))[0] > 180);
    assert_eq!(at(&before, Vec2::new(-3.6, 2.0)), BLACK);
    assert!(at(&before, Vec2::new(5.0, 2.0))[0] > 240);
    assert_eq!(at(&before, Vec2::new(6.5, 2.0)), BLACK);
    for point in [mesh, multi] {
        let [r, g, _, _] = at(&before, point);
        assert!(r > 100 && g > 100);
    }
    assert!(at(&before, particle)[0] > 240);
    drop(captured);

    edit(&mut runner, |world| {
        for sprite in sprites {
            world.entity_mut(sprite).insert(ChildOf(new_parent));
        }
        world.spawn((FloatingOrigin3d, Transform::from_xy(2048.0, 0.0)));
    });
    assert!(matches!(
        runner
            .runtime_mut()
            .request_control(RuntimeControl::StepFixedTick),
        RuntimeControlRequestResult::Accepted(_)
    ));
    let retained = runner.step(Duration::ZERO).unwrap();
    assert_eq!(
        runner
            .runtime()
            .world()
            .resource::<WorldOriginOffset3d>()
            .generation,
        1
    );
    assert_eq!(
        retained
            .report
            .presented_packet(RenderFrameTarget::Image(target))
            .unwrap()
            .captured_time(),
        stamp
    );
    assert_eq!(runner.readback_primary(&retained).unwrap(), before);
    drop(retained);

    let fresh = runner.step(Duration::ZERO).unwrap();
    let pixels = runner.readback_primary(&fresh).unwrap();
    for point in [mesh, multi, particle] {
        assert_eq!(at(&pixels, point), [255, 0, 0, 255]);
    }
    assert_eq!(at(&pixels, particle + Vec2::X * 0.4), [255; 4]);
    drop(fresh);
    runner.renderer_mut().check_errors().unwrap();
    runner.finish().unwrap();
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn sideways_joint_blends_with_a_full_rank_joint_on_the_gpu() {
    let (mut app, target) = fixture();
    let world = app.world_mut().unwrap();
    world.spawn(camera(target, Color::BLACK));
    let vertices = [
        Vec2::new(-1.0, -1.0),
        Vec2::new(1.0, -1.0),
        Vec2::new(1.0, 1.0),
        Vec2::new(-1.0, 1.0),
    ]
    .map(|position| Mesh2dVertex {
        position,
        uv: (position + Vec2::ONE) * 0.5,
        color: [1.0; 4],
    });
    let geometry = add_asset(
        world,
        Mesh2dAsset::new_skinned(
            vertices.into(),
            vec![0, 1, 2, 0, 2, 3],
            vec![
                SkinWeight2d {
                    joints: [0, 1, 0, 0],
                    weights: [0.5, 0.5, 0.0, 0.0]
                };
                4
            ],
        )
        .unwrap(),
    )
    .unwrap();
    let sideways = world
        .spawn((
            Bone2d::default(),
            Transform::from_rotation(Quat::from_xyzw(0.5, 0.5, 0.5, 0.5)),
        ))
        .id();
    let straight = world.spawn(Bone2d::default()).id();
    world.spawn((
        Mesh2d::new(geometry),
        MeshSkin2d::default(),
        Skeleton2d {
            joints: vec![sideways.into(), straight.into()],
        },
    ));
    let mut runner = runner(app, target);
    let frame = runner.step(STEP).unwrap();
    let pixels = runner.readback_primary(&frame).unwrap();
    assert_eq!(at(&pixels, Vec2::ZERO), [255; 4]);
    assert_eq!(at(&pixels, Vec2::X * 0.75), BLACK);
    drop(frame);
    runner.renderer_mut().check_errors().unwrap();
    runner.finish().unwrap();
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn collapsed_gpu_emitter_advances_world_particles_and_defers_new_births() {
    let (mut app, target) = fixture();
    let world = app.world_mut().unwrap();
    world.spawn(camera(target, Color::BLACK));
    let moving = world
        .spawn((
            GpuParticleEmitter2d {
                speed_min: 4.0,
                speed_max: 4.0,
                direction: Vec2::X,
                spread_radians: 0.0,
                ..stationary_particle()
            },
            Transform::from_xy(-2.0, 0.0),
        ))
        .id();
    let local_pos = Vec2::X * 4.0;
    let local = world
        .spawn((
            GpuParticleEmitter2d {
                local_space: true,
                ..stationary_particle()
            },
            Transform::from_xy(local_pos.x, 0.0),
        ))
        .id();
    let newborn_pos = Vec2::X * 6.0;
    let newborn = world
        .spawn((
            stationary_particle(),
            Transform::from_xy(newborn_pos.x, 0.0).with_scale(Vec2::X.extend(1.0)),
        ))
        .id();

    let mut runner = runner(app, target);
    let frame = runner.step_frames(5, STEP).unwrap();
    let before = runner.readback_primary(&frame).unwrap();
    assert!(at(&before, Vec2::X * -1.75)[0] > 240);
    assert!(at(&before, local_pos)[0] > 240);
    assert_eq!(at(&before, newborn_pos), BLACK);
    drop(frame);
    edit(&mut runner, |world| {
        for entity in [moving, local] {
            world.get_mut::<Transform>(entity).unwrap().scale.y = 0.0;
        }
    });
    let frame = runner.step_frames(32, STEP).unwrap();
    let after = runner.readback_primary(&frame).unwrap();
    assert!(at(&after, Vec2::X * 0.25)[0] > 240);
    for point in [Vec2::X * -1.75, local_pos, newborn_pos] {
        assert_eq!(at(&after, point), BLACK);
    }
    drop(frame);
    edit(&mut runner, |world| {
        world.get_mut::<Transform>(newborn).unwrap().scale.y = 1.0
    });
    let frame = runner.step(STEP).unwrap();
    assert!(at(&runner.readback_primary(&frame).unwrap(), newborn_pos)[0] > 240);
    drop(frame);
    runner.renderer_mut().check_errors().unwrap();
    runner.finish().unwrap();
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn gpu_origin_shift_rounds_the_combined_birth_origin_once() {
    use nara_core::Vec3;
    use nara_scene::spatial::WorldOriginRebasePoses3d;

    for (born, moved, anchor, expected_world, visible_x) in [
        (1.0, 3.0, 16_777_220.0, -16_777_218.0, 2.0),
        (
            33_554_432.0,
            -2_f32.powi(-20),
            -33_554_436.0,
            67_108_872.0,
            8.0,
        ),
    ] {
        let (mut app, target) = fixture();
        let world = app.world_mut().unwrap();
        let camera_entity = world
            .spawn((camera(target, Color::BLACK), Transform::from_xy(born, 0.0)))
            .id();
        let emitter = world
            .spawn((stationary_particle(), Transform::from_xy(born, 0.0)))
            .id();
        let mut runner = runner(app, target);
        let frame = runner.step_frames(5, STEP).unwrap();
        assert_eq!(
            at(&runner.readback_primary(&frame).unwrap(), Vec2::ZERO),
            [255; 4]
        );
        drop(frame);

        edit(&mut runner, |world| {
            world.get_mut::<Transform>(emitter).unwrap().translation.x = moved;
            world
                .get_mut::<GpuParticlePlayback>(emitter)
                .unwrap()
                .pause();
            world.spawn((FloatingOrigin3d, Transform::from_xy(anchor, 0.0)));
        });
        let frame = runner.step(Duration::ZERO).unwrap();
        let pixels = runner.readback_primary(&frame).unwrap();
        let world = runner.runtime().world();
        assert_eq!(world.resource::<WorldOriginOffset3d>().generation, 1);
        let poses = world.resource::<WorldOriginRebasePoses3d>();
        let exact = poses.translate_position(emitter, Vec3::X * born, Vec3::ZERO);
        assert_eq!(exact.x, expected_world);
        let camera_x = world.get::<Transform>(camera_entity).unwrap().translation.x;
        assert_eq!(expected_world - camera_x, visible_x);
        let row = &pixels[(HEIGHT as usize / 2 * WIDTH as usize * 4)..];
        let lit_columns = row
            .as_chunks::<4>()
            .0
            .iter()
            .take(WIDTH as usize)
            .enumerate()
            .filter_map(|(column, rgba)| (rgba[0] > 240).then_some(column))
            .collect::<Vec<_>>();
        assert_eq!(
            at(&pixels, Vec2::X * visible_x),
            [255; 4],
            "birth {born}, rebase anchor {anchor}, camera x {camera_x}, lit columns {lit_columns:?}"
        );
        assert_eq!(at(&pixels, Vec2::ZERO), BLACK);
        drop(frame);
        runner.renderer_mut().check_errors().unwrap();
        runner.finish().unwrap();
    }
}
