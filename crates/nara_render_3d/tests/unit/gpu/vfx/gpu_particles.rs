use std::{mem::offset_of, sync::Arc, time::Duration};

use nara_app::App;
use nara_asset::model::{
    Material3dAsset, Material3dDescriptor, MeshAsset, MeshAttributes, ShadingModel3d,
};
use nara_core::{Color, Vec2};
use nara_render_core::{
    Extent2d, ExtractedViews, RenderFrameBuilder, RenderFrameSourceGeneration, RenderImage2d,
    RenderImagePacket, RenderTarget, RenderTargetDependency, ViewLoadOp, ViewportRect,
    build_image_render_frame_packet,
    gpu::{GpuContext, RenderInput, Renderer, post_process::HdrSettings},
};
use nara_scene::{
    FloatingOrigin3d, FloatingOriginSettings3d, WorldOriginOffset3d,
    spatial::{Spatial3dPlugin, SpatialPlugin, Transform3d},
};

use super::*;
use crate::{
    Camera3d, Gpu3dPass, Mesh3d, MsaaSamples, Projection3d, StandardMaterial,
    gpu::readback::{capture_pixels, read_image},
    vfx,
};

#[test]
fn particle_driver_prefers_the_image_that_the_primary_window_samples() {
    use nara_window::{Window, WindowResolution};

    let mut world = World::new();
    let main = world.spawn(RenderLayers::DEFAULT.with(2)).id();
    let image_camera = world.spawn(RenderLayers::DEFAULT).id();
    let extent = Extent2d::new(64, 64).unwrap();
    let viewport = ViewportRect::from_extent(extent).unwrap();
    let mapping = Projection3d::default()
        .view_mapping(Mat4::IDENTITY, viewport)
        .unwrap()
        .into();
    let image = RenderImagePacket::new(RenderImage2d::allocate_handle().unwrap(), extent).unwrap();
    let preferred = RenderViewId::try_acquire().unwrap();
    let tied = RenderViewId::try_acquire().unwrap();
    let window_view = RenderViewId::try_acquire().unwrap();
    let mut views = ExtractedViews::default();
    for (id, camera_entity, target, order) in [
        (window_view, main, RenderTarget::PrimaryWindow, -100),
        (tied, image_camera, RenderTarget::Image(image.image()), 0),
        (
            preferred,
            image_camera,
            RenderTarget::Image(image.image()),
            0,
        ),
        (
            RenderViewId::try_acquire().unwrap(),
            image_camera,
            RenderTarget::Image(image.image()),
            1,
        ),
    ] {
        views.push(ExtractedView {
            id,
            camera_entity,
            target,
            viewport,
            mapping,
            order,
            load: ViewLoadOp::Clear(Color::BLACK),
        });
    }
    let generation = RenderFrameSourceGeneration::try_acquire().unwrap();
    let mut builder = RenderFrameBuilder::new(generation, 0, &views);
    builder.primary_window(Some(WindowId::PRIMARY));
    builder.add_window(
        &Window::new("Primary", WindowResolution::new(64, 64)),
        false,
    );
    builder.add_image(image);
    builder.add_dependency(RenderTargetDependency {
        producer: image.image(),
        consumer: RenderTarget::PrimaryWindow,
    });
    let frame = builder.build().unwrap();
    let plans: Vec<_> = frame.packets().iter().collect();
    assert_eq!(
        plans[0].views()[0].target,
        RenderTarget::Image(image.image())
    );

    let mut particles = GpuParticles::default();
    particles.begin_frame_extraction(&world, &plans, true);
    for plan in plans {
        particles.plan_target(&world, plan);
    }
    assert_eq!(
        driver_for(&particles.drivers, RenderLayers::DEFAULT),
        Some(preferred)
    );
    assert_eq!(
        driver_for(&particles.drivers, RenderLayers::layer(2)),
        Some(window_view)
    );
    assert_eq!(driver_for(&particles.drivers, RenderLayers::layer(3)), None);
}

