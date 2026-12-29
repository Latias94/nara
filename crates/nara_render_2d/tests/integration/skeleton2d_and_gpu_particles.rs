use std::{f32::consts::FRAC_PI_2, path::PathBuf, time::Duration};

use nara_app::{App, RuntimeTimeSettings};
use nara_asset::{AssetPlugin, Handle, add_asset};
use nara_core::{Affine2, Color, RenderLayerMask, Vec2};
use nara_ecs::{Component, Entity, World, bevy_ecs::entity_disabling::Disabled};
use nara_picking::{RayPickQuery2d, pick_mesh_2d};
use nara_render_2d::{
    Bone2d, Camera, CanvasGroup2d, ClipMask2d, FlatViewPlugin, GpuParticleEmitter2d,
    GpuParticlePlayback, GpuParticleSpawnShape2d, MeshSkin2d, Pickable2d, RenderLayers, Skeleton2d,
    SkinWeight2d,
    camera::ParallaxLayer2d,
    gpu::SpriteTilePass,
    lighting::{LightOccluder2d, LightShadow2d, Lighting2d, PointLight2d, SpotLight2d},
    material::AlphaMode,
    mesh2d::{Mesh2d, Mesh2dAsset, Mesh2dPlugin, Mesh2dVertex},
    sprite::{Sprite, TextureRegion},
    sprite_render::SpriteRenderPlugin,
};
use nara_render_core::{
    Extent2d, NormalizedViewport, PostProcessMode, RenderFrameTarget, RenderImage2d,
    RenderImagePacket, RenderImageTargets, RenderPlugin, RenderTarget,
    gpu::{
        GpuContext, RenderFrameOutput, RenderPass, RenderPassContext, Renderer, WgpuRenderError,
        readback_rgba8,
    },
    graph::PassId,
    image::{ImageAsset, ImageColorSpace, ImageExtent, ImageFormat, ImagePreparePlugin},
};
use nara_render_host::{
    OffscreenRunner, OffscreenRunnerConfig, OffscreenRunnerError, render_offscreen_frame,
};
use nara_scene::spatial::{ChildOf, SpatialPlugin, Transform};

const WIDTH: u32 = 512;
const HEIGHT: u32 = 320;
const VIEW_HEIGHT: f32 = 16.0;
const SCALE: f32 = HEIGHT as f32 / VIEW_HEIGHT;
const STEP: Duration = Duration::from_millis(16);
const BLACK: [u8; 4] = [0, 0, 0, 255];

fn fixture() -> (App, RenderImagePacket) {
    let mut app = App::new();
    app.add_plugins((
        AssetPlugin,
        SpatialPlugin,
        RenderPlugin::default(),
        FlatViewPlugin,
        ImagePreparePlugin,
        Mesh2dPlugin,
        SpriteRenderPlugin,
    ))
    .unwrap();
    let target = RenderImagePacket::new(
        RenderImage2d::allocate_handle().unwrap(),
        Extent2d::new(WIDTH, HEIGHT).unwrap(),
    )
    .unwrap()
    .with_post_process_mode(PostProcessMode::Disabled);
    (app, target)
}

fn camera(target: RenderImagePacket, clear: Color) -> Camera {
    Camera::default()
        .with_target(RenderTarget::Image(target.image()))
        .try_with_projection(nara_render_data::CameraProjection::Orthographic {
            height: VIEW_HEIGHT,
            zoom: 1.0,
            near: 0.1,
            far: 1000.0,
        })
        .unwrap()
        .with_clear_color(clear)
}

fn runner(app: App, target: RenderImagePacket) -> OffscreenRunner {
    let gpu = OffscreenRunner::request_gpu(
        Some(if cfg!(target_os = "macos") {
            wgpu::Backends::METAL
        } else {
            wgpu::Backends::VULKAN
        }),
        None,
    )
    .unwrap();
    let adapter = gpu.adapter().get_info();
    assert_eq!(
        adapter.backend,
        if cfg!(target_os = "macos") {
            wgpu::Backend::Metal
        } else {
            wgpu::Backend::Vulkan
        }
    );
    eprintln!(
        "{:?} adapter: {} ({})",
        adapter.backend, adapter.name, adapter.driver_info
    );
    let mut config = OffscreenRunnerConfig {
        warmup_frames: 3,
        assert_zero_steady_allocations: true,
        ..Default::default()
    };
    // Software Vulkan compiles the whole static/skinned pipeline matrix on frame one.
    if adapter.device_type == wgpu::DeviceType::Cpu {
        config.gpu_timeout = Duration::from_secs(120);
        config.readback_timeout = Duration::from_secs(120);
    }
    OffscreenRunner::new(gpu, app, Some(target), config).unwrap()
}

fn edit(runner: &mut OffscreenRunner, edit: impl FnOnce(&mut World)) {
    let result = runner
        .runtime_mut()
        .with_driver_scope(|scope| scope.with_world_mut(edit))
        .unwrap();
    assert!(result.post_operation_fault.is_none());
}

fn capture(runner: &OffscreenRunner, output: &RenderFrameOutput, name: &str) {
    if let Some(directory) = std::env::var_os("NARA_WAVE11D_CAPTURE_DIR") {
        runner
            .write_primary_png(output, PathBuf::from(directory).join(name))
            .unwrap();
    }
}

fn raster(center_x: f32, scale: f32, world: Vec2) -> Vec2 {
    Vec2::new(
        center_x + world.x * scale,
        HEIGHT as f32 / 2.0 - world.y * scale,
    )
}

fn pixel(pixels: &[u8], position: Vec2) -> [u8; 4] {
    let offset = (position.y as u32 * WIDTH + position.x as u32) as usize * 4;
    pixels[offset..offset + 4].try_into().unwrap()
}

fn at(pixels: &[u8], world: Vec2) -> [u8; 4] {
    pixel(pixels, raster(WIDTH as f32 / 2.0, SCALE, world))
}

fn texture(world: &mut World, pixels: &[[u8; 4]]) -> Handle<ImageAsset> {
    add_asset(
        world,
        ImageAsset::new(
            ImageExtent::new(pixels.len() as u32, 1),
            ImageFormat::Rgba8,
            ImageColorSpace::Linear,
            pixels.as_flattened().to_vec(),
        )
        .unwrap(),
    )
    .unwrap()
}

fn assert_no_allocations(output: &RenderFrameOutput) {
    let work = output.report.work;
    assert_eq!(
        (work.created_buffer_calls, work.created_texture_calls),
        (0, 0)
    );
}

fn assert_mesh_pick(
    runner: &OffscreenRunner,
    output: &RenderFrameOutput,
    target: RenderImagePacket,
    position: Vec2,
    expected: Option<Entity>,
) {
    let world = runner.runtime().world();
    let presented = output
        .report
        .presented_packet(RenderFrameTarget::Image(target))
        .unwrap();
    let hit = RayPickQuery2d::pick_presented_pointer(
        world,
        RenderTarget::Image(target.image()),
        presented.presentation_stamp(),
        presented.views()[0].id,
        raster(WIDTH as f32 / 2.0, SCALE, position),
    );
    assert_eq!(
        hit.map(|hit| hit.entity),
        expected,
        "presented at {position}"
    );
    assert_eq!(
        pick_mesh_2d(world, position, RenderLayers::DEFAULT),
        expected,
        "world at {position}"
    );
}

