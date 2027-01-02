use std::{f32::consts::FRAC_PI_2, sync::Arc, time::Duration};

use nara_app::App;
use nara_asset::{
    AssetProductRef, AssetServer, Assets,
    image::{ImageAsset, ImageColorSpace, ImageExtent, ImageFormat},
    model::{
        AlphaMode, Material3dAsset, Material3dDescriptor, MeshAsset, MeshAttributes, ShadingModel3d,
    },
};
use nara_core::{Color, Mat4, Quat, Vec2, Vec3};
use nara_ecs::{Entity, World};
use nara_render_core::{
    Extent2d, ExtractedView, ExtractedViews, RenderFrameSourceGeneration, RenderFrameTarget,
    RenderImage2d, RenderImagePacket, RenderTarget, RenderViewId, ViewLoadOp, ViewportRect,
    build_image_render_frame_packet,
    gpu::{GpuContext, RenderInput, Renderer, post_process::HdrSettings},
};
use nara_render_data::RenderLayers;
use nara_scene::spatial::{SpatialPlugin, Transform};

use crate::vfx::{
    self, Billboard3d, BillboardAlignment3d, LifetimeCurve, ParticleEmitter3d, ParticleSettings3d,
    ParticleShape3d, Trail3d, TrailSettings3d, VfxBlend3d, VfxBlendMode,
};
use nara_render_3d::{Camera, CameraProjection, Mesh3d, MsaaSamples, StandardMaterial};

use crate::gpu::readback::{capture_pixels, pass_with_vfx, read_image};

