use std::{f32::consts::FRAC_PI_2, sync::Arc, time::Duration};

use nara_asset::{
    Assets, allocate_anonymous_handle,
    image::{ImageAsset, ImageColorSpace, ImageExtent, ImageFormat},
    model::{
        AlphaMode, Material3dAsset, Material3dDescriptor, MeshAsset, MeshAttributes, ShadingModel3d,
    },
};
use nara_core::{Color, Mat4, Quat, Vec2, Vec3, camera::rh::view::look_at_mat4};
use nara_ecs::{Entity, Schedule, World};
use nara_render_core::{
    Extent2d, ExtractedView, ExtractedViews, RenderFrameSourceGeneration, RenderFrameTarget,
    RenderImage2d, RenderImagePacket, RenderTarget, RenderViewId, ViewLoadOp, ViewportRect,
    build_image_render_frame_packet,
    gpu::{
        GpuContext, RenderInput, RenderReport, Renderer, WgpuImageOutput, post_process::HdrSettings,
    },
};
use nara_render_data::RenderLayers;
use nara_scene::spatial::{Transform, propagate_spatial, register_spatial};

use nara_render_3d::{
    Camera, CameraProjection, DirectionalLight, Fog3d, FogMode3d, Mesh3d, MsaaSamples,
    ShaderMaterial3d, StandardMaterial,
};

use crate::common::{capture_pixels, pass_with_vfx, read_image};
use nara_vfx_3d::{Billboard3d, Decal3d, DecalCoverage3d, DecalMaterial3d, NotDecalReceiver};