#[test]
fn gpu_particle_shader_and_storage_layouts_agree() {
    let module = naga::front::wgsl::parse_str(GPU_PARTICLES).unwrap();
    let layout = |binding| {
        let (_, global) = module
            .global_variables
            .iter()
            .find(|(_, value)| value.binding == Some(naga::ResourceBinding { group: 0, binding }))
            .unwrap();
        &module.types[global.ty].inner
    };
    let naga::TypeInner::Struct { members, span } = layout(0) else {
        panic!("GPU particle parameters must be a struct");
    };
    assert_eq!(*span as usize, size_of::<Params>());
    let fields = [
        ("view_proj", offset_of!(Params, view_proj)),
        ("inv_view_proj", offset_of!(Params, inv_view_proj)),
        ("emitter", offset_of!(Params, emitter)),
        ("rotation", offset_of!(Params, rotation)),
        ("right", offset_of!(Params, right)),
        ("up", offset_of!(Params, up)),
        ("viewport", offset_of!(Params, viewport)),
        ("shape", offset_of!(Params, shape)),
        ("initial_velocity", offset_of!(Params, initial_velocity)),
        ("spread", offset_of!(Params, spread)),
        ("gravity_drag", offset_of!(Params, gravity_drag)),
        ("life_size", offset_of!(Params, life_size)),
        ("start_color", offset_of!(Params, start_color)),
        ("end_color", offset_of!(Params, end_color)),
        ("collision", offset_of!(Params, collision)),
        ("time_wind", offset_of!(Params, time_wind)),
        ("counts", offset_of!(Params, counts)),
        ("control", offset_of!(Params, control)),
        ("froxel_range", offset_of!(Params, froxel_range)),
        ("depth_axis", offset_of!(Params, depth_axis)),
        ("camera_high", offset_of!(Params, camera_high)),
        ("camera_low", offset_of!(Params, camera_low)),
        ("emitter_low", offset_of!(Params, emitter_low)),
        ("wind_phase", offset_of!(Params, wind_phase)),
    ];
    assert!(
        members
            .iter()
            .map(|member| (member.name.as_deref().unwrap(), member.offset as usize))
            .eq(fields)
    );
    for binding in [1, 6] {
        assert!(
            matches!(layout(binding), naga::TypeInner::Array { stride, .. }
                if u64::from(*stride) == PARTICLE_STRIDE)
        );
    }
    assert!(matches!(layout(3), naga::TypeInner::Struct { span, .. }
        if u64::from(*span) == INDIRECT_BYTES));
}