#[test]
#[ignore = "requires a native WGPU adapter"]
fn vfx_uses_matching_depth_samples_and_sorts_with_translucent_meshes() {
    let mut app = App::new();
    app.add_plugin(SpatialPlugin).unwrap();
    vfx::install(&mut app).unwrap();
    let world = app.world_mut().unwrap();
    let camera = world.spawn((Camera::pbr_3d(), HdrSettings::linear())).id();
    let occluder = add_occluder(world);
    let effects = add_effects(world);
    let trail = effects[effects.len() - 1];
    app.update_with_delta(Duration::ZERO).unwrap();
    app.world_mut()
        .unwrap()
        .get_mut::<Transform>(trail)
        .unwrap()
        .translation
        .x = 1.55;
    app.update_with_delta(Duration::ZERO).unwrap();

    let gpu = GpuContext::request(
        wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle_from_env()),
        None,
    )
    .unwrap();
    println!("3D VFX readback on {:?}", gpu.adapter().get_info().backend);
    let mut renderer = Renderer::new(gpu.clone());
    renderer
        .passes_mut()
        .register_view_pass(nara_render_core::ViewPipelineId::RENDER_3D, pass_with_vfx())
        .unwrap();
    let extent = Extent2d::new(64, 32).unwrap();
    let viewport = ViewportRect::new(8, 4, 48, 24).unwrap();
    let image = RenderImagePacket::new(RenderImage2d::allocate_handle().unwrap(), extent).unwrap();
    let mut views = ExtractedViews::default();
    views.push(ExtractedView {
        view_layers: nara_render_core::RenderLayerMask::DEFAULT,
        id: RenderViewId::try_acquire().unwrap(),
        camera_entity: camera,
        target: RenderTarget::Image(image.image()),
        viewport,
        mapping: CameraProjection::Orthographic {
            zoom: 1.0,
            height: 2.0,
            near: 0.1,
            far: 10.0,
        }
        .view_mapping(Mat4::IDENTITY, viewport)
        .unwrap()
        .into(),
        order: 0,
        load: ViewLoadOp::Clear(Color::BLACK),
    });
    let generation = RenderFrameSourceGeneration::try_acquire().unwrap();
    let render = |renderer: &mut Renderer, world: &World, frame| {
        let packet = build_image_render_frame_packet(generation, frame, &views, image)
            .unwrap()
            .unwrap();
        let input = RenderInput::capture(world, packet);
        renderer.render_to_image(world, &input).unwrap()
    };
    let target = RenderFrameTarget::Image(image);
    for (sample_index, samples) in [MsaaSamples::Off, MsaaSamples::X4].into_iter().enumerate() {
        app.world_mut()
            .unwrap()
            .get_mut::<Camera>(camera)
            .unwrap()
            .pbr_mut()
            .unwrap()
            .msaa = samples;
        for frame in 0..10 {
            let (output, report) = render(
                &mut renderer,
                app.world(),
                (sample_index * 10 + frame) as u64,
            );
            if frame >= 2 {
                assert_eq!(
                    report.work.created_buffer_calls, 0,
                    "{samples:?} frame {frame}"
                );
                assert_eq!(
                    report.work.created_texture_calls, 0,
                    "{samples:?} frame {frame}"
                );
            }
            assert_eq!(report.world_instances(target), effects.len() + 1);
            let pixels = read_image(&gpu, &output);
            let pixel = |x: usize, y: usize| pixels[y * 64 + x];
            let faded: [u8; 4] = pixel(14, 9);
            assert!(
                (132..=141).contains(&faded[0]) && faded[1..] == [0, 0, 255],
                "{samples:?} fade: {faded:?}"
            );
            assert_eq!(pixel(26, 9), [0, 0, 0, 255], "occluded particle");
            assert_eq!(pixel(38, 9), [255, 0, 0, 255], "clear depth");
            assert_eq!(pixel(50, 9), [0, 255, 0, 255], "mesh particle");
            assert_eq!(pixel(24, 22), [255, 255, 0, 255], "velocity stretch");
            assert_eq!(pixel(32, 16), [0, 0, 255, 255], "billboard");
            assert_eq!(pixel(44, 22), [0, 255, 255, 255], "ribbon");
            assert_eq!(pixel(2, 2), [0, 0, 0, 255], "outside the view");
        }
    }
    app.world_mut().unwrap().despawn(occluder);
    let (output, _) = render(&mut renderer, app.world(), 20);
    assert_eq!(read_image(&gpu, &output)[9 * 64 + 26], [255, 0, 0, 255]);
    for entity in effects {
        app.world_mut().unwrap().despawn(entity);
    }
    let (output, _) = render(&mut renderer, app.world(), 21);
    assert_eq!(read_image(&gpu, &output)[9 * 64 + 26], [0, 0, 0, 255]);
    drop(output);

    let world = app.world_mut().unwrap();
    let glass = Material3dAsset::new(Material3dDescriptor {
        base_color: Color::rgba(0.0, 0.0, 1.0, 0.5),
        alpha_mode: AlphaMode::Blend(nara_asset::BlendMode::Premultiplied),
        shading_model: ShadingModel3d::Unlit,
        ..Default::default()
    })
    .unwrap();
    world.spawn((
        Mesh3d::from_mesh(rectangle(Vec2::new(-1.5, -0.5), Vec2::new(1.5, 0.5), -2.0)),
        StandardMaterial::from_asset(Arc::new(glass)),
    ));
    for (x, z) in [(-0.75, -2.25), (0.75, -1.75)] {
        world.spawn((
            Billboard3d {
                size: Vec2::splat(0.6),
                color: Color::rgb(1.0, 0.0, 0.0),
                ..Default::default()
            },
            Transform::from_translation(Vec3::new(x, 0.0, z)),
        ));
    }
    app.update_with_delta(Duration::ZERO).unwrap();
    for (frame, samples) in [(22, MsaaSamples::Off), (23, MsaaSamples::X4)] {
        app.world_mut()
            .unwrap()
            .get_mut::<Camera>(camera)
            .unwrap()
            .pbr_mut()
            .unwrap()
            .msaa = samples;
        let (output, _) = render(&mut renderer, app.world(), frame);
        let pixels = read_image(&gpu, &output);
        let behind = pixels[16 * 64 + 23];
        assert!(
            behind[0].abs_diff(188) <= 2 && behind[1] == 0 && behind[2].abs_diff(188) <= 2,
            "{samples:?}: {behind:?}"
        );
        assert_eq!(pixels[16 * 64 + 41], [255, 0, 0, 255], "{samples:?}");
    }
    renderer.check_errors().unwrap();
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn layered_vfx_composites_additive_batches_and_renders_rotated_meshes_and_flipbook_frames() {
    let mut app = App::new();
    app.add_plugin(SpatialPlugin).unwrap();
    vfx::install(&mut app).unwrap();
    let world = app.world_mut().unwrap();
    let layer = RenderLayers::layer(3);
    let main = world.spawn((Camera::pbr_3d(), HdrSettings::linear())).id();
    let effects = world
        .spawn((
            HdrSettings::linear(),
            Camera::pbr_3d().with_render_layers(layer),
        ))
        .id();
    let additive = add_layered_effects(world, layer);
    app.update_with_delta(Duration::ZERO).unwrap();

    let gpu = GpuContext::request(
        wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle_from_env()),
        None,
    )
    .unwrap();
    let mut renderer = Renderer::new(gpu.clone());
    renderer
        .passes_mut()
        .register_view_pass(nara_render_core::ViewPipelineId::RENDER_3D, pass_with_vfx())
        .unwrap();
    let extent = Extent2d::new(128, 32).unwrap();
    let image = RenderImagePacket::new(RenderImage2d::allocate_handle().unwrap(), extent).unwrap();
    let target = RenderFrameTarget::Image(image);
    let mut views = ExtractedViews::default();
    let projection = CameraProjection::Orthographic {
        zoom: 1.0,
        height: 2.0,
        near: 0.1,
        far: 10.0,
    };
    for (order, camera_entity, load) in [
        (0, main, ViewLoadOp::Clear(Color::TRANSPARENT)),
        (1, effects, ViewLoadOp::Load),
    ] {
        let viewport = ViewportRect::new(order as u32 * 64, 0, 64, 32).unwrap();
        views.push(ExtractedView {
            view_layers: app
                .world()
                .get::<Camera>(camera_entity)
                .unwrap()
                .render_layers
                .mask(),
            id: RenderViewId::try_acquire().unwrap(),
            camera_entity,
            target: RenderTarget::Image(image.image()),
            viewport,
            mapping: projection
                .view_mapping(Mat4::IDENTITY, viewport)
                .unwrap()
                .into(),
            order,
            load,
        });
    }
    let generation = RenderFrameSourceGeneration::try_acquire().unwrap();
    let render = |renderer: &mut Renderer, world: &World, frame| {
        let packet = build_image_render_frame_packet(generation, frame, &views, image)
            .unwrap()
            .unwrap();
        let input = RenderInput::capture(world, packet);
        renderer.render_to_image(world, &input).unwrap()
    };

    let (output, report) = render(&mut renderer, app.world(), 0);
    assert_eq!(report.world_instances(target), 6);
    let pixels = read_image(&gpu, &output);
    let pixel = |x: usize, y: usize| pixels[y * 128 + x];
    let transparent = [0; 4];
    let mixed = pixel(12, 16);
    assert!(
        mixed[0].abs_diff(137) <= 2
            && mixed[1].abs_diff(137) <= 2
            && mixed[2].abs_diff(188) <= 2
            && mixed[3].abs_diff(219) <= 2,
        "expected linear RGB (0.25, 0.25, 0.5) after the alpha and additive batches: {mixed:?}"
    );
    assert_eq!(pixel(32, 10), [255, 255, 0, 255], "rotated mesh");
    assert_eq!(pixel(37, 16), transparent, "unrotated mesh extent");
    assert_eq!(
        pixel(76, 16),
        transparent,
        "billboards excluded from layer 3"
    );
    assert_eq!(pixel(96, 10), transparent, "mesh excluded from layer 3");
    assert_eq!(pixel(52, 16), transparent, "flipbook excluded from layer 0");
    assert_eq!(pixel(119, 16), [255, 0, 0, 255], "first flipbook frame");
    capture_pixels("layered-additive-vfx", MsaaSamples::Off, extent, &pixels);
    drop(output);

    for entity in additive {
        app.world_mut()
            .unwrap()
            .entity_mut(entity)
            .remove::<VfxBlend3d>();
    }
    let (output, alpha_report) = render(&mut renderer, app.world(), 1);
    assert_eq!(alpha_report.world_instances(target), 6);
    assert_eq!(
        report.draw_calls(target),
        alpha_report.draw_calls(target) + 2
    );
    drop(output);

    for _ in 0..5 {
        app.update_with_delta(Duration::from_millis(250)).unwrap();
    }
    let (output, _) = render(&mut renderer, app.world(), 2);
    let pixels = read_image(&gpu, &output);
    assert_eq!(
        pixels[16 * 128 + 113],
        [0, 0, 255, 255],
        "second flipbook frame"
    );
    capture_pixels("vfx-flipbook-next", MsaaSamples::Off, extent, &pixels);
    renderer.check_errors().unwrap();
}

