#![cfg(all(
    feature = "sprite-render",
    feature = "wgpu",
    not(target_family = "wasm")
))]

use std::{f32::consts::FRAC_PI_2, path::PathBuf, time::Duration};

use nara_app::{App, RuntimeTimeSettings};
use nara_asset::{AssetPlugin, Handle, add_asset};
use nara_core::{Affine2, Color, RenderLayerMask, Vec2};
use nara_ecs::{Entity, World};
use nara_render_2d::{
    Bone2d, Camera2d, Camera2dPlugin, CanvasGroup2d, ClipMask2d, GpuParticleEmitter2d,
    GpuParticleEmitterState2d, GpuParticleSpawnShape2d, MeshSkin2d, Pickable2d, RayPick2d,
    RenderLayers, Skeleton2d, SkinWeight2d,
    lighting::{LightOccluder2d, LightShadow2d, Lighting2d, PointLight2d, SpotLight2d},
    material::AlphaMode2d,
    mesh2d::{Mesh2d, Mesh2dAsset, Mesh2dPlugin, Mesh2dVertex},
    pick_mesh_2d,
    sprite::{Sprite, TextureRegion},
    sprite_render::SpriteRenderPlugin,
};
use nara_render_core::{
    Extent2d, NormalizedViewport, PostProcessMode, RenderFrameTarget, RenderImage2d,
    RenderImagePacket, RenderImageTargets, RenderPlugin, RenderTarget,
    gpu::{OffscreenRunner, OffscreenRunnerConfig, RenderFrameOutput},
    image::{ImageAsset, ImageColorSpace, ImageExtent, ImageFormat, ImagePreparePlugin},
};
use nara_scene::spatial::{ChildOf, SpatialPlugin, Transform2d};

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
        Camera2dPlugin,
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

fn camera(target: RenderImagePacket, clear: Color) -> Camera2d {
    Camera2d::default()
        .with_target(RenderTarget::Image(target.image()))
        .with_viewport_height(VIEW_HEIGHT)
        .with_clear_color(clear)
}

fn runner(app: App, target: RenderImagePacket) -> OffscreenRunner {
    let gpu = OffscreenRunner::request_gpu(Some(wgpu::Backends::VULKAN), None).unwrap();
    let adapter = gpu.adapter().get_info();
    assert_eq!(adapter.backend, wgpu::Backend::Vulkan);
    eprintln!("Vulkan adapter: {} ({})", adapter.name, adapter.driver_info);
    OffscreenRunner::new(
        gpu,
        app,
        Some(target),
        OffscreenRunnerConfig {
            warmup_frames: 3,
            assert_zero_steady_allocations: true,
            ..Default::default()
        },
    )
    .unwrap()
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
    let hit = RayPick2d::pick_presented_pointer(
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
    Mesh2dAsset::new_skinned(vertices, indices, weights).unwrap()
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
                alpha_mode: AlphaMode2d::Opaque,
                ..Mesh2d::new(mesh)
            },
            MeshSkin2d {
                normal_map_handle: Some(normal),
                ..Default::default()
            },
            Transform2d::from_translation(origin),
            Pickable2d,
        ))
        .id();
    let base = world.spawn((Bone2d::default(), ChildOf(host))).id();
    let elbow = world
        .spawn((
            Bone2d::new(Affine2::from_translation(Vec2::new(-2.0, 0.0))),
            Transform2d::from_xy(2.0, 0.0),
            ChildOf(base),
        ))
        .id();
    world.entity_mut(host).insert(Skeleton2d {
        joints: vec![base.into(), elbow.into()],
    });
    (host, elbow)
}