#[test]
#[ignore = "requires a native Vulkan adapter"]
fn gpu_particles_draw_and_bounce_with_off_and_x4_msaa() {
    let gpu = GpuContext::request(
        wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle_from_env()),
        None,
    )
    .unwrap();
    let adapter = gpu.adapter().get_info();
    assert_eq!(adapter.backend, wgpu::Backend::Vulkan);
    println!(
        "GPU particle readback on {} ({:?})",
        adapter.name, adapter.backend
    );
    let far = Vec3::new(4_194_304.0, 0.0, 4_194_304.0);
    for (samples, base) in [
        (MsaaSamples::Off, Vec3::ZERO),
        (MsaaSamples::X4, Vec3::ZERO),
        (MsaaSamples::Off, far),
    ] {
        let mut app = App::new();
        app.add_plugins((SpatialPlugin, Spatial3dPlugin)).unwrap();
        vfx::install(&mut app).unwrap();
        let world = app.world_mut().unwrap();
        world.insert_resource(HdrSettings::default());
        let camera = world
            .spawn((
                Camera3d {
                    msaa: samples,
                    ..Default::default()
                },
                Transform3d::from_translation(base),
                RenderLayers::DEFAULT.with(1),
            ))
            .id();
        let auxiliary_camera = world
            .spawn((Camera3d::default(), Transform3d::from_translation(base)))
            .id();
        let wall = Arc::new(
            MeshAsset::new(
                vec![
                    Vec3::new(-1.0, -1.0, -2.0),
                    Vec3::new(1.0, -1.0, -2.0),
                    Vec3::new(1.0, 1.0, -2.0),
                    Vec3::new(-1.0, 1.0, -2.0),
                ],
                vec![0, 1, 2, 0, 2, 3],
                MeshAttributes::default(),
            )
            .unwrap(),
        );
        let wall_material = Arc::new(
            Material3dAsset::new(Material3dDescriptor {
                base_color: Color::BLACK,
                shading_model: ShadingModel3d::Unlit,
                ..Default::default()
            })
            .unwrap(),
        );
        world.spawn((
            Mesh3d(wall),
            StandardMaterial(wall_material),
            Transform3d::from_translation(base),
            RenderLayers::layer(1),
        ));
        let settings = GpuParticleEmitter3d {
            max_particles: 16_384,
            spawn_rate: 0.0,
            burst_queue: 1,
            lifetime_range: nara_core::Vec2::splat(3.0),
            initial_velocity: -Vec3::Z * 3.0,
            velocity_spread: Vec3::ZERO,
            gravity: Vec3::ZERO,
            drag: 0.0,
            start_size: 0.45,
            end_size: 0.45,
            start_color: Color::rgb(1.0, 0.0, 0.0),
            end_color: Color::rgb(1.0, 0.0, 0.0),
            depth_collision: true,
            restitution: 1.0,
            soft_depth: 0.0,
            ..Default::default()
        };
        let bounce = world
            .spawn((
                settings,
                Transform3d::from_translation(base + Vec3::new(-0.5, 0.0, -1.0)),
            ))
            .id();
        let through = world
            .spawn((
                GpuParticleEmitter3d {
                    depth_collision: false,
                    start_color: Color::rgb(0.0, 1.0, 0.0),
                    end_color: Color::rgb(0.0, 1.0, 0.0),
                    ..settings
                },
                Transform3d::from_translation(base + Vec3::new(0.5, 0.0, -1.0)),
            ))
            .id();
        let mut renderer = Renderer::new(gpu.clone());
        renderer
            .passes_mut()
            .register_view_pass(ViewDimension::ThreeD, Gpu3dPass::default())
            .unwrap();
        let extent = Extent2d::new(64, 64).unwrap();
        let viewport = ViewportRect::new(0, 0, 64, 64).unwrap();
        let image =
            RenderImagePacket::new(RenderImage2d::allocate_handle().unwrap(), extent).unwrap();
        let auxiliary_image =
            RenderImagePacket::new(RenderImage2d::allocate_handle().unwrap(), extent).unwrap();
        let main_view = ExtractedView {
            id: RenderViewId::try_acquire().unwrap(),
            camera_entity: camera,
            target: RenderTarget::Image(image.image()),
            viewport,
            mapping: Projection3d::Orthographic {
                viewport_height: 2.0,
                near: 0.1,
                far: 10.0,
            }
            .view_mapping(Mat4::from_translation(base), viewport)
            .unwrap()
            .into(),
            order: 0,
            load: ViewLoadOp::Clear(Color::BLACK),
        };
        let mut views = ExtractedViews::default();
        views.push(ExtractedView {
            id: RenderViewId::try_acquire().unwrap(),
            camera_entity: auxiliary_camera,
            target: RenderTarget::Image(auxiliary_image.image()),
            order: 1,
            ..main_view
        });
        views.push(main_view);
        let generation = RenderFrameSourceGeneration::try_acquire().unwrap();
        for frame in 0..9 {
            if frame == 8 {
                let world = app.world_mut().unwrap();
                world.despawn(bounce);
                world.despawn(through);
            }
            app.update_with_delta(Duration::from_millis(80)).unwrap();
            let mut builder = RenderFrameBuilder::new(generation, frame, &views);
            builder.add_image(auxiliary_image);
            builder.add_image(image);
            builder.add_dependency(RenderTargetDependency {
                producer: image.image(),
                consumer: RenderTarget::Image(auxiliary_image.image()),
            });
            let output = renderer
                .render_frame(app.world(), &builder.build().unwrap(), &[])
                .unwrap();
            let report = output.report;
            if (3..8).contains(&frame) {
                assert_eq!(
                    report.work.created_buffer_calls, 0,
                    "{samples:?} frame {frame}"
                );
                assert_eq!(
                    report.work.created_texture_calls, 0,
                    "{samples:?} frame {frame}"
                );
            }
            if matches!(frame, 0 | 7 | 8) {
                let (_, main) = output
                    .images
                    .iter()
                    .find(|(packet, _)| *packet == image)
                    .unwrap();
                let pixels = read_image(&gpu, main);
                let bounce_px = pixels[32 * 64 + 16];
                let through_px = pixels[32 * 64 + 48];
                assert_eq!(
                    bounce_px[0] > 200,
                    frame != 8,
                    "bounce {samples:?} base {base:?} frame {frame} px={bounce_px:?} through={through_px:?}"
                );
                assert_eq!(
                    through_px[1] > 200,
                    frame == 0,
                    "through {samples:?} base {base:?} frame {frame} px={through_px:?} bounce={bounce_px:?}"
                );
                if frame == 7 {
                    let (_, auxiliary) = output
                        .images
                        .iter()
                        .find(|(packet, _)| *packet == auxiliary_image)
                        .unwrap();
                    let pixels = read_image(&gpu, auxiliary);
                    assert!(pixels[32 * 64 + 16][0] > 200);
                }
            }
        }
    }
}