fn add_layered_effects(world: &mut World, layer: RenderLayers) -> [Entity; 2] {
    let mut billboard = |z, color| {
        world
            .spawn((
                Billboard3d {
                    size: Vec2::splat(0.6),
                    color,
                    ..Default::default()
                },
                Transform::from_xyz(-1.25, 0.0, z),
            ))
            .id()
    };
    billboard(-3.0, Color::rgba(1.0, 0.0, 0.0, 0.5));
    let additive = [
        billboard(-2.8, Color::rgba(0.0, 1.0, 0.0, 0.25)),
        billboard(-2.7, Color::rgba(0.0, 1.0, 0.0, 0.25)),
    ];
    billboard(-2.5, Color::rgba(0.0, 0.0, 1.0, 0.5));
    for entity in additive {
        world
            .entity_mut(entity)
            .insert(VfxBlend3d(VfxBlendMode::Additive));
    }

    let mut mesh_particle = ParticleEmitter3d::new(ParticleSettings3d {
        shape: ParticleShape3d::Mesh(rectangle(
            Vec2::new(-0.45, -0.12),
            Vec2::new(0.45, 0.12),
            0.0,
        )),
        rate: 0.0,
        size: LifetimeCurve::constant(1.0),
        color: LifetimeCurve::constant(Color::rgb(1.0, 1.0, 0.0)),
        ..Default::default()
    });
    mesh_particle.burst(1);
    world.spawn((
        mesh_particle,
        Transform::from_xyz(0.0, 0.0, -2.0).with_rotation(Quat::from_rotation_z(FRAC_PI_2)),
    ));

    let atlas = AssetProductRef::from_bytes([3; 32]).unwrap();
    let handle = world
        .get_resource_or_init::<AssetServer>()
        .reserve_product::<ImageAsset>(atlas)
        .unwrap();
    let pixels = vec![255, 0, 0, 255, 0, 0, 255, 255];
    world.get_resource_or_init::<Assets<ImageAsset>>().insert(
        handle,
        ImageAsset::new(
            ImageExtent::new(2, 1),
            ImageFormat::Rgba8,
            ImageColorSpace::Linear,
            pixels,
        )
        .unwrap(),
    );
    let mut flipbook = ParticleEmitter3d::new(ParticleSettings3d {
        rate: 0.0,
        lifetime: 2.0,
        velocity: Vec3::ZERO,
        velocity_spread: Vec3::ZERO,
        size: LifetimeCurve::constant(0.6),
        color: LifetimeCurve::constant(Color::WHITE),
        texture: Some(atlas.into()),
        ..Default::default()
    });
    flipbook.flipbook = Some((2, 1));
    flipbook.burst(1);
    world.spawn((flipbook, Transform::from_xyz(1.25, 0.0, -2.0), layer));
    additive
}