fn arm_asset() -> Mesh2dAsset {
    let mut vertices = Vec::new();
    let mut weights = Vec::new();
    let mut indices = Vec::new();
    for (column, x) in [0.0, 1.65, 2.0, 2.35, 3.4, 4.6].into_iter().enumerate() {
        let weight = match column {
            0 | 1 => SkinWeight2d::rigid(0),
            2 => SkinWeight2d {
                joints: [0, 1, 0, 0],
                weights: [0.5, 0.5, 0.0, 0.0],
            },
            _ => SkinWeight2d::rigid(1),
        };
        for (y, v) in [(-0.4, 1.0), (0.4, 0.0)] {
            vertices.push(Mesh2dVertex {
                position: Vec2::new(x, y),
                uv: Vec2::new(x / 4.6, v),
                color: [0.90, 0.75 - x * 0.035, 0.61, 1.0],
            });
            weights.push(weight);
        }
        if column > 0 {
            let i = (2 * column - 2) as u32;
            indices.extend([i, i + 2, i + 1, i + 1, i + 2, i + 3]);
        }
    }
    let mesh = Mesh2dAsset::new_skinned(vertices, indices, weights).unwrap();
    Mesh2dAsset::from_cooked(&mesh.encode_cooked().unwrap()).unwrap()
}

fn spawn_arm(
    world: &mut World,
    mesh: Handle<Mesh2dAsset>,
    normal: Handle<ImageAsset>,
    origin: Vec2,
) -> (Entity, Entity) {
    let host = world
        .spawn((
            Mesh2d {
                alpha_mode: AlphaMode::Opaque,
                ..Mesh2d::new(mesh)
            },
            MeshSkin2d {
                normal_map: Some(normal.into()),
                ..Default::default()
            },
            Transform::from_translation(origin.extend(0.0)),
            Pickable2d,
        ))
        .id();
    let base = world.spawn((Bone2d::default(), ChildOf(host))).id();
    let elbow = world
        .spawn((
            Bone2d::new(Affine2::from_translation(Vec2::new(-2.0, 0.0))),
            Transform::from_xy(2.0, 0.0),
            ChildOf(base),
        ))
        .id();
    world.entity_mut(host).insert(Skeleton2d {
        joints: vec![base.into(), elbow.into()],
    });
    (host, elbow)
}