#[test]
#[ignore = "requires a native Vulkan adapter"]
fn small_cpu_and_gpu_particles_move_and_fade_against_opaque_depth_across_rebases() {
    let gpu = GpuContext::request(
        wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle_from_env()),
        None,
    )
    .unwrap();
    assert_eq!(gpu.adapter().get_info().backend, wgpu::Backend::Vulkan);
    let mut app = App::new();
    app.add_plugins((SpatialPlugin, Spatial3dPlugin)).unwrap();
    vfx::install(&mut app).unwrap();
    let world = app.world_mut().unwrap();
    world.insert_resource(HdrSettings::default());
    world.resource_mut::<FloatingOriginSettings3d>().enabled = false;
    let base = Vec3::new(4_194_304.0, 0.0, 4_194_304.0);
    let samples = MsaaSamples::Off;
    let camera = world
        .spawn((
            Camera3d {
                msaa: samples,
                ..Default::default()
            },
            Transform3d::from_translation(base),
        ))
        .id();
    let anchor = world
        .spawn((FloatingOrigin3d, Transform3d::from_translation(base * 2.0)))
        .id();
    let wall = MeshAsset::new(
        vec![
            Vec3::new(-1.0, -1.0, -1.0625),
            Vec3::new(1.0, -1.0, -1.0625),
            Vec3::new(1.0, 1.0, -1.0625),
            Vec3::new(-1.0, 1.0, -1.0625),
        ],
        vec![0, 1, 2, 0, 2, 3],
        MeshAttributes::default(),
    )
    .unwrap();
    let wall_material = Material3dAsset::new(Material3dDescriptor {
        base_color: Color::BLACK,
        shading_model: ShadingModel3d::Unlit,
        ..Default::default()
    })
    .unwrap();
    world.spawn((
        Mesh3d(Arc::new(wall)),
        StandardMaterial(Arc::new(wall_material)),
        Transform3d::from_translation(base),
    ));
    let red = Color::rgb(1.0, 0.0, 0.0);
    let green = Color::rgb(0.0, 1.0, 0.0);
    let velocity = Vec3::X * 0.5;
    let mut cpu = vfx::ParticleEmitter3d::new(vfx::ParticleSettings3d {
        rate: 0.0,
        lifetime: 3.0,
        velocity,
        velocity_spread: Vec3::ZERO,
        size: vfx::LifetimeCurve::constant(0.125),
        color: vfx::LifetimeCurve::constant(red),
        soft_depth: 0.25,
        ..Default::default()
    });
    cpu.burst(1);
    world.spawn((
        cpu,
        Transform3d::from_translation(base + Vec3::new(0.0, 0.25, -1.0)),
    ));
    world.spawn((
        GpuParticleEmitter3d {
            max_particles: 8,
            spawn_rate: 0.0,
            burst_queue: 1,
            lifetime_range: Vec2::splat(3.0),
            initial_velocity: velocity,
            velocity_spread: Vec3::ZERO,
            gravity: Vec3::ZERO,
            drag: 0.0,
            start_size: 0.125,
            end_size: 0.125,
            start_color: green,
            end_color: green,
            soft_depth: 0.25,
            ..Default::default()
        },
        Transform3d::from_translation(base + Vec3::new(0.0, -0.25, -1.0)),
    ));

    let mut renderer = Renderer::new(gpu.clone());
    renderer
        .passes_mut()
        .register_view_pass(ViewDimension::ThreeD, Gpu3dPass::default())
        .unwrap();
    let extent = Extent2d::new(64, 64).unwrap();
    let viewport = ViewportRect::from_extent(extent).unwrap();
    let image = RenderImagePacket::new(RenderImage2d::allocate_handle().unwrap(), extent).unwrap();
    let generation = RenderFrameSourceGeneration::try_acquire().unwrap();
    let view_id = RenderViewId::try_acquire().unwrap();
    let projection = Projection3d::Orthographic {
        viewport_height: 2.0,
        near: 0.1,
        far: 10.0,
    };
    for frame in 0..=16 {
        if frame == 4 {
            app.world_mut()
                .unwrap()
                .resource_mut::<FloatingOriginSettings3d>()
                .enabled = true;
        }
        if frame == 16 {
            app.world_mut()
                .unwrap()
                .get_mut::<Transform3d>(anchor)
                .unwrap()
                .translation = -base;
        }
        app.update_with_delta(Duration::from_micros(15_625))
            .unwrap();
        let world = app.world();
        let position = world
            .get::<GlobalTransform3d>(camera)
            .unwrap()
            .translation();
        let mut views = ExtractedViews::default();
        views.push(ExtractedView {
            id: view_id,
            camera_entity: camera,
            target: RenderTarget::Image(image.image()),
            viewport,
            mapping: projection
                .view_mapping(Mat4::from_translation(position), viewport)
                .unwrap()
                .into(),
            order: 0,
            load: ViewLoadOp::Clear(Color::BLACK),
        });
        let origin = world.resource::<WorldOriginOffset3d>();
        views.set_world_origin_offset(origin.accumulated_offset);
        let packet = build_image_render_frame_packet(generation, frame, &views, image)
            .unwrap()
            .unwrap();
        let input = RenderInput::capture(world, packet);
        let (output, _) = renderer.render_to_image(world, &input).unwrap();
        if matches!(frame, 0 | 8 | 16) {
            assert_eq!(origin.generation, frame / 8);
            let pixels = read_image(&gpu, &output);
            capture_pixels(
                &format!("small-particles-frame-{frame:02}"),
                samples,
                extent,
                &pixels,
            );
            let column = 32 + frame as usize / 4;
            for (row, channel) in [(24, 0), (40, 1)] {
                let pixel = pixels[row * 64 + column];
                assert!(
                    (110..=155).contains(&pixel[channel]),
                    "frame {frame} at ({column}, {row}): {pixel:?}"
                );
                if frame == 16 {
                    assert_eq!(pixels[row * 64 + 32][channel], 0);
                }
            }
        }
    }
    renderer.check_errors().unwrap();
}