fn add_effects(world: &mut World) -> [Entity; 7] {
    let particle = |world: &mut World, position, settings: ParticleSettings3d| {
        let mut emitter = ParticleEmitter3d::new(ParticleSettings3d {
            rate: 0.0,
            velocity_spread: Vec3::ZERO,
            ..settings
        });
        emitter.burst(1);
        world
            .spawn((emitter, Transform::from_translation(position)))
            .id()
    };
    let quad = |world: &mut World, x, z| {
        particle(
            world,
            Vec3::new(x, 0.55, z),
            ParticleSettings3d {
                size: LifetimeCurve::constant(0.45),
                color: LifetimeCurve::constant(Color::rgb(1.0, 0.0, 0.0)),
                soft_depth: 1.0,
                ..Default::default()
            },
        )
    };
    let faded = quad(world, -1.5, -1.75);
    let occluded = quad(world, -0.5, -2.25);
    let unobstructed = quad(world, 0.5, -1.75);
    let mesh = particle(
        world,
        Vec3::new(1.5, 0.55, -1.75),
        ParticleSettings3d {
            shape: ParticleShape3d::Mesh(rectangle(Vec2::splat(-0.5), Vec2::splat(0.5), 0.0)),
            size: LifetimeCurve::constant(0.45),
            color: LifetimeCurve::constant(Color::rgb(0.0, 1.0, 0.0)),
            ..Default::default()
        },
    );
    let stretched = particle(
        world,
        Vec3::new(-1.15, -0.55, -1.75),
        ParticleSettings3d {
            shape: ParticleShape3d::VelocityStretched {
                stretch_seconds: 0.4,
            },
            velocity: Vec3::X * 3.0,
            size: LifetimeCurve::constant(0.25),
            color: LifetimeCurve::constant(Color::rgb(1.0, 1.0, 0.0)),
            ..Default::default()
        },
    );
    let billboard = world
        .spawn((
            Billboard3d {
                alignment: BillboardAlignment3d::YAxis,
                size: Vec2::splat(0.4),
                color: Color::rgb(0.0, 0.0, 1.0),
                ..Default::default()
            },
            Transform::from_translation(Vec3::new(0.0, 0.0, -1.5)),
        ))
        .id();
    let trail = world
        .spawn((
            Trail3d::new(TrailSettings3d {
                width: LifetimeCurve::constant(0.3),
                color: LifetimeCurve::constant(Color::rgb(0.0, 1.0, 1.0)),
                ..Default::default()
            }),
            Transform::from_translation(Vec3::new(0.45, -0.55, -1.75)),
        ))
        .id();
    [
        faded,
        occluded,
        unobstructed,
        mesh,
        stretched,
        billboard,
        trail,
    ]
}

fn add_occluder(world: &mut World) -> Entity {
    let material = Material3dAsset::new(Material3dDescriptor {
        base_color: Color::BLACK,
        shading_model: ShadingModel3d::Unlit,
        ..Default::default()
    })
    .unwrap();
    world
        .spawn((
            Mesh3d::from_mesh(rectangle(Vec2::new(-2.0, -1.0), Vec2::new(0.0, 1.0), -2.0)),
            StandardMaterial::from_asset(Arc::new(material)),
        ))
        .id()
}

fn rectangle(min: Vec2, max: Vec2, z: f32) -> Arc<MeshAsset> {
    Arc::new(
        MeshAsset::new(
            [min, Vec2::new(max.x, min.y), max, Vec2::new(min.x, max.y)]
                .map(|p| p.extend(z))
                .to_vec(),
            vec![0, 1, 2, 0, 2, 3],
            MeshAttributes::default(),
        )
        .unwrap(),
    )
}