fn wait_for_submission(gpu: &GpuContext, submission: Option<wgpu::SubmissionIndex>) {
    let timeout = if gpu.adapter().get_info().device_type == wgpu::DeviceType::Cpu {
        Duration::from_secs(90)
    } else {
        Duration::from_secs(10)
    };
    gpu.device()
        .poll(wgpu::PollType::Wait {
            submission_index: submission,
            timeout: Some(timeout),
        })
        .unwrap();
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn decals_project_onto_visible_opaque_depth_before_translucency() {
    let mut world = World::new();
    let color = |rgb: &str| {
        ShaderMaterial3d::from_wgsl(&format!(
            "fn lighting_custom(input: LightingCustomInput) -> vec3f {{ return vec3f({rgb}); }}"
        ))
        .unwrap()
    };
    world.spawn((rect(Vec2::splat(-0.9), Vec2::splat(0.9), 0.0), color("0.2")));
    world.spawn((
        rect(Vec2::new(-0.55, -0.16), Vec2::new(-0.25, 0.16), 0.30),
        color("0.0, 0.25, 0.30"),
    ));
    let glass = world
        .spawn((
            rect(Vec2::new(0.25, -0.16), Vec2::new(0.55, 0.16), 0.25),
            color("0.0, 0.0, 1.0"),
            StandardMaterial::from_asset(Arc::new(
                Material3dAsset::new(Material3dDescriptor {
                    base_color: Color::rgba(1.0, 1.0, 1.0, 0.5),
                    alpha_mode: AlphaMode::Blend(nara_asset::BlendMode::Premultiplied),
                    ..Default::default()
                })
                .unwrap(),
            )),
        ))
        .id();
    let camera = world.spawn((Camera::pbr_3d(), HdrSettings::linear())).id();
    let decal = world
        .spawn(Decal3d {
            half_extents: Vec3::new(0.68, 0.35, 0.04),
            color: Color::rgb(1.0, 0.0, 0.0),
            coverage: DecalCoverage3d::Box { feather: 0.0 },
            order: 0,
            ..Default::default()
        })
        .id();
    register_spatial(&mut world);
    let mut spatial = Schedule::default();
    spatial.add_systems(propagate_spatial);
    spatial.run(&mut world);
    let mut probe = Probe::new(
        camera,
        Mat4::from_translation(Vec3::Z * 2.0),
        CameraProjection::Orthographic {
            zoom: 1.0,
            height: 2.0,
            near: 0.1,
            far: 10.0,
        },
    );
    for (frame, msaa) in [(1, MsaaSamples::Off), (2, MsaaSamples::X4)] {
        world
            .get_mut::<Camera>(camera)
            .unwrap()
            .pbr_mut()
            .unwrap()
            .msaa = msaa;
        let (output, _) = probe.render(&world, frame);
        let pixels = read_image(&probe.gpu, &output);
        let at = |x, y| probe.pixel(&pixels, Vec3::new(x, y, 0.0));
        let hit = at(0.0, 0.0);
        let hidden = at(-0.4, 0.0);
        let glass = at(0.4, 0.0);
        let outside = at(0.0, 0.65);
        assert_eq!(hit, [255, 0, 0, 255]);
        assert!(
            hidden[0] == 0 && hidden[1] > 100 && hidden[2] > hidden[1],
            "{msaa:?}: {hidden:?}"
        );
        assert!(
            glass[0].abs_diff(188) <= 2 && glass[1] == 0 && glass[2].abs_diff(188) <= 2,
            "{msaa:?}: {glass:?}"
        );
        assert!(
            outside[0] > 100 && outside[0] == outside[1] && outside[1] == outside[2],
            "{msaa:?}: {outside:?}"
        );
        if msaa == MsaaSamples::X4 {
            let edge = at(-0.55, 0.0);
            assert!(edge[0] > 100 && edge[0] < 245 && edge[2] > 60, "{edge:?}");
        }
    }
    for frame in 3..=10 {
        let (output, report) = probe.render(&world, frame);
        drop(output);
        wait_for_submission(&probe.gpu, report.submission);
        assert_eq!(report.work.created_buffer_calls, 0);
        assert_eq!(report.work.created_texture_calls, 0);
    }
    // With no transparent pass and all decals culled in capture, opaque rendering resolves
    // directly into the destination.
    world.despawn(glass);
    world.get_mut::<Transform>(decal).unwrap().translation.x = 40.0;
    spatial.run(&mut world);
    let (output, _) = probe.render(&world, 11);
    let pixels = read_image(&probe.gpu, &output);
    let receiver = probe.pixel(&pixels, Vec3::ZERO);
    assert_eq!(receiver, probe.pixel(&pixels, Vec3::Y * 0.65));
    assert!(receiver[0] > 100);

    // Cluster row 4 starts at 4 * 64 / 9, inside pixel row 28. The projector covers
    // the standard 4x sample at (0.375, 0.125) in row 3. The pixel center is in row 4.
    let units_per_pixel = 2.0 / 64.0;
    let sample_point = Vec3::new(32.375 - 32.0, 32.0 - 28.125, 0.0) * units_per_pixel;
    world.get_mut::<Decal3d>(decal).unwrap().half_extents =
        Vec3::new(0.25, 0.10, 0.05) * units_per_pixel;
    world.get_mut::<Transform>(decal).unwrap().translation = sample_point;
    spatial.run(&mut world);
    let (output, _) = probe.render(&world, 12);
    let pixels = read_image(&probe.gpu, &output);
    let hit = probe.pixel(&pixels, sample_point);
    assert!(
        hit[0] > receiver[0] + 10 && hit[1] < receiver[1] && hit[1] == hit[2],
        "decal at a cluster boundary: {receiver:?} -> {hit:?}"
    );
    probe.renderer.check_errors().unwrap();
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn textured_decals_composite_in_order_on_visible_receivers_in_the_camera_layers() {
    let mut world = World::new();
    let layer = RenderLayers::layer(5);
    let camera = world
        .spawn((
            Camera::pbr_3d().with_render_layers(RenderLayers::DEFAULT.union(layer)),
            HdrSettings::linear(),
        ))
        .id();
    let gray = unlit(Color::rgb(0.2, 0.2, 0.2));
    world.spawn((rect(Vec2::splat(-0.9), Vec2::splat(0.9), 0.0), gray.clone()));
    // The left edge crosses the center of a raster pixel with two samples on each side.
    let edge_x = -0.484375;
    world.spawn((
        rect(Vec2::new(edge_x, 0.40), Vec2::new(-0.26, 0.83), 0.12),
        gray.clone(),
        NotDecalReceiver,
    ));
    world.spawn((
        rect(Vec2::splat(-0.72), Vec2::splat(-0.40), -0.12),
        gray,
        NotDecalReceiver,
    ));

    let texture = allocate_anonymous_handle::<ImageAsset>().unwrap();
    world.get_resource_or_init::<Assets<ImageAsset>>().insert(
        texture,
        ImageAsset::new(
            ImageExtent::new(2, 2),
            ImageFormat::Rgba8,
            ImageColorSpace::Srgb,
            [
                [255, 0, 0, 255],
                [0, 255, 0, 255],
                [0, 0, 255, 255],
                [255, 255, 255, 0],
            ]
            .concat(),
        )
        .unwrap(),
    );
    let material = DecalMaterial3d {
        texture: Some(texture.into()),
    };
    let decal = Decal3d {
        half_extents: Vec3::new(0.8, 0.8, 0.35),
        color: Color::rgb(1.0, 0.5, 1.0),
        coverage: DecalCoverage3d::Box { feather: 0.0 },
        order: 0,
        ..Default::default()
    };
    world.spawn((decal, material.clone(), layer));
    world.spawn((
        Decal3d {
            half_extents: Vec3::new(0.07, 0.07, 0.35),
            color: Color::rgba(0.0, 1.0, 0.0, 0.5),
            order: 1,
            ..decal
        },
        Transform::from_translation(Vec3::new(-0.61, 0.61, 0.0)),
        layer,
    ));
    world.spawn((
        Decal3d {
            half_extents: Vec3::new(0.11, 0.11, 0.35),
            color: Color::rgba(1.0, 1.0, 1.0, 0.5),
            order: 2,
            ..decal
        },
        Transform::from_translation(Vec3::new(-0.53, 0.53, 0.0)),
        material,
        layer,
    ));

    prepare_world(&mut world);
    let mut probe = Probe::new(
        camera,
        Mat4::from_translation(Vec3::Z * 2.0),
        CameraProjection::Orthographic {
            zoom: 1.0,
            height: 2.0,
            near: 0.1,
            far: 10.0,
        },
    );
    let bare = [124, 124, 124, 255];
    for (frame, samples) in [(1, MsaaSamples::Off), (2, MsaaSamples::X4)] {
        world
            .get_mut::<Camera>(camera)
            .unwrap()
            .pbr_mut()
            .unwrap()
            .msaa = samples;
        let (output, _) = probe.render(&world, frame);
        let pixels = read_image(&probe.gpu, &output);
        let at = |x, y| probe.pixel(&pixels, Vec3::new(x, y, 0.0));
        assert_pixel_near(at(-0.70, 0.48), [255, 0, 0, 255], samples);
        assert_pixel_near(at(0.55, 0.55), [0, 188, 0, 255], samples);
        assert_pixel_near(at(-0.55, -0.55), [0, 0, 255, 255], samples);
        assert_pixel_near(at(0.55, -0.55), bare, samples);
        assert_pixel_near(at(-0.40, 0.55), bare, samples);
        assert_pixel_near(at(-0.609375, 0.609375), [225, 137, 0, 255], samples);
        if samples == MsaaSamples::X4 {
            assert_pixel_near(at(edge_x, 0.72), [203, 89, 89, 255], samples);
        }
        capture_pixels("textured-decals", samples, probe.image.extent(), &pixels);
    }

    world.get_mut::<Camera>(camera).unwrap().render_layers = RenderLayers::DEFAULT;
    let (output, _) = probe.render(&world, 3);
    let pixels = read_image(&probe.gpu, &output);
    assert_pixel_near(
        probe.pixel(&pixels, Vec3::new(-0.70, 0.48, 0.0)),
        bare,
        MsaaSamples::X4,
    );
    probe.renderer.check_errors().unwrap();
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn decals_reject_perpendicular_walls_and_feather_projector_depth() {
    let mut world = World::new();
    let camera = world.spawn((Camera::pbr_3d(), HdrSettings::linear())).id();
    let gray = unlit(Color::rgb(0.2, 0.2, 0.2));
    let floor_rotation = Quat::from_rotation_x(-FRAC_PI_2);
    world.spawn((
        rect(Vec2::new(-1.8, -1.5), Vec2::new(1.8, 0.85), 0.0),
        gray.clone(),
        Transform {
            rotation: floor_rotation,
            ..Transform::IDENTITY
        },
    ));
    world.spawn((rect(Vec2::new(-1.8, 0.0), Vec2::new(1.8, 1.5), -0.85), gray));
    for (center, half_extents) in [
        (Vec3::new(-0.75, 0.0, 0.1), Vec3::new(0.55, 1.15, 1.0)),
        (Vec3::new(0.75, 0.9, 0.1), Vec3::new(0.45, 0.55, 1.0)),
    ] {
        world.spawn((
            Decal3d {
                half_extents,
                color: Color::rgb(1.0, 0.0, 0.0),
                coverage: DecalCoverage3d::Box { feather: 0.0 },
                ..Default::default()
            },
            Transform {
                translation: center,
                rotation: floor_rotation,
                ..Transform::IDENTITY
            },
        ));
    }
    prepare_world(&mut world);
    let camera_pose =
        look_at_mat4(Vec3::new(0.0, 2.7, 4.0), Vec3::new(0.0, 0.5, 0.15), Vec3::Y).inverse();
    let mut probe = Probe::new(camera, camera_pose, TEST_PROJECTION);
    for (frame, samples) in [(1, MsaaSamples::Off), (2, MsaaSamples::X4)] {
        world
            .get_mut::<Camera>(camera)
            .unwrap()
            .pbr_mut()
            .unwrap()
            .msaa = samples;
        let (output, _) = probe.render(&world, frame);
        let pixels = read_image(&probe.gpu, &output);
        let at = |point| probe.pixel(&pixels, point);
        let bare = at(Vec3::new(1.35, 0.0, 0.1));
        assert!(bare[0].abs_diff(124) <= 1, "{samples:?}: {bare:?}");
        assert_eq!(
            at(Vec3::new(-0.75, 0.0, 0.1)),
            [255, 0, 0, 255],
            "{samples:?} floor"
        );
        assert_pixel_near(at(Vec3::new(-0.75, 0.35, -0.85)), bare, samples);
        assert_pixel_near(at(Vec3::new(0.75, 0.0, 0.1)), [203, 89, 89, 255], samples);
    }
    probe.renderer.check_errors().unwrap();
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn decals_and_billboards_match_opaque_fog_without_steady_allocations() {
    let mut world = World::new();
    let camera = world
        .spawn((
            Camera::pbr_3d(),
            HdrSettings::linear(),
            Fog3d {
                mode: FogMode3d::Linear {
                    start: 1.0,
                    end: 9.0,
                },
                color: Color::rgb(0.0, 1.0, 0.0),
                sun_scattering: Color::rgb(0.0, 0.0, 0.5),
                ..Default::default()
            },
        ))
        .id();
    world.spawn((
        DirectionalLight::default(),
        Transform {
            rotation: Quat::from_rotation_y(std::f32::consts::PI),
            ..Transform::IDENTITY
        },
    ));
    let reference = unlit(Color::rgb(0.5, 0.0, 0.0));
    let backing = unlit(Color::BLACK);
    let tint = Color::rgba(1.0, 0.0, 0.0, 0.5);
    let rows = [(0.65, -0.75), (-0.65, -7.0)];
    for (y, z) in rows {
        for (x, material) in [(-1.0, &reference), (0.0, &backing), (1.0, &backing)] {
            let center = Vec2::new(x, y);
            let half_size = Vec2::splat(0.33);
            world.spawn((
                rect(center - half_size, center + half_size, z),
                material.clone(),
            ));
        }
        world.spawn((
            Decal3d {
                half_extents: Vec3::new(0.25, 0.25, 0.08),
                color: tint,
                coverage: DecalCoverage3d::Box { feather: 0.0 },
                ..Default::default()
            },
            Transform::from_translation(Vec3::new(0.0, y, z)),
        ));
        world.spawn((
            Billboard3d {
                size: Vec2::splat(0.5),
                color: tint,
                ..Default::default()
            },
            Transform::from_translation(Vec3::new(1.0, y, z + 0.01)),
        ));
    }
    prepare_world(&mut world);
    let mut probe = Probe::new(camera, Mat4::IDENTITY, TEST_PROJECTION);
    for (frame, samples) in [(1, MsaaSamples::Off), (2, MsaaSamples::X4)] {
        world
            .get_mut::<Camera>(camera)
            .unwrap()
            .pbr_mut()
            .unwrap()
            .msaa = samples;
        let (output, report) = probe.render(&world, frame);
        assert_eq!(
            report.world_instances(RenderFrameTarget::Image(probe.image)),
            10
        );
        let pixels = read_image(&probe.gpu, &output);
        for ((y, z), expected) in rows
            .into_iter()
            .zip([[188, 0, 0, 255], [99, 225, 165, 255]])
        {
            let at = |x| probe.pixel(&pixels, Vec3::new(x, y, z));
            let opaque = at(-1.0);
            assert_pixel_near(opaque, expected, samples);
            assert_pixel_near(at(0.0), opaque, samples);
            assert_pixel_near(at(1.0), opaque, samples);
        }
    }
    for frame in 3..=10 {
        let (output, report) = probe.render(&world, frame);
        drop(output);
        wait_for_submission(&probe.gpu, report.submission);
        assert_eq!(report.work.created_buffer_calls, 0, "frame {frame}");
        assert_eq!(report.work.created_texture_calls, 0, "frame {frame}");
    }
    probe.renderer.check_errors().unwrap();
}

fn assert_pixel_near(actual: [u8; 4], expected: [u8; 4], samples: MsaaSamples) {
    assert!(
        actual
            .into_iter()
            .zip(expected)
            .all(|(a, b)| a.abs_diff(b) <= 2),
        "{samples:?}: {actual:?} != {expected:?}"
    );
}

fn prepare_world(world: &mut World) {
    register_spatial(world);
    let mut spatial = Schedule::default();
    spatial.add_systems(propagate_spatial);
    spatial.run(world);
}

fn unlit(base_color: Color) -> StandardMaterial {
    StandardMaterial::from_asset(Arc::new(
        Material3dAsset::new(Material3dDescriptor {
            base_color,
            shading_model: ShadingModel3d::Unlit,
            ..Default::default()
        })
        .unwrap(),
    ))
}

const TEST_PROJECTION: CameraProjection = CameraProjection::Orthographic {
    zoom: 1.0,
    height: 3.0,
    near: 0.0,
    far: 20.0,
};

struct Probe {
    gpu: GpuContext,
    renderer: Renderer,
    view: ExtractedView,
    views: ExtractedViews,
    image: RenderImagePacket,
    generation: RenderFrameSourceGeneration,
}

impl Probe {
    fn new(camera_entity: Entity, camera_pose: Mat4, projection: CameraProjection) -> Self {
        let gpu = GpuContext::request(
            wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle_from_env()),
            None,
        )
        .unwrap();
        Self::with_gpu(gpu, camera_entity, camera_pose, projection)
    }

    fn with_gpu(
        gpu: GpuContext,
        camera_entity: Entity,
        camera_pose: Mat4,
        projection: CameraProjection,
    ) -> Self {
        let extent = Extent2d::new(88, 80).unwrap();
        let viewport = ViewportRect::new(7, 9, 64, 64).unwrap();
        let image =
            RenderImagePacket::new(RenderImage2d::allocate_handle().unwrap(), extent).unwrap();
        let view = ExtractedView {
            view_layers: nara_render_core::RenderLayerMask::DEFAULT,
            id: RenderViewId::try_acquire().unwrap(),
            camera_entity,
            target: RenderTarget::Image(image.image()),
            viewport,
            mapping: projection
                .view_mapping(camera_pose, viewport)
                .unwrap()
                .into(),
            order: 0,
            load: ViewLoadOp::Clear(Color::BLACK),
        };
        let mut views = ExtractedViews::default();
        views.push(view);
        let mut renderer = Renderer::new(gpu.clone());
        renderer
            .passes_mut()
            .register_view_pass(nara_render_core::ViewPipelineId::RENDER_3D, pass_with_vfx())
            .unwrap();
        Self {
            gpu,
            renderer,
            view,
            views,
            image,
            generation: RenderFrameSourceGeneration::try_acquire().unwrap(),
        }
    }

    fn render(&mut self, world: &World, frame: u64) -> (WgpuImageOutput, RenderReport) {
        let updated: Vec<_> = self
            .views
            .as_slice()
            .iter()
            .copied()
            .map(|mut view| {
                if let Some(camera) = world.get::<Camera>(view.camera_entity) {
                    view.view_layers = camera.render_layers.mask();
                }
                view
            })
            .collect();
        self.views.clear();
        for view in updated {
            self.views.push(view);
        }
        if let Some(first) = self.views.as_slice().first() {
            self.view.view_layers = first.view_layers;
        }
        let packet =
            build_image_render_frame_packet(self.generation, frame, &self.views, self.image)
                .unwrap()
                .unwrap();
        self.renderer
            .render_to_image(world, &RenderInput::capture(world, packet))
            .unwrap()
    }

    fn pixel(&self, pixels: &[[u8; 4]], point: Vec3) -> [u8; 4] {
        let raster = self.view.world_to_viewport_3d(point).unwrap();
        pixels[(raster.y as u32 * self.image.extent().width + raster.x as u32) as usize]
    }
}

#[test]
fn projected_decal_excludes_only_the_marked_foreground() {
    use std::task::{Context, Poll, Waker};
    let instance =
        wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle_from_env());
    // Native WGPU enumerates synchronously. Device creation and validation errors must fail.
    let adapters = std::pin::pin!(instance.enumerate_adapters(wgpu::Backends::all()));
    if matches!(adapters.poll(&mut Context::from_waker(Waker::noop())), Poll::Ready(list) if list.is_empty())
    {
        eprintln!("Skipping projected decal test: no native adapter");
        return;
    }
    let gpu = GpuContext::request(instance.clone(), None).unwrap();
    let info = gpu.adapter().get_info();
    let mut world = World::new();
    let camera = world
        .spawn((
            Camera {
                pipeline: nara_render_data::CameraPipeline::Pbr3d(
                    nara_render_data::Pbr3dCameraConfig {
                        msaa: MsaaSamples::Off,
                        ..Default::default()
                    },
                ),

                ..Camera::pbr_3d()
            },
            HdrSettings::linear(),
        ))
        .id();
    world.spawn((
        rect(Vec2::splat(-0.9375), Vec2::splat(0.9375), 0.0),
        unlit(Color::rgb(0.2, 0.2, 0.2)),
    ));
    let foreground = world
        .spawn((
            rect(Vec2::new(-0.5, -0.375), Vec2::new(0.0, 0.375), 0.125),
            unlit(Color::rgb(0.0, 0.25, 0.5)),
        ))
        .id();
    let mut probe = Probe::with_gpu(
        gpu,
        camera,
        Mat4::from_translation(Vec3::Z * 2.0),
        CameraProjection::Orthographic {
            zoom: 1.0,
            height: 2.0,
            near: 0.1,
            far: 10.0,
        },
    );
    let mut capture = |world: &mut World, frame| {
        prepare_world(world);
        let (output, _) = probe.render(world, frame);
        read_image(&probe.gpu, &output)
    };
    let bare = capture(&mut world, 1);
    world.spawn(
        Decal3d::new(Vec3::new(0.75, 0.5, 0.25))
            .with_color(Color::rgb(1.0, 0.0, 0.0))
            .with_coverage(DecalCoverage3d::Box { feather: 0.0 }),
    );
    let projected = capture(&mut world, 2);
    world.entity_mut(foreground).insert(NotDecalReceiver);
    let masked = capture(&mut world, 3);
    probe.renderer.check_errors().unwrap();

    // Pixel-aligned rectangles in the 64 x 64 viewport. Check for spill outside the box too.
    let extent = probe.image.extent();
    let mut excluded = 0;
    let mut retained = 0;
    for y in 0..64 {
        for x in 0..64 {
            let i = ((probe.view.viewport.physical_y + y) * extent.width
                + probe.view.viewport.physical_x
                + x) as usize;
            if !(8..56).contains(&x) || !(16..48).contains(&y) {
                assert_pixel_near(projected[i], bare[i], MsaaSamples::Off);
                assert_pixel_near(masked[i], bare[i], MsaaSamples::Off);
                continue;
            }
            let front = (16..32).contains(&x) && (20..44).contains(&y);
            let original = if front {
                [0, 137, 188, 255]
            } else {
                [124, 124, 124, 255]
            };
            assert_pixel_near(bare[i], original, MsaaSamples::Off);
            assert_pixel_near(projected[i], [255, 0, 0, 255], MsaaSamples::Off);
            if front {
                assert_pixel_near(masked[i], bare[i], MsaaSamples::Off);
                excluded += 1;
            } else {
                assert_pixel_near(masked[i], projected[i], MsaaSamples::Off);
                retained += 1;
            }
        }
    }
    assert_eq!((excluded, retained), (384, 1152));
    eprintln!(
        "{} {:?}: projected={}, excluded={excluded}, retained={retained}",
        info.name,
        info.backend,
        excluded + retained
    );
    if let Some(directory) = std::env::var_os("NARA_TEST_READBACK_DIR") {
        let pixels: Vec<_> = (0..extent.height as usize)
            .flat_map(|row| {
                let width = extent.width as usize;
                [&bare, &projected, &masked]
                    .into_iter()
                    .flat_map(move |image| image[row * width..(row + 1) * width].iter().copied())
            })
            .collect();
        nara_render_host::write_rgba8_png(
            std::path::PathBuf::from(directory).join("projected-decal.png"),
            extent.width * 3,
            extent.height,
            bytemuck::cast_slice(&pixels),
        )
        .unwrap();
    }
}

fn rect(min: Vec2, max: Vec2, z: f32) -> Mesh3d {
    Mesh3d::from_mesh(Arc::new(
        MeshAsset::new(
            [min, Vec2::new(max.x, min.y), max, Vec2::new(min.x, max.y)]
                .map(|point| point.extend(z))
                .to_vec(),
            vec![0, 1, 2, 0, 2, 3],
            MeshAttributes {
                normals: Some(vec![Vec3::Z; 4]),
                ..Default::default()
            },
        )
        .unwrap(),
    ))
}

#[test]
#[ignore = "requires a native Vulkan adapter"]
fn view_visibility_decals_follow_camera_exclusions_on_same_layer() {
    let mut world = World::new();
    let decal = world
        .spawn(Decal3d {
            half_extents: Vec3::splat(0.5),
            color: Color::rgb(1.0, 0.0, 0.0),
            ..Default::default()
        })
        .id();
    world.spawn((rect(Vec2::splat(-1.0), Vec2::ONE, 0.0), unlit(Color::WHITE)));
    let [first, second] =
        [(); 2].map(|_| world.spawn((Camera::pbr_3d(), HdrSettings::linear())).id());
    world
        .entity_mut(second)
        .insert(nara_render_3d::CameraEntityExclusions3d([decal].into()));
    prepare_world(&mut world);
    let mut probe = Probe::new(
        first,
        Mat4::from_translation(Vec3::Z * 2.0),
        CameraProjection::Orthographic {
            zoom: 1.0,
            height: 2.0,
            near: 0.1,
            far: 10.0,
        },
    );
    probe.views = ExtractedViews::default();
    for (i, camera_entity) in [first, second].into_iter().enumerate() {
        probe.views.push(ExtractedView {
            view_layers: nara_render_core::RenderLayerMask::DEFAULT,
            id: RenderViewId::try_acquire().unwrap(),
            camera_entity,
            order: i as i32,
            viewport: ViewportRect::new(i as u32 * 44, 0, 44, 44).unwrap(),
            load: if i == 0 {
                ViewLoadOp::Clear(Color::BLACK)
            } else {
                ViewLoadOp::Load
            },
            ..probe.view
        });
    }
    let (output, _) = probe.render(&world, 1);
    let pixels = read_image(&probe.gpu, &output);
    assert_eq!(pixels[22 * 88 + 22], [255, 0, 0, 255]);
    assert_eq!(pixels[22 * 88 + 66], [255; 4]);
}

#[test]
#[ignore = "requires a native Vulkan adapter"]
fn decal_512_composites_over_all_earlier_projectors() {
    let mut world = World::new();
    let camera = world.spawn((Camera::pbr_3d(), HdrSettings::linear())).id();
    world.spawn((rect(Vec2::splat(-1.0), Vec2::ONE, 0.0), unlit(Color::WHITE)));
    for order in (0..512).rev() {
        world.spawn(Decal3d {
            order,
            color: if order == 511 {
                Color::rgb(0.0, 1.0, 0.0)
            } else {
                Color::rgb(1.0, 0.0, 0.0)
            },
            ..Default::default()
        });
    }
    prepare_world(&mut world);
    let mut probe = Probe::new(
        camera,
        Mat4::from_translation(Vec3::Z * 2.0),
        CameraProjection::Orthographic {
            zoom: 1.0,
            height: 2.0,
            near: 0.1,
            far: 10.0,
        },
    );
    let (output, report) = probe.render(&world, 1);
    let pixels = read_image(&probe.gpu, &output);
    assert_eq!(probe.pixel(&pixels, Vec3::ZERO), [0, 255, 0, 255]);
    assert_eq!(
        report.world_instances(nara_render_core::RenderFrameTarget::Image(probe.image)),
        513
    );
}

#[test]
#[ignore = "requires a native Vulkan adapter"]
fn two_views_batch_4096_alternating_decals_into_one_run_per_view() {
    let mut world = World::new();
    world.init_resource::<nara_vfx_3d::DecalDiagnostics>();
    let cameras = [(); 2].map(|_| world.spawn((Camera::pbr_3d(), HdrSettings::linear())).id());
    world.spawn((rect(Vec2::splat(-1.0), Vec2::ONE, 0.0), unlit(Color::WHITE)));
    let image = allocate_anonymous_handle::<ImageAsset>().unwrap();
    world.get_resource_or_init::<Assets<ImageAsset>>().insert(
        image,
        ImageAsset::new(
            ImageExtent::new(1, 1),
            ImageFormat::Rgba8,
            ImageColorSpace::Linear,
            vec![0, 255, 0, 255],
        )
        .unwrap(),
    );
    for order in 0..2048 {
        let mut entity = world.spawn(Decal3d {
            order,
            color: Color::WHITE,
            ..Default::default()
        });
        if order % 2 == 1 {
            entity.insert(DecalMaterial3d::from_image(image));
        }
    }
    prepare_world(&mut world);
    let mut probe = Probe::new(
        cameras[0],
        Mat4::from_translation(Vec3::Z * 2.0),
        CameraProjection::Orthographic {
            zoom: 1.0,
            height: 2.0,
            near: 0.1,
            far: 10.0,
        },
    );
    probe.views = ExtractedViews::default();
    for (i, camera_entity) in cameras.into_iter().enumerate() {
        probe.views.push(ExtractedView {
            view_layers: nara_render_core::RenderLayerMask::DEFAULT,
            id: RenderViewId::try_acquire().unwrap(),
            camera_entity,
            order: i as i32,
            viewport: ViewportRect::new(i as u32 * 44, 0, 44, 44).unwrap(),
            load: if i == 0 {
                ViewLoadOp::Clear(Color::BLACK)
            } else {
                ViewLoadOp::Load
            },
            ..probe.view
        });
    }
    for frame in 1..=6 {
        let (output, report) = probe.render(&world, frame);
        let pixels = read_image(&probe.gpu, &output);
        for x in [22, 66] {
            assert_eq!(pixels[22 * 88 + x], [0, 255, 0, 255]);
        }
        assert_eq!(
            report.world_instances(RenderFrameTarget::Image(probe.image)),
            4098
        );
        let stats = world.resource::<nara_vfx_3d::DecalDiagnostics>().latest();
        assert_eq!(
            (
                stats.visible,
                stats.admitted,
                stats.dropped,
                stats.projected_draw_runs
            ),
            (2048, 2048, 0, 1)
        );
        assert!(stats.cluster_bytes > 0);
        if frame >= 5 {
            assert_eq!(report.work.total_bind_group_calls(), 0);
        }
    }
}