fn weighted_triangle(
    positions: [Vec2; 3],
    uv: [Vec2; 3],
    weights: [SkinWeight2d; 3],
) -> Mesh2dAsset {
    let vertices = positions
        .into_iter()
        .zip(uv)
        .map(|(position, uv)| Mesh2dVertex {
            position,
            uv,
            color: [1.0; 4],
        })
        .collect();
    Mesh2dAsset::new_skinned(vertices, vec![0, 1, 2], weights.to_vec()).unwrap()
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn skinned_pick_matches_raster_at_cancelling_bone_translations() {
    let (mut app, target) = fixture();
    let world = app.world_mut().unwrap();
    world.spawn(camera(target, Color::BLACK));
    let weight = SkinWeight2d {
        joints: [0, 1, 0, 0],
        weights: [0.5, 0.5, 0.0, 0.0],
    };
    let mesh = add_asset(
        world,
        weighted_triangle(
            [
                Vec2::new(1.0, -1.0),
                Vec2::new(3.0, -1.0),
                Vec2::new(1.0, 1.0),
            ],
            [Vec2::ZERO; 3],
            [weight; 3],
        ),
    )
    .unwrap();
    let positive = world
        .spawn((Bone2d::default(), Transform::from_xy(16_777_216.0, 0.0)))
        .id();
    let negative = world
        .spawn((Bone2d::default(), Transform::from_xy(-16_777_216.0, 0.0)))
        .id();
    let host = world
        .spawn((
            Mesh2d::new(mesh),
            MeshSkin2d::default(),
            Skeleton2d {
                joints: vec![positive.into(), negative.into()],
            },
            Pickable2d,
        ))
        .id();
    let mut runner = runner(app, target);
    let output = runner.step(STEP).unwrap();
    let pixels = runner.readback_primary(&output).unwrap();
    for (position, expected) in [
        (Vec2::new(0.85, 0.0), None),
        (Vec2::new(1.15, 0.0), Some(host)),
    ] {
        assert_eq!(at(&pixels, position) != BLACK, expected.is_some());
        assert_mesh_pick(&runner, &output, target, position, expected);
    }
    drop(output);
    runner.finish().unwrap();
}

#[derive(Component)]
struct DisabledRig;

#[test]
#[ignore = "requires a native WGPU adapter"]
fn weighted_joint_disabling_matches_picking_and_ignores_missing_palette_holes() {
    let (mut app, target) = fixture();
    let world = app.world_mut().unwrap();
    world.register_disabling_component::<DisabledRig>();
    world.spawn(camera(target, Color::BLACK));
    let mesh = add_asset(
        world,
        weighted_triangle(
            [Vec2::new(-1.0, -1.0), Vec2::new(1.0, -1.0), Vec2::Y],
            [Vec2::ZERO; 3],
            [SkinWeight2d {
                joints: [2, 0, u16::MAX, 1],
                weights: [1.0, 0.0, 0.0, 0.0],
            }; 3],
        ),
    )
    .unwrap();
    let unused = world.spawn(Bone2d::default()).id();
    let weighted = world.spawn(Bone2d::default()).id();
    let host = world
        .spawn((
            Mesh2d::new(mesh),
            MeshSkin2d::default(),
            Skeleton2d {
                joints: vec![unused.into(), unused.into(), weighted.into()],
            },
            Pickable2d,
        ))
        .id();
    let mut runner = runner(app, target);
    let check = |runner: &mut OffscreenRunner, expected: Option<Entity>| {
        let output = runner.step(STEP).unwrap();
        let pixels = runner.readback_primary(&output).unwrap();
        assert_eq!(at(&pixels, Vec2::ZERO) != BLACK, expected.is_some());
        assert_mesh_pick(runner, &output, target, Vec2::ZERO, expected);
    };
    check(&mut runner, Some(host));
    edit(&mut runner, |world| {
        world.entity_mut(weighted).insert(DisabledRig);
    });
    check(&mut runner, None);
    edit(&mut runner, |world| {
        world.entity_mut(weighted).remove::<DisabledRig>();
        world.entity_mut(weighted).insert(Disabled);
        world.despawn(unused);
    });
    check(&mut runner, Some(host));
    edit(&mut runner, |world| {
        world.despawn(weighted);
    });
    check(&mut runner, None);
    runner.finish().unwrap();
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn translation_shear_rebuilds_normal_basis_with_mirrored_and_degenerate_uvs() {
    let (mut app, target) = fixture();
    let world = app.world_mut().unwrap();
    world.spawn((
        camera(target, Color::BLACK),
        Lighting2d {
            ambient: Color::rgb(0.02, 0.02, 0.02),
        },
    ));
    let positions = [Vec2::ZERO, Vec2::new(3.0, 0.0), Vec2::new(-2.0, 1.5)];
    let weights = [
        SkinWeight2d::rigid(0),
        SkinWeight2d::rigid(1),
        SkinWeight2d::rigid(0),
    ];
    let normal_uv = [Vec2::Y, Vec2::ONE, Vec2::ZERO];
    let mirrored_uv = [Vec2::ZERO, Vec2::X, Vec2::Y];
    let collinear_uv = [Vec2::ZERO, Vec2::new(1.0, 0.3), Vec2::new(0.5, 0.15)];
    let [standard, mirrored, degenerate] = [normal_uv, mirrored_uv, collinear_uv]
        .map(|uv| add_asset(world, weighted_triangle(positions, uv, weights)).unwrap());
    let along_u = texture(world, &[[255, 128, 128, 255]]);
    let against_v = texture(world, &[[128, 255, 128, 255]]);
    let stationary = world.spawn(Bone2d::default()).id();
    let shifted = world
        .spawn((Bone2d::default(), Transform::from_xy(-3.0, 3.0)))
        .id();
    let host = world
        .spawn((
            Mesh2d::new(standard),
            MeshSkin2d {
                normal_map: Some(along_u.into()),
                ..Default::default()
            },
            Skeleton2d {
                joints: vec![stationary.into(), shifted.into()],
            },
        ))
        .id();
    let sample = Vec2::new(-0.65, 1.45);
    let light = world
        .spawn((
            PointLight2d {
                color: Color::WHITE,
                intensity: 2.9,
                radius: 4.0,
            },
            Transform::from_translation((sample + Vec2::Y).extend(0.0)),
        ))
        .id();
    let mut runner = runner(app, target);
    for (mesh, normal, light_offset, bright) in [
        (standard, along_u, Vec2::Y, true),
        (standard, against_v, -Vec2::X, true),
        (mirrored, against_v, -Vec2::X, false),
        (degenerate, along_u, Vec2::X, true),
    ] {
        edit(&mut runner, |world| {
            world.get_mut::<Mesh2d>(host).unwrap().mesh = mesh;
            world.get_mut::<MeshSkin2d>(host).unwrap().normal_map = Some(normal.into());
            world
                .get_mut::<Transform>(light)
                .unwrap()
                .set_xy(sample + light_offset);
        });
        runner.warm_up_again(1);
        let output = runner.step(STEP).unwrap();
        let rendered = at(&runner.readback_primary(&output).unwrap(), sample);
        assert!(
            if bright {
                rendered[0] > 185
            } else {
                rendered[0] < 80
            },
            "expected bright={bright} with light at {light_offset}, got {rendered:?}"
        );
        if light_offset == Vec2::Y {
            capture(&runner, &output, "skeleton2d_translation_shear.png");
        }
    }
    runner.finish().unwrap();
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn skinned_strip_bends_picks_and_rotates_normals_within_a_canvas_group() {
    let (mut app, target) = fixture();
    let world = app.world_mut().unwrap();
    world.spawn((
        camera(target, Color::rgb(0.008, 0.013, 0.023)),
        Lighting2d {
            ambient: Color::rgb(0.035, 0.035, 0.035),
        },
    ));
    let mesh = add_asset(world, arm_asset()).unwrap();
    let normal = texture(world, &[[251, 128, 149, 255]]);
    let reversed = texture(world, &[[4, 128, 149, 255]]);
    let rest_origin = Vec2::new(-6.5, -2.2);
    let initial_origin = Vec2::new(1.0, -2.2);
    let bent_origin = Vec2::new(1.5, -1.8);
    let (rest_arm, _) = spawn_arm(world, mesh, normal, rest_origin);
    let (arm, elbow) = spawn_arm(world, mesh, normal, initial_origin);
    let group = world
        .spawn((
            CanvasGroup2d::default(),
            ClipMask2d {
                size: Vec2::new(5.6, 6.2),
                corner_radius: 0.36,
                inverted: false,
            },
            Transform::from_translation((initial_origin + Vec2::new(2.0, 0.4)).extend(0.0)),
        ))
        .id();
    world
        .entity_mut(arm)
        .insert((ChildOf(group), Transform::from_xy(-2.0, -0.4)));
    world.spawn((
        PointLight2d {
            color: Color::rgb(1.0, 0.65, 0.38),
            intensity: 1.9,
            radius: 6.0,
        },
        Transform::from_xy(-0.3, -2.2),
    ));
    let light_position = Vec2::new(bent_origin.x + 2.0, 3.4);
    world.spawn((
        PointLight2d {
            color: Color::rgb(1.0, 0.15, 0.0),
            intensity: 3.5,
            radius: 10.0,
        },
        LightShadow2d {
            source_radius: 0.25,
            ..Default::default()
        },
        Transform::from_translation(light_position.extend(0.0)),
    ));
    world.spawn((
        SpotLight2d {
            color: Color::rgb(0.0, 0.68, 1.0),
            intensity: 3.4,
            radius: 10.0,
            direction: -Vec2::Y,
            ..Default::default()
        },
        LightShadow2d {
            source_radius: 0.25,
            ..Default::default()
        },
        Transform::from_translation(light_position.extend(0.0)),
    ));
    let mut runner = runner(app, target);
    let rest = runner.step_frames(4, STEP).unwrap();
    let rest_pixels = runner.readback_primary(&rest).unwrap();
    let background = at(&rest_pixels, Vec2::new(9.0, 0.0));
    let straight_tip = initial_origin + Vec2::new(3.8, 0.0);
    let bent_tip = bent_origin + Vec2::new(2.0, 1.45);
    assert_ne!(at(&rest_pixels, straight_tip), background);
    assert_eq!(at(&rest_pixels, bent_tip), background);
    assert_mesh_pick(&runner, &rest, target, straight_tip, Some(arm));
    assert_mesh_pick(&runner, &rest, target, bent_tip, None);
    drop(rest);

    edit(&mut runner, |world| {
        world.get_mut::<Transform>(elbow).unwrap().rotation =
            nara_core::Quat::from_rotation_z(FRAC_PI_2);
        world.get_mut::<Transform>(group).unwrap().translation +=
            (bent_origin - initial_origin).extend(0.0);
    });
    let bent = runner.step(STEP).unwrap();
    assert_no_allocations(&bent);
    let bent_pixels = runner.readback_primary(&bent).unwrap();
    let facing = at(&bent_pixels, bent_tip);
    assert!(
        facing[0] > 150 && facing[2] > 130,
        "bent normals face both lights: {facing:?}"
    );
    assert_eq!(at(&bent_pixels, straight_tip), background);
    assert_mesh_pick(&runner, &bent, target, straight_tip, None);
    assert_mesh_pick(&runner, &bent, target, bent_tip, Some(arm));
    assert_mesh_pick(
        &runner,
        &bent,
        target,
        bent_origin + Vec2::new(0.6, 0.0),
        Some(arm),
    );
    assert_mesh_pick(
        &runner,
        &bent,
        target,
        rest_origin + Vec2::new(3.8, 0.0),
        Some(rest_arm),
    );
    drop(bent);

    edit(&mut runner, |world| {
        world.get_mut::<MeshSkin2d>(arm).unwrap().normal_map = Some(reversed.into());
    });
    runner.warm_up_again(1);
    let away = runner.step(STEP).unwrap();
    let away = at(&runner.readback_primary(&away).unwrap(), bent_tip);
    assert!(
        facing[0].saturating_sub(away[0]) > 70,
        "point light {facing:?} vs {away:?}"
    );
    assert!(
        facing[2].saturating_sub(away[2]) > 70,
        "spot light {facing:?} vs {away:?}"
    );

    let mut blocker = None;
    edit(&mut runner, |world| {
        world.get_mut::<MeshSkin2d>(arm).unwrap().normal_map = Some(normal.into());
        blocker = Some(
            world
                .spawn((
                    LightOccluder2d {
                        half_extents: Vec2::new(0.75, 0.28),
                    },
                    Transform::from_xy(bent_tip.x, 1.5),
                ))
                .id(),
        );
    });
    runner.warm_up_again(3);
    let shadow = runner.step_frames(4, STEP).unwrap();
    let shadow = at(&runner.readback_primary(&shadow).unwrap(), bent_tip);
    assert!(
        facing[0].saturating_sub(shadow[0]) > 75,
        "JFA shadow {shadow:?} vs {facing:?}"
    );
    assert!(
        facing[2].saturating_sub(shadow[2]) > 70,
        "JFA shadow {shadow:?} vs {facing:?}"
    );

    edit(&mut runner, |world| {
        world.despawn(blocker.unwrap());
        world.get_mut::<CanvasGroup2d>(group).unwrap().opacity = 0.55;
        world.get_mut::<ClipMask2d>(group).unwrap().size.y = 3.7;
    });
    let masked_tip = bent_origin + Vec2::new(2.0, 2.48);
    assert_ne!(at(&bent_pixels, masked_tip), background);
    // The partial opacity gives this group an offscreen attachment. Warm the new graph once.
    runner.warm_up_again(2);
    drop(runner.step_frames(2, STEP).unwrap());
    for frame in 0..8 {
        edit(&mut runner, |world| {
            world.get_mut::<Transform>(elbow).unwrap().rotation =
                nara_core::Quat::from_rotation_z(FRAC_PI_2 - 0.04 * (1 - frame % 2) as f32);
        });
        let steady = runner.step(STEP).unwrap();
        assert_no_allocations(&steady);
        if frame == 7 {
            let pixels = runner.readback_primary(&steady).unwrap();
            let faded = at(&pixels, bent_tip);
            assert!(
                faded[0] > 100 && faded[0] + 20 < facing[0],
                "canvas opacity {faded:?} vs {facing:?}"
            );
            assert_eq!(at(&pixels, masked_tip), background);
            capture(&runner, &steady, "skeleton2d_deform.png");
        }
    }
    runner.renderer_mut().check_errors().unwrap();
    runner.finish().unwrap();
}

fn particle_allocations(runner: &OffscreenRunner) -> Option<Vec<(String, u64, u64)>> {
    particle_allocations_on(runner.renderer().context())
}

fn particle_allocations_on(gpu: &GpuContext) -> Option<Vec<(String, u64, u64)>> {
    let report = gpu.device().generate_allocator_report()?;
    let mut allocations: Vec<_> = report
        .allocations
        .into_iter()
        .filter(|alloc| alloc.name.starts_with("nara_gpu_particles_2d_"))
        .map(|alloc| (alloc.name, alloc.offset, alloc.size))
        .collect();
    allocations.sort_unstable();
    Some(allocations)
}

fn cloud(pixels: &[u8]) -> (usize, f32) {
    let (mut count, mut sum_y) = (0, 0);
    for (i, p) in pixels.as_chunks::<4>().0.iter().enumerate() {
        if p[2] > 16 {
            count += 1;
            sum_y += i / WIDTH as usize;
        }
    }
    (count, sum_y as f32 / count.max(1) as f32)
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn gpu_particle_burst_advects_over_ten_thousand_particles_without_steady_allocations() {
    let (mut app, target) = fixture();
    let world = app.world_mut().unwrap();
    world.spawn(camera(target, Color::BLACK));
    let emitter = GpuParticleEmitter2d {
        max_particles: 50_003,
        initial_burst: 14_321,
        one_shot: true,
        emission_rate: 50_000.0,
        lifetime_min: 0.62,
        lifetime_max: 0.62,
        speed_min: 0.0,
        speed_max: 0.7,
        spread_radians: std::f32::consts::TAU,
        gravity: Vec2::new(0.0, -45.0),
        drag: 0.05,
        radial_accel: 2.6,
        tangential_accel: 1.1,
        start_size: 1.0 / SCALE,
        end_size: 1.0 / SCALE,
        start_color: Color::rgba(0.02, 0.92, 1.0, 0.9),
        end_color: Color::rgba(0.66, 0.05, 1.0, 0.22),
        shape: GpuParticleSpawnShape2d::Circle {
            radius: 4.75,
            ring_only: false,
        },
        seed: 511,
        ..Default::default()
    };
    let entity = world
        .spawn((emitter.clone(), Transform::from_xy(0.0, 2.0)))
        .id();
    let dt = Duration::from_millis(40);
    let mut runner = runner(app, target);
    let stopped = runner.step_frames(3, Duration::ZERO).unwrap();
    let empty = runner.readback_primary(&stopped).unwrap();
    assert_eq!(cloud(&empty).0, 0);
    drop(stopped);
    let allocations = particle_allocations(&runner);
    if let Some(allocations) = &allocations {
        assert_eq!(allocations.len(), 5);
        assert!(
            allocations
                .iter()
                .any(|(name, _, size)| name.ends_with("_state") && *size >= 50_003 * 32)
        );
    }

    let birth = runner.step(dt).unwrap();
    assert_no_allocations(&birth);
    assert_eq!(birth.report.draw_calls(RenderFrameTarget::Image(target)), 1);
    let initial = runner.readback_primary(&birth).unwrap();
    let (count, start_y) = cloud(&initial);
    // At birth a quad is one pixel wide, so distinct covered samples give a lower bound on births.
    assert!(
        (10_001..=emitter.initial_burst as usize).contains(&count),
        "burst covers {count} pixels"
    );
    drop(birth);
    let same_frame = runner.render_current().unwrap();
    assert_eq!(runner.readback_primary(&same_frame).unwrap(), initial);
    let draw_only_writes = same_frame.report.work.issued_buffer_write_calls;
    drop(same_frame);

    let mut fallen = Vec::new();
    for frame in 0..8 {
        let steady = runner.step(dt).unwrap();
        assert_no_allocations(&steady);
        assert_eq!(particle_allocations(&runner), allocations);
        if frame == 7 {
            fallen = runner.readback_primary(&steady).unwrap();
            let (count, y) = cloud(&fallen);
            assert!(
                count > 10_000 && y > start_y + 45.0,
                "cloud has {count} pixels at Y={y}, born at Y={start_y}"
            );
            capture(&runner, &steady, "gpu_particles_2d.png");
        }
    }
    let paused = runner.step_frames(3, Duration::ZERO).unwrap();
    assert_eq!(runner.readback_primary(&paused).unwrap(), fallen);
    drop(paused);
    edit(&mut runner, |world| {
        world
            .get_mut::<GpuParticlePlayback>(entity)
            .unwrap()
            .pause()
    });
    let paused = runner.step_frames(3, dt).unwrap();
    assert_eq!(runner.readback_primary(&paused).unwrap(), fallen);
    drop(paused);
    edit(&mut runner, |world| {
        world.get_mut::<GpuParticleEmitter2d>(entity).unwrap().seed += 1;
    });
    let reseeded = runner.step(dt).unwrap();
    assert_eq!(runner.readback_primary(&reseeded).unwrap(), fallen);
    assert_eq!(particle_allocations(&runner), allocations);
    drop(reseeded);
    edit(&mut runner, |world| {
        world.get_mut::<GpuParticlePlayback>(entity).unwrap().play();
        world.entity_mut(entity).insert(Disabled);
    });
    let disabled = runner.step_frames(9, dt).unwrap();
    assert_eq!(runner.readback_primary(&disabled).unwrap(), empty);
    assert_eq!(particle_allocations(&runner), allocations);
    drop(disabled);
    edit(&mut runner, |world| {
        world.entity_mut(entity).remove::<Disabled>();
        world
            .get_mut::<GpuParticlePlayback>(entity)
            .unwrap()
            .pause();
    });
    let enabled = runner.step(dt).unwrap();
    assert_eq!(runner.readback_primary(&enabled).unwrap(), fallen);
    assert_eq!(particle_allocations(&runner), allocations);
    drop(enabled);
    edit(&mut runner, |world| {
        world.get_mut::<GpuParticlePlayback>(entity).unwrap().play()
    });
    let resumed = runner.step(dt).unwrap();
    assert_ne!(runner.readback_primary(&resumed).unwrap(), empty);
    drop(resumed);
    let expired = runner.step_frames(10, dt).unwrap();
    assert_eq!(runner.readback_primary(&expired).unwrap(), empty);
    drop(expired);
    let drained = runner.step(dt).unwrap();
    assert_eq!(
        drained.report.work.issued_buffer_write_calls,
        draw_only_writes
    );
    assert_eq!(runner.readback_primary(&drained).unwrap(), empty);
    drop(drained);

    edit(&mut runner, |world| {
        world.get_mut::<GpuParticleEmitter2d>(entity).unwrap().seed = emitter.seed;
        world
            .get_mut::<GpuParticlePlayback>(entity)
            .unwrap()
            .restart()
    });
    let restarted = runner.step(dt).unwrap();
    assert_no_allocations(&restarted);
    assert_eq!(runner.readback_primary(&restarted).unwrap(), initial);
    assert_eq!(particle_allocations(&runner), allocations);
    drop(restarted);
    edit(&mut runner, |world| {
        world.entity_mut(entity).remove::<GpuParticleEmitter2d>();
        world.entity_mut(entity).insert(emitter);
    });
    runner.warm_up_again(1);
    let reattached = runner.step(dt).unwrap();
    assert_eq!(reattached.report.work.created_buffer_calls, 5);
    assert_eq!(runner.readback_primary(&reattached).unwrap(), initial);
    if let Some(reattached_allocations) = particle_allocations(&runner) {
        assert_eq!(reattached_allocations.len(), 5);
    }
    drop(reattached);
    edit(&mut runner, |world| {
        world.despawn(entity);
    });
    runner.runtime_mut().drive(dt).unwrap();
    runner.renderer_mut().poll_gpu().unwrap();
    if let Some(remaining) = particle_allocations(&runner) {
        assert!(remaining.is_empty());
    }
    let cleaned = runner.render_current().unwrap();
    assert_eq!(runner.readback_primary(&cleaned).unwrap(), empty);
    drop(cleaned);
    runner.renderer_mut().check_errors().unwrap();
    runner.finish().unwrap();
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn gpu_particles_obey_view_layers_canvas_clip_and_painter_order() {
    let (mut app, target) = fixture();
    let world = app.world_mut().unwrap();
    for (index, zoom) in [(0, 1.0), (1, 2.0)] {
        world.spawn(
            Camera {
                projection: nara_render_data::CameraProjection::Orthographic {
                    height: VIEW_HEIGHT,
                    zoom,
                    near: 0.1,
                    far: 1000.0,
                },
                render_layers: RenderLayers::layer(index),
                ..camera(target, Color::BLACK)
            }
            .with_order(i32::from(index))
            .with_viewport_clear(true)
            .with_normalized_viewport(
                NormalizedViewport::horizontal_split(u32::from(index), 2).unwrap(),
            ),
        );
    }
    let origin = Vec2::new(-2.0, 0.0);
    let atlas = texture(world, &[[255, 0, 0, 255], [0, 0, 255, 255]]);
    let group = world
        .spawn((
            CanvasGroup2d {
                opacity: 0.5,
                ..Default::default()
            },
            ClipMask2d {
                size: Vec2::splat(3.0),
                corner_radius: 0.5,
                inverted: false,
            },
            Transform::from_translation(origin.extend(0.0)),
            ParallaxLayer2d {
                offset: origin,
                factor: Vec2::ZERO,
            },
            RenderLayers::layer(0),
        ))
        .id();
    let single = GpuParticleEmitter2d {
        max_particles: 1,
        initial_burst: 1,
        one_shot: true,
        lifetime_min: 1.0,
        lifetime_max: 1.0,
        speed_min: 0.0,
        speed_max: 0.0,
        gravity: Vec2::ZERO,
        start_size: 4.0,
        end_size: 4.0,
        start_color: Color::WHITE,
        end_color: Color::WHITE,
        ..Default::default()
    };
    let local = world
        .spawn((
            GpuParticleEmitter2d {
                texture: Some(atlas.into()),
                uv_rect: TextureRegion::new(Vec2::new(0.06, 0.0), Vec2::new(0.38, 1.0)),
                local_space: true,
                layer: 1,
                layers: RenderLayerMask::layer(2),
                ..single.clone()
            },
            ChildOf(group),
            RenderLayers::layer(0),
        ))
        .id();
    world.spawn((
        Sprite::from_color(Vec2::splat(1.0), Color::rgb(0.0, 1.0, 0.0)),
        nara_scene::spatial::RenderOrder2d {
            sub_order: 1.0,
            ..Default::default()
        },
        ChildOf(group),
    ));
    let right_origin = Vec2::new(0.8, 0.0);
    world.spawn((
        Sprite::from_color(Vec2::splat(1.0), Color::rgb(0.0, 0.2, 0.0)),
        Transform::from_translation(right_origin.extend(0.0)),
        RenderLayers::layer(1),
    ));
    let world_space = world
        .spawn((
            GpuParticleEmitter2d {
                start_size: 1.0,
                end_size: 0.2,
                start_color: Color::rgba(0.0, 0.0, 1.0, 0.5),
                end_color: Color::rgba(0.0, 0.0, 1.0, 0.2),
                z_order: 1.0,
                alpha_mode: AlphaMode::Blend(nara_asset::BlendMode::Additive),
                layers: RenderLayerMask::layer(1),
                ..single
            },
            Transform::from_translation(right_origin.extend(0.0)),
            ParallaxLayer2d {
                offset: right_origin,
                factor: Vec2::splat(0.5),
            },
        ))
        .id();

    let left = |pixels: &[u8], x, y| pixel(pixels, raster(128.0, SCALE, Vec2::new(x, y)));
    let right = |pixels: &[u8], x, y| pixel(pixels, raster(384.0, 2.0 * SCALE, Vec2::new(x, y)));
    let mut runner = runner(app, target);
    let output = runner.step_frames(4, STEP).unwrap();
    assert_eq!(
        output.report.view_count(RenderFrameTarget::Image(target)),
        2
    );
    let pixels = runner.readback_primary(&output).unwrap();
    let local_color = left(&pixels, -2.0, 0.0);
    assert!(
        local_color[0].abs_diff(188) <= 2 && local_color[1] == 0 && local_color[2] < 8,
        "atlas and canvas {local_color:?}"
    );
    let atlas_edge = left(&pixels, -0.65, 0.0);
    assert!(
        atlas_edge[0].abs_diff(188) <= 2 && atlas_edge[2] == 0,
        "atlas edge must not sample the blue tile: {atlas_edge:?}"
    );
    assert_eq!(left(&pixels, -0.42, 0.0), BLACK);
    assert_eq!(left(&pixels, -0.57, 1.43), BLACK);
    assert_eq!(left(&pixels, right_origin.x, 0.0), BLACK);
    assert_eq!(right(&pixels, origin.x, 0.0), BLACK);
    let added = right(&pixels, right_origin.x, 0.0);
    assert!(
        added[1].abs_diff(124) <= 2 && added[2] > 160,
        "additive color {added:?}"
    );
    assert!(right(&pixels, 1.22, 0.0)[2] > 160);
    drop(output);

    edit(&mut runner, |world| {
        world.get_mut::<GpuParticleEmitter2d>(local).unwrap().layer = 0;
        world
            .get_mut::<Transform>(world_space)
            .unwrap()
            .translation
            .x = 2.0;
        world
            .get_mut::<ParallaxLayer2d>(world_space)
            .unwrap()
            .offset
            .x = 3.0;
    });
    let aged = runner.step_frames(5, Duration::from_millis(100)).unwrap();
    assert_no_allocations(&aged);
    let pixels = runner.readback_primary(&aged).unwrap();
    let in_front = left(&pixels, origin.x, 0.0);
    assert!(
        in_front[0] == 0 && in_front[1].abs_diff(188) <= 2,
        "sprite in front {in_front:?}"
    );
    assert_eq!(right(&pixels, 2.0, 0.0), BLACK);
    assert_eq!(right(&pixels, 1.22, 0.0)[2], 0, "aged quad shrinks");
    let faded = right(&pixels, right_origin.x, 0.0);
    assert!(
        faded[2] > 100 && faded[2] + 10 < added[2],
        "age fade {faded:?}, born {added:?}"
    );
    drop(aged);

    edit(&mut runner, |world| {
        world.get_mut::<ParallaxLayer2d>(group).unwrap().offset.x += 1.5
    });
    let moved = runner.step(Duration::ZERO).unwrap();
    assert_no_allocations(&moved);
    let pixels = runner.readback_primary(&moved).unwrap();
    assert_eq!(left(&pixels, -2.25, 0.0), BLACK);
    assert!(
        left(&pixels, 0.75, 0.0)[0] > 125,
        "local-space particles move with the mask"
    );
    capture(&runner, &moved, "gpu_particles_atlas_parallax.png");
    drop(moved);
    runner.renderer_mut().check_errors().unwrap();
    runner.finish().unwrap();
}

fn single_particle() -> GpuParticleEmitter2d {
    GpuParticleEmitter2d {
        max_particles: 1,
        initial_burst: 1,
        one_shot: true,
        lifetime_min: 1.0,
        lifetime_max: 1.0,
        speed_min: 2.0,
        speed_max: 2.0,
        direction: Vec2::X,
        spread_radians: 0.0,
        gravity: Vec2::ZERO,
        start_size: 0.17,
        end_size: 0.17,
        start_color: Color::WHITE,
        end_color: Color::WHITE,
        alpha_mode: AlphaMode::Opaque,
        ..Default::default()
    }
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn indirect_particles_use_independent_animated_mask_cutoffs() {
    let (mut app, target) = fixture();
    let world = app.world_mut().unwrap();
    world.spawn(camera(target, Color::TRANSPARENT));
    let color = Color::rgba(1.0, 0.0, 0.0, 0.5);
    let emitters = [(-2.0, 0.25), (2.0, 0.75)].map(|(x, cutoff)| {
        world
            .spawn((
                GpuParticleEmitter2d {
                    speed_min: 0.0,
                    speed_max: 0.0,
                    start_size: 2.0,
                    end_size: 2.0,
                    start_color: color,
                    end_color: color,
                    alpha_mode: AlphaMode::Mask { cutoff },
                    ..single_particle()
                },
                Transform::from_xy(x, 0.0),
            ))
            .id()
    });
    let mut runner = runner(app, target);
    let red = [255, 0, 0, 255];
    let sample = |pixels: &[u8]| [-2.0, 2.0].map(|x| at(pixels, Vec2::new(x, 0.0)));
    let frame = runner.step_frames(4, STEP).unwrap();
    assert_eq!(
        sample(&runner.readback_primary(&frame).unwrap()),
        [red, [0; 4]]
    );
    drop(frame);
    edit(&mut runner, |world| {
        for (entity, cutoff) in emitters.into_iter().zip([0.75, 0.5]) {
            world
                .get_mut::<GpuParticleEmitter2d>(entity)
                .unwrap()
                .alpha_mode = AlphaMode::Mask { cutoff };
        }
    });
    let frame = runner.step(STEP).unwrap();
    assert_eq!(
        sample(&runner.readback_primary(&frame).unwrap()),
        [[0; 4], red]
    );
    assert_eq!(frame.report.work.created_pipeline_calls, 0);
    drop(frame);
    runner.finish().unwrap();
}

const REJECT_PARTICLES: PassId = PassId("audit.reject_particle_submission");

struct RejectParticleSubmission(Handle<RenderImage2d>);

impl RenderPass for RejectParticleSubmission {
    fn execute(&mut self, context: &mut RenderPassContext<'_>) -> Result<(), WgpuRenderError> {
        if context.frame.logical_target() == RenderTarget::Image(self.0) {
            return Err(WgpuRenderError::InvalidTarget(
                "reject after recording particles",
            ));
        }
        Ok(())
    }
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn gpu_particles_replay_unsubmitted_steps_including_cold_start_and_rejected_encoder() {
    let (mut app, target) = fixture();
    let world = app.world_mut().unwrap();
    world.spawn(camera(target, Color::BLACK));
    let burst = world.spawn(single_particle()).id();
    world.spawn((
        GpuParticleEmitter2d {
            max_particles: 8,
            initial_burst: 0,
            one_shot: false,
            emission_rate: 4.0,
            lifetime_min: 0.55,
            lifetime_max: 0.55,
            ..single_particle()
        },
        Transform::from_xy(0.0, 1.0),
    ));
    let mut runner = runner(app, target);
    let dt = Duration::from_millis(125);
    runner.runtime_mut().drive(dt).unwrap();
    edit(&mut runner, |world| {
        world.get_mut::<Transform>(burst).unwrap().translation.x = 2.0;
    });
    runner.runtime_mut().drive(dt).unwrap();
    drop(runner.render_current().unwrap());
    let resumed = runner.step(dt).unwrap();
    let pixels = runner.readback_primary(&resumed).unwrap();
    assert_eq!(
        at(&pixels, Vec2::new(0.5, 0.0)),
        [255; 4],
        "first step's burst has aged twice"
    );
    assert_eq!(
        at(&pixels, Vec2::new(0.25, 1.0)),
        [255; 4],
        "fractional births replay in order"
    );
    assert_eq!(at(&pixels, Vec2::ZERO), BLACK);
    drop(resumed);
    runner
        .renderer_mut()
        .passes_mut()
        .register_overlay(REJECT_PARTICLES, RejectParticleSubmission(target.image()))
        .unwrap();
    assert!(matches!(
        runner.step(dt),
        Err(OffscreenRunnerError::Gpu(WgpuRenderError::InvalidTarget(
            "reject after recording particles"
        )))
    ));
    runner
        .renderer_mut()
        .passes_mut()
        .remove_overlay(REJECT_PARTICLES)
        .unwrap();
    let retried = runner.step(dt).unwrap();
    let pixels = runner.readback_primary(&retried).unwrap();
    assert_eq!(
        at(&pixels, Vec2::new(1.0, 0.0)),
        [255; 4],
        "rejected step still owed"
    );
    assert_eq!(at(&pixels, Vec2::new(0.75, 0.0)), BLACK);
    assert_eq!(
        at(&pixels, Vec2::new(0.25, 1.0)),
        [255; 4],
        "birth on rejected step replayed"
    );
    drop(retried);
    let again = runner.render_current().unwrap();
    assert_eq!(runner.readback_primary(&again).unwrap(), pixels);
    drop(again);
    runner.runtime_mut().drive(dt).unwrap();
    runner.runtime_mut().drive(dt).unwrap();
    let resumed_while_paused = runner.step(Duration::ZERO).unwrap();
    let pixels = runner.readback_primary(&resumed_while_paused).unwrap();
    assert_eq!(at(&pixels, Vec2::new(1.5, 0.0)), [255; 4]);
    assert_eq!(at(&pixels, Vec2::new(0.75, 1.0)), [255; 4]);
    assert_eq!(
        at(&pixels, Vec2::new(1.25, 1.0)),
        BLACK,
        "oldest birth expired during the skipped steps"
    );
    capture(&runner, &resumed_while_paused, "gpu_particles_replayed.png");
    drop(resumed_while_paused);
    runner.finish().unwrap();
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn gpu_particle_restart_while_paused_survives_a_rejected_sibling() {
    let (mut app, target) = fixture();
    let sibling =
        RenderImagePacket::new(RenderImage2d::allocate_handle().unwrap(), target.extent())
            .unwrap()
            .with_post_process_mode(PostProcessMode::Disabled);
    let world = app.world_mut().unwrap();
    for image in [target, sibling] {
        world.resource_mut::<RenderImageTargets>().insert(image);
        world.spawn(camera(image, Color::BLACK));
    }
    let emitter = world.spawn(single_particle()).id();
    let mut runner = runner(app, target);
    drop(runner.step_frames(3, Duration::ZERO).unwrap());
    let birth = runner.step(STEP).unwrap();
    assert_eq!(
        at(&runner.readback_primary(&birth).unwrap(), Vec2::ZERO),
        [255; 4]
    );
    let allocations = particle_allocations(&runner);
    drop(birth);

    edit(&mut runner, |world| {
        world.get_mut::<Transform>(emitter).unwrap().translation.x = 2.0;
        let mut playback = world.get_mut::<GpuParticlePlayback>(emitter).unwrap();
        playback.restart();
        playback.pause();
    });
    runner
        .renderer_mut()
        .passes_mut()
        .register_overlay(REJECT_PARTICLES, RejectParticleSubmission(sibling.image()))
        .unwrap();
    assert!(matches!(
        runner.step(STEP),
        Err(OffscreenRunnerError::Gpu(WgpuRenderError::InvalidTarget(
            "reject after recording particles"
        )))
    ));
    runner
        .renderer_mut()
        .passes_mut()
        .remove_overlay(REJECT_PARTICLES)
        .unwrap();

    // The rejected frame can retire its transient render attachments. The particle storage
    // itself must keep the same allocations, including on this first retry.
    runner.warm_up_again(1);
    let retry = runner.render_current().unwrap();
    assert_eq!(retry.report.work.created_buffer_calls, 0);
    for image in [target, sibling] {
        let pixels = runner.readback_target(&retry, image.image()).unwrap();
        assert_eq!(at(&pixels, Vec2::ZERO), BLACK);
        assert_eq!(at(&pixels, Vec2::new(2.0, 0.0)), BLACK);
    }
    assert_eq!(particle_allocations(&runner), allocations);
    drop(retry);

    edit(&mut runner, |world| {
        world
            .get_mut::<GpuParticlePlayback>(emitter)
            .unwrap()
            .play();
    });
    let resumed = runner.step(STEP).unwrap();
    for image in [target, sibling] {
        let pixels = runner.readback_target(&resumed, image.image()).unwrap();
        assert_eq!(at(&pixels, Vec2::ZERO), BLACK);
        assert_eq!(at(&pixels, Vec2::new(2.0, 0.0)), [255; 4]);
    }
    assert_eq!(particle_allocations(&runner), allocations);
    drop(resumed);
    runner.finish().unwrap();
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn gpu_particle_sub_ulp_quad_and_motion_survive_a_far_away_camera() {
    let (mut app, target) = fixture();
    let world = app.world_mut().unwrap();
    let origin = Transform::from_xy(16_777_216.0, -16_777_216.0);
    world.spawn((camera(target, Color::BLACK), origin));
    world.spawn((
        GpuParticleEmitter2d {
            start_size: 0.4,
            end_size: 0.4,
            ..single_particle()
        },
        origin,
    ));
    let mut runner = runner(app, target);
    drop(runner.step(Duration::ZERO).unwrap());
    let dt = Duration::from_millis(125);
    let birth = runner.step(dt).unwrap();
    let initial = runner.readback_primary(&birth).unwrap();
    assert_eq!(at(&initial, Vec2::new(-0.1, 0.0)), [255; 4]);
    assert_eq!(at(&initial, Vec2::new(0.4, 0.0)), BLACK);
    drop(birth);
    let moved = runner.step(dt).unwrap();
    let pixels = runner.readback_primary(&moved).unwrap();
    assert_eq!(at(&pixels, Vec2::new(-0.1, 0.0)), BLACK);
    assert_eq!(at(&pixels, Vec2::new(0.4, 0.0)), [255; 4]);
    capture(&runner, &moved, "gpu_particle_camera_relative.png");
    drop(moved);
    runner.finish().unwrap();
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn gpu_particle_devices_share_a_world_without_owning_each_others_residency() {
    let (mut app, target) = fixture();
    let world = app.world_mut().unwrap();
    world.spawn(camera(target, Color::BLACK));
    world.spawn(single_particle());
    let mut primary = runner(app, target);
    let mut secondary = Renderer::new(
        OffscreenRunner::request_gpu(
            Some(if cfg!(target_os = "macos") {
                wgpu::Backends::METAL
            } else {
                wgpu::Backends::VULKAN
            }),
            None,
        )
        .unwrap(),
    );
    SpriteTilePass::register(secondary.passes_mut()).unwrap();
    let submit_secondary = |runner: &OffscreenRunner, renderer: &mut Renderer, index| {
        let runtime = runner.runtime();
        render_offscreen_frame(
            renderer,
            runtime.world(),
            index,
            runtime.generation().into(),
        )
        .unwrap()
    };
    drop(primary.step(Duration::ZERO).unwrap());
    drop(submit_secondary(&primary, &mut secondary, 1));
    let dt = Duration::from_millis(125);
    for (index, x) in [(2, 0.0), (3, 0.25)] {
        let first = primary.step(dt).unwrap();
        let first_pixels = primary.readback_primary(&first).unwrap();
        assert_eq!(at(&first_pixels, Vec2::new(x, 0.0)), [255; 4]);
        let second = submit_secondary(&primary, &mut secondary, index);
        let second_pixels = readback_rgba8(
            secondary.context(),
            second.images[0].1.native_texture().unwrap(),
        )
        .unwrap();
        assert_eq!(second_pixels, first_pixels);
    }
    if let Some(primary_allocations) = particle_allocations(&primary) {
        assert_eq!(primary_allocations.len(), 5);
    }
    if let Some(secondary_allocations) = particle_allocations_on(secondary.context()) {
        assert_eq!(secondary_allocations.len(), 5);
    }
    let removed = secondary
        .passes_mut()
        .remove_view_pass(nara_render_core::ViewPipelineId::RENDER_2D)
        .unwrap();
    secondary.check_errors().unwrap();
    if let Some(remaining) = particle_allocations_on(secondary.context()) {
        assert!(remaining.is_empty());
    }
    drop(removed);
    let still_running = primary.step(dt).unwrap();
    assert_eq!(
        at(
            &primary.readback_primary(&still_running).unwrap(),
            Vec2::new(0.5, 0.0)
        ),
        [255; 4]
    );
    drop(still_running);
    primary.finish().unwrap();
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn gpu_particles_share_fractional_emission_and_time_across_raster_targets() {
    let (mut app, target) = fixture();
    app.insert_resource(
        RuntimeTimeSettings::default()
            .with_max_delta(Duration::from_millis(500))
            .unwrap(),
    )
    .unwrap();
    let small = RenderImagePacket::new(
        RenderImage2d::allocate_handle().unwrap(),
        Extent2d::new(WIDTH / 2, HEIGHT / 2).unwrap(),
    )
    .unwrap()
    .with_post_process_mode(PostProcessMode::Disabled);
    let world = app.world_mut().unwrap();
    world
        .get_resource_or_init::<RenderImageTargets>()
        .insert(small);
    world.spawn(camera(target, Color::BLACK));
    world.spawn(camera(small, Color::BLACK));
    world.spawn(GpuParticleEmitter2d {
        max_particles: 8,
        emission_rate: 4.0,
        lifetime_min: 0.55,
        lifetime_max: 0.55,
        speed_min: 2.0,
        speed_max: 2.0,
        direction: Vec2::X,
        spread_radians: 0.0,
        gravity: Vec2::ZERO,
        start_size: 0.17,
        end_size: 0.17,
        start_color: Color::WHITE,
        end_color: Color::WHITE,
        alpha_mode: AlphaMode::Opaque,
        ..Default::default()
    });
    let mut runner = runner(app, target);
    drop(runner.step_frames(3, Duration::ZERO).unwrap());
    let check = |runner: &OffscreenRunner,
                 output: &RenderFrameOutput,
                 expected_x: Option<f32>,
                 absent_x: f32| {
        for (image, scale) in [(target, SCALE), (small, SCALE / 2.0)] {
            let pixels = runner.readback_target(output, image.image()).unwrap();
            let width = image.extent().width;
            let y = image.extent().height / 2;
            let at_x = |x: f32| {
                let col = (width as f32 * 0.5 + x * scale) as u32;
                let offset = ((y * width + col) * 4) as usize;
                &pixels[offset..offset + 4]
            };
            assert_eq!(at_x(absent_x), BLACK, "width={width}, x={absent_x}");
            if let Some(x) = expected_x {
                assert_eq!(at_x(x), [255; 4], "width={width}, x={x}");
            }
        }
    };
    let half_increment = Duration::from_millis(125);
    let pending = runner.step(half_increment).unwrap();
    check(&runner, &pending, None, 0.0);
    drop(pending);
    let first = runner.step(half_increment).unwrap();
    check(&runner, &first, Some(0.0), 0.25);
    drop(first);
    let advanced = runner.step(half_increment).unwrap();
    check(&runner, &advanced, Some(0.25), 0.0);
    drop(advanced);
    let expired = runner.step(Duration::from_millis(500)).unwrap();
    check(&runner, &expired, Some(0.0), 0.75);
    drop(expired);
    runner.renderer_mut().check_errors().unwrap();
    runner.finish().unwrap();
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn paused_gpu_particles_rebase_while_disabled_and_preserve_exempt_domains() {
    use nara_scene::spatial::{FloatingOrigin3d, OriginExempt, WorldOriginOffset3d};

    for exempt in [false, true] {
        let (mut app, target) = fixture();
        let world = app.world_mut().unwrap();
        let camera = world
            .spawn((camera(target, Color::BLACK), Transform::IDENTITY))
            .id();
        let emitter = world
            .spawn((
                GpuParticleEmitter2d {
                    max_particles: 1,
                    initial_burst: 1,
                    one_shot: true,
                    lifetime_min: 10.0,
                    lifetime_max: 10.0,
                    speed_min: 0.0,
                    speed_max: 0.0,
                    gravity: Vec2::ZERO,
                    start_size: 2.0,
                    end_size: 2.0,
                    start_color: Color::WHITE,
                    end_color: Color::WHITE,
                    ..Default::default()
                },
                Transform::from_xy(-2.0, 0.0),
            ))
            .id();
        if exempt {
            world.entity_mut(camera).insert(OriginExempt);
            world.entity_mut(emitter).insert(OriginExempt);
        }
        let mut runner = runner(app, target);
        let frame = runner.step_frames(5, STEP).unwrap();
        let before = runner.readback_primary(&frame).unwrap();
        assert!(before.as_chunks::<4>().0.iter().any(|pixel| pixel[0] > 200));
        drop(frame);
        edit(&mut runner, |world| {
            world
                .get_mut::<GpuParticlePlayback>(emitter)
                .unwrap()
                .pause();
            world.entity_mut(emitter).insert(Disabled);
            world.spawn((FloatingOrigin3d, Transform::from_xy(2048.0, 0.0)));
        });
        let hidden = runner.step(Duration::ZERO).unwrap();
        assert!(
            runner
                .readback_primary(&hidden)
                .unwrap()
                .as_chunks::<4>()
                .0
                .iter()
                .all(|pixel| *pixel == BLACK)
        );
        assert_eq!(
            runner
                .runtime()
                .world()
                .resource::<WorldOriginOffset3d>()
                .generation,
            1
        );
        drop(hidden);
        edit(&mut runner, |world| {
            world.entity_mut(emitter).remove::<Disabled>();
        });
        let restored = runner.step(Duration::ZERO).unwrap();
        assert_eq!(
            runner.readback_primary(&restored).unwrap(),
            before,
            "exempt={exempt}"
        );
        drop(restored);
        runner.renderer_mut().check_errors().unwrap();
        runner.finish().unwrap();
    }
}

#[cfg(feature = "shader-reflect")]
mod mesh_materials;

mod spatial_regressions;