#[test]
fn image_cache_protects_active_views_and_reclaims_idle_overflow() {
    use nara_render_core::gpu::{GpuAllocation, GpuAllocationId};
    const MAX_IMAGES: usize = 8192;
    const RETAIN_IMAGES: usize = 1024;
    let mut lit = super::group_cache();
    for i in 0..128 {
        lit.get(i, &[], || i);
    }
    lit.begin_frame();
    for i in 0..128 {
        assert_eq!(lit.get(i, &[], || panic!("rebuilt active lit group")), i);
    }
    let mut cache = super::group_cache();
    let mut images: Vec<_> = (0..MAX_IMAGES).map(|_| GpuAllocation::default()).collect();
    for (i, image) in images.iter().enumerate() {
        cache.get(i, &[image.id()], || i);
    }
    cache.get(MAX_IMAGES, &[GpuAllocationId::UNTRACKED], || 0);
    assert_eq!(cache.len(), MAX_IMAGES);
    cache.begin_frame();
    for (i, image) in images.iter().enumerate() {
        assert_eq!(
            cache.get(i, &[image.id()], || panic!("rebuilt active view")),
            i
        );
    }
    cache.begin_frame();
    // Refresh all but one slot. A live allocation must displace only the idle entry.
    for (i, image) in images[..MAX_IMAGES - 1].iter().enumerate() {
        cache.get(i, &[image.id()], || unreachable!());
    }
    let extra = GpuAllocation::default();
    cache.get(MAX_IMAGES, &[extra.id()], || MAX_IMAGES);
    assert_eq!(cache.len(), MAX_IMAGES);
    assert!(cache.binds(extra.id()));
    assert!(!cache.binds(images[MAX_IMAGES - 1].id()));
    for (i, image) in images[..MAX_IMAGES - 1].iter().enumerate() {
        assert_eq!(cache.get(i, &[image.id()], || unreachable!()), i);
    }
    drop(extra);
    images.truncate(RETAIN_IMAGES);
    cache.begin_frame();
    assert_eq!(cache.len(), RETAIN_IMAGES);
    cache.get(0, &[images[0].id()], || unreachable!());
    for _ in 0..4 {
        cache.begin_frame();
    }
    assert!(cache.is_empty());
}

#[test]
fn cpu_lighting_is_inspected_before_capture_and_frozen_per_target_in_either_order() {
    use nara_render_3d::{EffectPsoPassKind, EffectPsoView3d, RenderEffects3d};
    let mut app = App::new();
    app.add_plugin(SpatialPlugin).unwrap();
    let w = app.world_mut().unwrap();
    let targets = [
        RenderTarget::PrimaryWindow,
        RenderTarget::Image(RenderImage2d::allocate_handle().unwrap()),
    ];
    for (i, target) in targets.into_iter().enumerate() {
        let layers = RenderLayers::layer(i as u8);
        w.spawn(
            Camera::pbr_3d()
                .with_target(target)
                .with_render_layers(layers),
        );
        w.spawn((
            Billboard3d::default(),
            Transform::from_translation(-Vec3::Z),
            layers,
            crate::VfxLighting3d {
                lit: i == 1,
                reactive: i == 1,
            },
        ));
    }
    app.update_with_delta(Duration::ZERO).unwrap();
    let w = app.world();
    for order in [[0, 1], [1, 0]] {
        let mut effects = crate::gpu::Effects::default();
        for i in order {
            assert_eq!(effects.inspect_lighting_demand(w, targets[i]), i == 1);
            assert!(!effects.needs_scene_lighting_for_target(targets[i]));
            effects.extract(
                w,
                targets[i],
                RenderLayers::layer(i as u8),
                &|_, _, _| true,
                &mut std::iter::empty(),
            );
        }
        for i in order {
            effects.select_target(targets[i]);
            assert_eq!(effects.needs_scene_lighting(), i == 1);
            assert_eq!(effects.needs_scene_lighting_for_target(targets[i]), i == 1);
        }
        let mut recipes = vec![];
        effects.collect_pso_recipes(
            &EffectPsoView3d {
                color_format: wgpu::TextureFormat::Rgba16Float,
                depth_format: Some(wgpu::TextureFormat::Depth32Float),
                sample_count: 4,
            },
            &mut recipes,
        );
        assert_eq!(
            recipes
                .iter()
                .filter(|r| r.pass == EffectPsoPassKind::ReactiveMask)
                .count(),
            1
        );
    }
}