#[test]
#[ignore = "requires a native Vulkan GPU"]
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
            Transform2d::from_translation(initial_origin + Vec2::new(2.0, 0.4)),
        ))
        .id();
    world
        .entity_mut(arm)
        .insert((ChildOf(group), Transform2d::from_xy(-2.0, -0.4)));
    world.spawn((
        PointLight2d {
            color: Color::rgb(1.0, 0.65, 0.38),
            intensity: 1.9,
            radius: 6.0,
        },
        Transform2d::from_xy(-0.3, -2.2),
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
        Transform2d::from_translation(light_position),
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
        Transform2d::from_translation(light_position),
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
        world.get_mut::<Transform2d>(elbow).unwrap().rotation = FRAC_PI_2;
        world.get_mut::<Transform2d>(group).unwrap().translation += bent_origin - initial_origin;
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
        world.get_mut::<MeshSkin2d>(arm).unwrap().normal_map_handle = Some(reversed);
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
        world.get_mut::<MeshSkin2d>(arm).unwrap().normal_map_handle = Some(normal);
        blocker = Some(
            world
                .spawn((
                    LightOccluder2d {
                        half_extents: Vec2::new(0.75, 0.28),
                    },
                    Transform2d::from_xy(bent_tip.x, 1.5),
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
            world.get_mut::<Transform2d>(elbow).unwrap().rotation =
                FRAC_PI_2 - 0.04 * (1 - frame % 2) as f32;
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

fn particle_allocations(runner: &OffscreenRunner) -> Vec<(String, u64, u64)> {
    let report = runner
        .renderer()
        .context()
        .device()
        .generate_allocator_report()
        .unwrap();
    let mut allocations: Vec<_> = report
        .allocations
        .into_iter()
        .filter(|alloc| alloc.name.starts_with("nara_gpu_particles_2d_"))
        .map(|alloc| (alloc.name, alloc.offset, alloc.size))
        .collect();
    allocations.sort_unstable();
    allocations
}

fn cloud(pixels: &[u8]) -> (usize, f32) {
    let (mut count, mut sum_y) = (0, 0);
    for (i, p) in pixels.chunks_exact(4).enumerate() {
        if p[2] > 16 {
            count += 1;
            sum_y += i / WIDTH as usize;
        }
    }
    (count, sum_y as f32 / count.max(1) as f32)
}

#[test]
#[ignore = "requires a native Vulkan GPU"]
fn gpu_particle_burst_advects_over_ten_thousand_particles_without_steady_allocations() {
    let (mut app, target) = fixture();
    let world = app.world_mut().unwrap();
    world.spawn(camera(target, Color::BLACK));
    let emitter = GpuParticleEmitter2d {
        max_particles: 50_003,
        burst_count: 14_321,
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
    let entity = world.spawn((emitter, Transform2d::from_xy(0.0, 2.0))).id();
    let dt = Duration::from_millis(40);
    let mut runner = runner(app, target);
    let stopped = runner.step_frames(3, Duration::ZERO).unwrap();
    let empty = runner.readback_primary(&stopped).unwrap();
    assert_eq!(cloud(&empty).0, 0);
    drop(stopped);
    let allocations = particle_allocations(&runner);
    assert_eq!(allocations.len(), 5);
    assert!(
        allocations
            .iter()
            .any(|(name, _, size)| name.ends_with("_state") && *size >= 50_003 * 32)
    );

    let birth = runner.step(dt).unwrap();
    assert_no_allocations(&birth);
    assert_eq!(birth.report.draw_calls(RenderFrameTarget::Image(target)), 1);
    let initial = runner.readback_primary(&birth).unwrap();
    let (count, start_y) = cloud(&initial);
    // At birth a quad is one pixel wide, so distinct covered samples give a lower bound on births.
    assert!(
        (10_001..=emitter.burst_count as usize).contains(&count),
        "burst covers {count} pixels"
    );
    drop(birth);
    let same_frame = runner.render_current().unwrap();
    assert_eq!(runner.readback_primary(&same_frame).unwrap(), initial);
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
            .get_mut::<GpuParticleEmitter2d>(entity)
            .unwrap()
            .playing = false
    });
    let paused = runner.step_frames(3, dt).unwrap();
    assert_eq!(runner.readback_primary(&paused).unwrap(), fallen);
    drop(paused);
    edit(&mut runner, |world| {
        world
            .get_mut::<GpuParticleEmitter2d>(entity)
            .unwrap()
            .playing = true
    });
    let expired = runner.step_frames(10, dt).unwrap();
    assert_eq!(runner.readback_primary(&expired).unwrap(), empty);
    drop(expired);

    edit(&mut runner, |world| {
        world
            .get_mut::<GpuParticleEmitterState2d>(entity)
            .unwrap()
            .reset()
    });
    let restarted = runner.step(dt).unwrap();
    assert_eq!(runner.readback_primary(&restarted).unwrap(), initial);
    assert_eq!(particle_allocations(&runner).len(), 5);
    drop(restarted);
    edit(&mut runner, |world| {
        world.entity_mut(entity).remove::<GpuParticleEmitter2d>();
        world.entity_mut(entity).insert(emitter);
    });
    let reattached = runner.step(dt).unwrap();
    assert_eq!(runner.readback_primary(&reattached).unwrap(), initial);
    assert_eq!(particle_allocations(&runner).len(), 5);
    drop(reattached);
    edit(&mut runner, |world| {
        world.despawn(entity);
    });
    runner.runtime_mut().drive(dt).unwrap();
    runner.renderer_mut().poll_gpu().unwrap();
    assert!(particle_allocations(&runner).is_empty());
    let cleaned = runner.render_current().unwrap();
    assert_eq!(runner.readback_primary(&cleaned).unwrap(), empty);
    drop(cleaned);
    runner.renderer_mut().check_errors().unwrap();
    runner.finish().unwrap();
}

#[test]
#[ignore = "requires a native Vulkan GPU"]
fn gpu_particles_obey_view_layers_canvas_clip_and_painter_order() {
    let (mut app, target) = fixture();
    let world = app.world_mut().unwrap();
    for (index, zoom) in [(0, 1.0), (1, 2.0)] {
        world.spawn((
            Camera2d {
                zoom,
                ..camera(target, Color::BLACK)
            }
            .with_order(i32::from(index))
            .with_viewport_clear(true)
            .with_normalized_viewport(
                NormalizedViewport::horizontal_split(u32::from(index), 2).unwrap(),
            ),
            RenderLayers::layer(index),
        ));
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
            Transform2d::from_translation(origin),
            RenderLayers::layer(0),
        ))
        .id();
    let single = GpuParticleEmitter2d {
        max_particles: 1,
        burst_count: 1,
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
                texture_handle: Some(atlas),
                uv_rect: TextureRegion::new(Vec2::new(0.06, 0.0), Vec2::new(0.38, 1.0)),
                local_space: true,
                z_order: 2.0,
                layers: RenderLayerMask::layer(2),
                ..single
            },
            ChildOf(group),
            RenderLayers::layer(0),
        ))
        .id();
    world.spawn((
        Sprite::from_color(Vec2::splat(1.0), Color::rgb(0.0, 1.0, 0.0)),
        Transform2d::from_z(1.0),
        ChildOf(group),
    ));
    let right_origin = Vec2::new(0.8, 0.0);
    world.spawn((
        Sprite::from_color(Vec2::splat(1.0), Color::rgb(0.0, 0.2, 0.0)),
        Transform2d::from_translation(right_origin),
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
                alpha_mode: AlphaMode2d::Additive,
                layers: RenderLayerMask::layer(1),
                ..single
            },
            Transform2d::from_translation(right_origin),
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
    assert_ne!(left(&pixels, -0.65, 0.0), BLACK);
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
        world
            .get_mut::<GpuParticleEmitter2d>(local)
            .unwrap()
            .z_order = 0.0;
        world
            .get_mut::<Transform2d>(world_space)
            .unwrap()
            .translation
            .x = 2.0;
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
        world.get_mut::<Transform2d>(group).unwrap().translation.x += 1.5
    });
    let moved = runner.step(Duration::ZERO).unwrap();
    assert_no_allocations(&moved);
    let pixels = runner.readback_primary(&moved).unwrap();
    assert_eq!(left(&pixels, -2.25, 0.0), BLACK);
    assert!(
        left(&pixels, 0.75, 0.0)[0] > 125,
        "local-space particles move with the mask"
    );
    drop(moved);
    runner.renderer_mut().check_errors().unwrap();
    runner.finish().unwrap();
}

#[test]
#[ignore = "requires a native Vulkan GPU"]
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
        alpha_mode: AlphaMode2d::Opaque,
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