#[test]
fn downlevel_warmup_rejects_msaa_before_allocating_and_accepts_single_sample() {
    use nara_render_3d::{
        EffectPsoContext3d, EffectPsoPassKind, EffectPsoRecipeKey3d, EffectPsoView3d,
        PsoPrewarmOutcome,
    };
    let (device, _queue) = wgpu::Device::noop(&Default::default());
    let ctx = EffectPsoContext3d {
        device: &device,
        per_sample_shading: false,
        pipeline_cache: None,
        scene_lighting_layout: None,
        allow_dispatch: true,
    };
    let recipe = |sample_count| EffectPsoRecipeKey3d {
        owner: crate::gpu::OWNER,
        view: EffectPsoView3d {
            color_format: wgpu::TextureFormat::Rgba16Float,
            depth_format: Some(wgpu::TextureFormat::Depth32Float),
            sample_count,
        },
        pass: EffectPsoPassKind::SortedTransparency,
        variant: 0,
    };
    let mut effects = super::GpuVfx::default();
    assert!(matches!(
        effects.prewarm(&ctx, &recipe(4)),
        PsoPrewarmOutcome::Unsupported
    ));
    assert!(effects.device.gpu.is_none());
    assert!(matches!(
        effects.prewarm(&ctx, &recipe(1)),
        PsoPrewarmOutcome::Resident { cache_hit: false }
    ));
    assert!(matches!(
        effects.prewarm(&ctx, &recipe(4)),
        PsoPrewarmOutcome::Unsupported
    ));
}

#[test]
fn reactive_replay_culls_offscreen_sources_and_clears_view_demand() {
    use nara_render_3d::RenderFeature3d;
    let mut app = App::new();
    app.add_plugin(SpatialPlugin).unwrap();
    let world = app.world_mut().unwrap();
    let camera = world.spawn(Camera::pbr_3d()).id();
    let billboard = world
        .spawn((
            Billboard3d::default(),
            Transform::from_translation(-Vec3::Z),
            crate::VfxLighting3d {
                lit: false,
                reactive: true,
            },
        ))
        .id();
    let extent = Extent2d::new(64, 64).unwrap();
    let viewport = ViewportRect::from_extent(extent).unwrap();
    let image = RenderImagePacket::new(RenderImage2d::allocate_handle().unwrap(), extent).unwrap();
    let mut views = ExtractedViews::default();
    views.push(ExtractedView {
        view_layers: RenderLayers::DEFAULT.mask(),
        id: RenderViewId::try_acquire().unwrap(),
        camera_entity: camera,
        target: RenderTarget::Image(image.image()),
        viewport,
        mapping: CameraProjection::Orthographic {
            zoom: 1.,
            height: 2.,
            near: 0.1,
            far: 10.,
        }
        .view_mapping(Mat4::IDENTITY, viewport)
        .unwrap()
        .into(),
        order: 0,
        load: ViewLoadOp::Clear(Color::BLACK),
    });
    let packet = build_image_render_frame_packet(
        RenderFrameSourceGeneration::try_acquire().unwrap(),
        0,
        &views,
        image,
    )
    .unwrap()
    .unwrap();
    let view = &views.as_slice()[0];
    let mut replay = super::ReactiveReplay::default();
    app.update_with_delta(Duration::ZERO).unwrap();
    replay.extract(app.world(), &[&packet]);
    assert!(replay.is_active_for_view(view));
    replay.clear_caches();
    assert!(replay.is_active_for_view(view));
    let mut gpu = super::GpuVfx {
        reactive: replay.clone(),
        ..Default::default()
    };
    gpu.clear_caches();
    assert!(gpu.reactive.is_active_for_view(view));
    replay.extract(app.world(), &[]);
    assert!(!replay.is_active_for_view(view));
    app.world_mut()
        .unwrap()
        .get_mut::<Transform>(billboard)
        .unwrap()
        .translation
        .x = 100.;
    app.update_with_delta(Duration::ZERO).unwrap();
    replay.extract(app.world(), &[&packet]);
    assert!(!replay.is_active_for_view(view));
}

#[test]
fn unprepared_cursor_draws_nothing() {
    use nara_render_3d::SortedTransparency3d;
    let (device, _queue) = wgpu::Device::noop(&Default::default());
    let target = device.create_texture(&wgpu::TextureDescriptor {
        label: None,
        size: wgpu::Extent3d::default(),
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: wgpu::TextureFormat::Rgba8Unorm,
        usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
        view_formats: &[],
        texture_binding_view_dimension: None,
    });
    let view = target.create_view(&Default::default());
    let mut encoder = device.create_command_encoder(&Default::default());
    let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
        color_attachments: &[Some(wgpu::RenderPassColorAttachment {
            view: &view,
            depth_slice: None,
            resolve_target: None,
            ops: Default::default(),
        })],
        ..Default::default()
    });
    assert_eq!(super::GpuVfx::default().draw_before(&mut pass, 0.), 0);
}

#[test]
fn reactive_replay_persists_buffers_and_resets_across_worlds() {
    use nara_render_3d::RenderFeature3d;
    let extent = Extent2d::new(64, 64).unwrap();
    let viewport = ViewportRect::from_extent(extent).unwrap();
    let image = RenderImagePacket::new(RenderImage2d::allocate_handle().unwrap(), extent).unwrap();
    let generation = RenderFrameSourceGeneration::try_acquire().unwrap();
    let mut replay = super::ReactiveReplay::default();
    for index in 0..2u64 {
        let mut app = App::new();
        app.add_plugin(SpatialPlugin).unwrap();
        let world = app.world_mut().unwrap();
        let camera = world.spawn(Camera::pbr_3d()).id();
        world.spawn((
            Billboard3d::default(),
            Transform::from_translation(-Vec3::Z),
            crate::VfxLighting3d {
                lit: false,
                reactive: true,
            },
        ));
        let mut views = ExtractedViews::default();
        views.push(ExtractedView {
            view_layers: RenderLayers::DEFAULT.mask(),
            id: RenderViewId::try_acquire().unwrap(),
            camera_entity: camera,
            target: RenderTarget::Image(image.image()),
            viewport,
            mapping: CameraProjection::Orthographic {
                zoom: 1.,
                height: 2.,
                near: 0.1,
                far: 10.,
            }
            .view_mapping(Mat4::IDENTITY, viewport)
            .unwrap()
            .into(),
            order: 0,
            load: ViewLoadOp::Clear(Color::BLACK),
        });
        let packet = build_image_render_frame_packet(generation, index, &views, image)
            .unwrap()
            .unwrap();
        app.update_with_delta(Duration::ZERO).unwrap();
        replay.extract(app.world(), &[&packet]);
        assert!(replay.is_active_for_view(&packet.views()[0]));
        assert!(replay.scene.items.is_empty() && replay.scene.styles.is_empty());
        assert!(replay.scene.items.capacity() > 0 && replay.scene.styles.capacity() > 0);
    }
}

#[test]
fn msaa_cpu_reactive_mask_binds_declared_single_sample_depth_only() {
    use nara_render_3d::{FeatureSurfaceOutputs, Gpu3dPass, RenderFeature3d};
    use nara_render_core::{
        ViewPipelineId,
        gpu::{
            GpuAllocationId, GpuDeviceRequirements, GpuShaderContract, GraphPass, PostProcessPass,
            PostProcessStage, RenderPassContext, WgpuRenderError,
        },
        graph::PassId,
    };
    use std::sync::{Arc, Mutex};

    assert!(!crate::shader::builtin::VFX().contains("fs_vfx_mask_msaa"));

    struct ConsumeReactiveMask;
    impl PostProcessPass for ConsumeReactiveMask {
        fn required_view_transients(&self) -> &[&'static str] {
            &[nara_render_3d::Render3dShared::REACTIVE_MASK_LABEL]
        }
        fn record(
            &mut self,
            _: &mut RenderPassContext<'_>,
            graph: GraphPass<'_>,
        ) -> Result<(), WgpuRenderError> {
            let mask = graph.read(1)?;
            assert_eq!(mask.target.format, wgpu::TextureFormat::R8Unorm);
            assert_eq!(mask.texture.unwrap().sample_count(), 1);
            Ok(())
        }
    }

    type ObservedDepth = (u32, Option<GpuAllocationId>);

    struct ReactiveDepthProbe {
        inner: super::ReactiveReplay,
        observed: Arc<Mutex<Vec<ObservedDepth>>>,
    }
    impl RenderFeature3d for ReactiveDepthProbe {
        fn name(&self) -> &'static str {
            self.inner.name()
        }
        fn descriptor(&self) -> nara_render_3d::FeatureDescriptor {
            self.inner.descriptor()
        }
        fn extract(&mut self, world: &World, frames: &[&nara_render_core::RenderFramePacket]) {
            self.inner.extract(world, frames);
        }
        fn is_active_for_view(&self, view: &ExtractedView) -> bool {
            self.inner.is_active_for_view(view)
        }
        fn prepare_surface_output(
            &mut self,
            output: FeatureSurfaceOutputs,
            context: &mut nara_render_3d::RenderFeature3dPrepare<'_, '_>,
            view: &nara_render_3d::RenderFeature3dView<'_>,
        ) -> Result<(), WgpuRenderError> {
            if output == FeatureSurfaceOutputs::ReactiveMask {
                let depth = view.raster_depth.expect("1x resolved depth");
                self.observed
                    .lock()
                    .unwrap()
                    .push((depth.texture().sample_count(), view.raster_depth_residency));
            }
            self.inner.prepare_surface_output(output, context, view)
        }
        fn draw_surface_output(
            &mut self,
            output: FeatureSurfaceOutputs,
            pass: &mut wgpu::RenderPass<'_>,
            view: &nara_render_3d::RenderFeature3dView<'_>,
        ) -> Result<(), WgpuRenderError> {
            self.inner.draw_surface_output(output, pass, view)
        }
        fn clear_caches(&mut self) {
            self.inner.clear_caches();
        }
    }

    let mut instance = wgpu::InstanceDescriptor::new_without_display_handle();
    instance.backends = wgpu::Backends::NOOP;
    instance.backend_options.noop = wgpu::NoopBackendOptions {
        enable: true,
        limits: Some(wgpu::Limits::default()),
        features: Some(wgpu::Features::empty()),
        ..Default::default()
    };
    let gpu = GpuContext::request_with_requirements(
        wgpu::Instance::new(instance),
        None,
        GpuDeviceRequirements {
            contract: GpuShaderContract::Restricted,
            required_limits: wgpu::Limits::default(),
            ..Default::default()
        },
    )
    .unwrap();

    let mut app = App::new();
    app.add_plugin(SpatialPlugin).unwrap();
    vfx::install(&mut app).unwrap();
    let world = app.world_mut().unwrap();
    let camera = world
        .spawn((
            Camera {
                pipeline: nara_render_data::CameraPipeline::Pbr3d(
                    nara_render_data::Pbr3dCameraConfig {
                        msaa: MsaaSamples::X4,
                        ..Default::default()
                    },
                ),
                ..Camera::pbr_3d()
            },
            HdrSettings::linear(),
            nara_render_data_3d::TaaSettings::default(),
        ))
        .id();
    let mut emitter = ParticleEmitter3d::new(ParticleSettings3d {
        rate: 0.0,
        velocity_spread: Vec3::ZERO,
        size: LifetimeCurve::constant(0.5),
        color: LifetimeCurve::constant(Color::rgb(1.0, 0.2, 0.2)),
        ..Default::default()
    });
    emitter.burst(1);
    world.spawn((
        emitter,
        Transform::from_translation(-Vec3::Z * 2.0),
        crate::VfxLighting3d {
            lit: false,
            reactive: true,
        },
    ));
    app.update_with_delta(Duration::ZERO).unwrap();

    let effects = crate::gpu::Effects::default();
    let replay = effects.transparency.reactive.clone();
    let mask_groups = replay.device.mask_groups.clone();
    let observed = Arc::new(Mutex::new(Vec::new()));
    let mut pass = Gpu3dPass::default();
    pass.register_feature(effects.transparency.atmosphere.clone());
    pass.register_feature(ReactiveDepthProbe {
        inner: replay,
        observed: observed.clone(),
    });
    pass.set_effects(effects);

    let mut renderer = Renderer::new(gpu);
    renderer
        .passes_mut()
        .register_view_pass(ViewPipelineId::RENDER_3D, pass)
        .unwrap();
    renderer
        .passes_mut()
        .register_pipeline_post_process(
            ViewPipelineId::RENDER_3D,
            PassId("test.consume_reactive_mask"),
            PostProcessStage::AfterView,
            ConsumeReactiveMask,
        )
        .unwrap();

    let extent = Extent2d::new(64, 64).unwrap();
    let viewport = ViewportRect::from_extent(extent).unwrap();
    let image = RenderImagePacket::new(RenderImage2d::allocate_handle().unwrap(), extent).unwrap();
    let mut views = ExtractedViews::default();
    views.push(ExtractedView {
        view_layers: RenderLayers::DEFAULT.mask(),
        id: RenderViewId::try_acquire().unwrap(),
        camera_entity: camera,
        target: RenderTarget::Image(image.image()),
        viewport,
        mapping: CameraProjection::Orthographic {
            zoom: 1.,
            height: 2.,
            near: 0.1,
            far: 10.,
        }
        .view_mapping(Mat4::IDENTITY, viewport)
        .unwrap()
        .into(),
        order: 0,
        load: ViewLoadOp::Clear(Color::BLACK),
    });
    let packet = build_image_render_frame_packet(
        RenderFrameSourceGeneration::try_acquire().unwrap(),
        0,
        &views,
        image,
    )
    .unwrap()
    .unwrap();
    let input = RenderInput::capture(app.world(), packet);
    renderer.render_to_image(app.world(), &input).unwrap();

    let seen = observed.lock().unwrap();
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].0, 1, "3d.reactive_mask must provide 1x depth");
    let depth_id = seen[0].1.expect("declared 1x depth residency token");
    let guard = mask_groups.lock();
    let cache = &guard
        .as_ref()
        .expect("reactive mask bind group cache")
        .value;
    assert_eq!(cache.len(), 1);
    assert!(
        cache.binds(depth_id),
        "reactive mask group must bind only 3d.reactive_mask's declared 1x depth"
    );
}
