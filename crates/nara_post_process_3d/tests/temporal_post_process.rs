#![cfg(not(target_family = "wasm"))]

#[path = "temporal/external.rs"]
mod external;
#[path = "temporal/reconstruction.rs"]
mod reconstruction;
#[path = "temporal/upscale.rs"]
mod upscale;
use nara_app::{App, FixedTime};
use nara_asset::{
    AssetPlugin, AssetProductRef, AssetServer, Assets, BlendMode,
    image::{ImageAsset, ImageColorSpace, ImageExtent, ImageFormat, SamplerDescriptor},
    model::{
        AlphaMode, Material3dAsset, Material3dDescriptor, ShadingModel3d, TextureBinding3d,
        TextureUvSet, UvTransform2d,
    },
};
use nara_core::{Color, Quat, Vec2, Vec3};
use nara_ecs::World;
use nara_render_3d::{
    AmbientLight, Camera, CameraLightingCut3d, CameraProjection, DepthOfFieldSettings, Mesh3d,
    MotionBlurSettings, MotionVectors3d, MsaaSamples, Render3dCorePlugin, Render3dShared,
    RenderLayers, SsrSettings, StandardMaterial, TaaSettings, TemporalJitter3d, ViewJitters3d,
    geometry,
};
use nara_render_core::{
    Extent2d, RenderFrameTarget, RenderImage2d, RenderImagePacket, RenderImageTargets,
    RenderPlugin, RenderTarget, ViewportRect,
    gpu::{BloomSettings, RenderFrameOutput, post_process::HdrSettings},
    graph::PassId,
};
use nara_render_host::{
    OffscreenRunner, OffscreenRunnerBuilder, OffscreenRunnerConfig, write_rgba8_png,
};
use nara_scene::spatial::{SpatialPlugin, Transform};

const EXTENT: Extent2d = Extent2d {
    width: 192,
    height: 144,
};
const ORTHOGRAPHIC: CameraProjection = CameraProjection::Orthographic {
    zoom: 1.0,
    height: 4.0,
    near: 0.1,
    far: 40.0,
};
const PERSPECTIVE: CameraProjection = CameraProjection::Perspective {
    fov_y: 0.95,
    near: 0.1,
    far: Some(60.0),
};

fn publish_texture(world: &mut World, handle: nara_asset::Handle<ImageAsset>, image: ImageAsset) {
    let mut states = world.remove_resource::<nara_asset::AssetStates>().unwrap();
    world
        .get_resource_or_init::<Assets<ImageAsset>>()
        .commit_loaded(
            handle,
            image,
            &mut states,
            &mut nara_asset::AssetEvents::new(),
        )
        .unwrap();
    world.insert_resource(states);
}

fn fixture() -> OffscreenRunnerBuilder {
    let (backends, expected) = match std::env::var("WGPU_BACKEND").as_deref() {
        Ok("dx12") => (wgpu::Backends::DX12, wgpu::Backend::Dx12),
        Ok("metal") => (wgpu::Backends::METAL, wgpu::Backend::Metal),
        Ok("vulkan") => (wgpu::Backends::VULKAN, wgpu::Backend::Vulkan),
        #[cfg(target_os = "macos")]
        _ => (wgpu::Backends::METAL, wgpu::Backend::Metal),
        #[cfg(not(target_os = "macos"))]
        _ => (wgpu::Backends::VULKAN, wgpu::Backend::Vulkan),
    };
    let gpu = OffscreenRunner::request_gpu(Some(backends), None).unwrap();
    let adapter = gpu.adapter().get_info();
    assert_eq!(adapter.backend, expected);
    eprintln!(
        "Temporal post-processing on {} ({:?})",
        adapter.name, adapter.backend
    );
    fixture_with_gpu(gpu)
}

fn fixture_with_gpu(gpu: nara_render_core::gpu::GpuContext) -> OffscreenRunnerBuilder {
    let mut app = App::new();
    app.add_plugins((
        AssetPlugin,
        SpatialPlugin,
        RenderPlugin::default(),
        nara_post_process::PostProcessPlugin,
        Render3dCorePlugin,
        nara_post_process_3d::PostProcess3dPlugin,
    ))
    .unwrap();
    OffscreenRunner::builder(gpu, app, EXTENT, OffscreenRunnerConfig::default()).unwrap()
}

fn camera(image: RenderImagePacket, projection: CameraProjection) -> Camera {
    Camera {
        target: RenderTarget::Image(image.image()),
        projection,
        clear_color: Some(Color::BLACK),
        viewport_clear: true,
        ..Camera::pbr_3d()
    }
}

fn image(world: &mut World, extent: Extent2d) -> RenderImagePacket {
    let image = RenderImagePacket::new(RenderImage2d::allocate_handle().unwrap(), extent).unwrap();
    world.resource_mut::<RenderImageTargets>().insert(image);
    image
}

fn cuboid(
    size: Vec3,
    translation: Vec3,
    material: StandardMaterial,
) -> (Mesh3d, Transform, StandardMaterial) {
    (
        Mesh3d::from_mesh(geometry::cuboid(size).unwrap()),
        Transform::from_translation(translation),
        material,
    )
}

fn change(runner: &mut OffscreenRunner, change: impl FnOnce(&mut World)) {
    let outcome = runner
        .runtime_mut()
        .with_driver_scope(|scope| scope.with_world_mut(change))
        .unwrap();
    assert!(outcome.post_operation_fault.is_none());
}

fn frame(runner: &mut OffscreenRunner) -> RenderFrameOutput {
    runner.step(FixedTime::DEFAULT_TIMESTEP).unwrap()
}

fn assert_steady(output: &RenderFrameOutput) {
    assert_no_allocations(output);
    let work = output.report.work;
    assert_eq!(work.created_geometry_bind_group_calls, 0, "{work:?}");
    assert_eq!(work.created_post_process_bind_group_calls, 0, "{work:?}");
}

fn assert_no_allocations(output: &RenderFrameOutput) {
    let work = output.report.work;
    assert_eq!(work.created_buffer_calls, 0, "{work:?}");
    assert_eq!(work.created_texture_calls, 0, "{work:?}");
}

struct Pixels {
    extent: Extent2d,
    rgba: Vec<u8>,
}

impl Pixels {
    fn read(
        runner: &OffscreenRunner,
        output: &RenderFrameOutput,
        image: RenderImagePacket,
    ) -> Self {
        Self {
            extent: image.extent(),
            rgba: runner.readback_target(output, image.image()).unwrap(),
        }
    }

    fn at(&self, x: u32, y: u32) -> [u8; 4] {
        let offset = ((y * self.extent.width + x) * 4) as usize;
        self.rgba[offset..offset + 4].try_into().unwrap()
    }

    fn rgb_difference(&self, previous: &Self) -> u64 {
        self.rgba
            .iter()
            .zip(&previous.rgba)
            .map(|(&a, &b)| u64::from(a.abs_diff(b)))
            .sum()
    }

    fn capture(&self, name: &str) {
        if let Some(directory) = std::env::var_os("NARA_TEMPORAL_POST_CAPTURE_DIR") {
            let path = std::path::PathBuf::from(directory).join(format!("{name}.png"));
            write_rgba8_png(path, self.extent.width, self.extent.height, &self.rgba).unwrap();
        }
    }
}

#[test]
#[ignore = "requires a native Vulkan or DX12 adapter"]
fn mirrored_camera_preserves_single_sided_draws_and_publishes_its_origin_domain() {
    use std::sync::{Arc, Mutex};

    use nara_ecs::Entity;
    use nara_render_3d::{
        FeatureDescriptor, Outline3d, OutlineSettings3d, RenderFeature3d, RenderFeature3dAppExt,
        RenderFeature3dPrepare, RenderFeature3dStage, SELECTION_OUTLINE_3D_PASS_ID, ViewBlackboard,
    };
    use nara_render_core::{ViewPipelineId, gpu::WgpuRenderError};
    use nara_scene::spatial::{ChildOf, OriginExempt};

    struct CameraDomains(Arc<Mutex<Vec<(Entity, bool)>>>);

    impl RenderFeature3d for CameraDomains {
        fn descriptor(&self) -> FeatureDescriptor {
            FeatureDescriptor::new(RenderFeature3dStage::AfterOpaque)
        }

        fn prepare(
            &mut self,
            _: &mut RenderFeature3dPrepare<'_, '_>,
            board: &mut ViewBlackboard<'_, '_>,
        ) -> Result<(), WgpuRenderError> {
            let view = board.attachments();
            self.0
                .lock()
                .unwrap()
                .push((view.view.camera_entity, view.camera_origin_exempt));
            Ok(())
        }
    }

    let mut builder = fixture();
    let domains = Arc::new(Mutex::new(Vec::new()));
    builder
        .app_mut()
        .add_render_feature_3d(ViewPipelineId::RENDER_3D, CameraDomains(domains.clone()))
        .unwrap();
    let primary = builder.primary_image();
    let world = builder.app_mut().world_mut().unwrap();
    let mirrored = image(world, EXTENT);
    let outline = OutlineSettings3d {
        enabled: true,
        color: Color::rgb(0.0, 1.0, 0.0),
        width_px: 2.0,
    };
    let [plain_camera, mirrored_camera] = [primary, mirrored].map(|target| {
        world
            .spawn((
                Camera {
                    pipeline: nara_render_data::CameraPipeline::Pbr3d(
                        nara_render_data::Pbr3dCameraConfig {
                            msaa: MsaaSamples::X4,
                            ..Default::default()
                        },
                    ),

                    ..camera(target, ORTHOGRAPHIC)
                },
                HdrSettings::linear(),
                MotionVectors3d::default(),
                outline,
            ))
            .id()
    });
    let relay = world
        .spawn((
            OriginExempt,
            Transform {
                scale: Vec3::new(-1.0, 1.0, 1.0),
                ..Transform::IDENTITY
            },
        ))
        .id();
    world.entity_mut(mirrored_camera).insert(ChildOf(relay));

    let quad = Mesh3d::from_mesh(geometry::quad(Vec2::splat(0.75)).unwrap());
    for (position, rotation, scale, color) in [
        (
            Vec3::new(-1.0, 0.0, -3.0),
            Quat::IDENTITY,
            Vec3::ONE,
            Color::rgb(1.0, 0.0, 0.0),
        ),
        (
            Vec3::new(1.0, 0.0, -3.0),
            Quat::IDENTITY,
            Vec3::new(-1.0, 1.0, 1.0),
            Color::rgb(0.0, 0.0, 1.0),
        ),
        (
            Vec3::new(0.0, 1.0, -3.0),
            Quat::from_rotation_y(std::f32::consts::PI),
            Vec3::ONE,
            Color::WHITE,
        ),
    ] {
        world.spawn((
            quad.clone(),
            Transform {
                translation: position,
                rotation,
                scale,
            },
            StandardMaterial::unlit(color),
            Outline3d::VISIBLE,
        ));
    }

    let mut runner = builder.start().unwrap();
    let output = frame(&mut runner);
    for (image, label, red_x, blue_x) in [
        (primary, "normal-camera", 60, 132),
        (mirrored, "mirrored-camera", 132, 60),
    ] {
        let target = RenderFrameTarget::Image(image);
        assert!(
            output
                .report
                .shared_outputs(target)
                .contains(&Render3dShared::VELOCITY_LABEL)
        );
        assert!(
            output
                .report
                .pass_ids(target)
                .contains(&SELECTION_OUTLINE_3D_PASS_ID)
        );
        let pixels = Pixels::read(&runner, &output, image);
        pixels.capture(label);
        assert!(pixels.at(red_x, 72)[0] > 200, "{label}, ordinary model");
        assert!(pixels.at(blue_x, 72)[2] > 200, "{label}, reflected model");
        assert_eq!(
            &pixels.at(96, 36)[..3],
            &[0, 0, 0],
            "{label}, back-facing quad"
        );
        let (rgba, remainder) = pixels.rgba.as_chunks::<4>();
        assert!(remainder.is_empty(), "{label}, incomplete RGBA pixel");
        assert!(
            rgba.iter()
                .filter(|pixel| pixel[1] > 200 && pixel[0] < 30 && pixel[2] < 30)
                .count()
                > 80,
            "{label}, visible outlines"
        );
    }
    let domains = domains.lock().unwrap();
    assert!(domains.contains(&(plain_camera, false)));
    assert!(domains.contains(&(mirrored_camera, true)));
}

#[test]
#[ignore = "requires a native Vulkan or DX12 adapter"]
fn taa_stabilizes_eight_jitter_samples_and_resets_history() {
    let mut builder = fixture();
    let primary = builder.primary_image();
    let world = builder.app_mut().world_mut().unwrap();
    let reference = image(world, EXTENT);
    let taa = TaaSettings {
        sharpen_strength: 0.0,
        ..Default::default()
    };
    let filtered = world
        .spawn((camera(primary, ORTHOGRAPHIC), taa, HdrSettings::linear()))
        .id();
    let raw = world
        .spawn((
            HdrSettings::linear(),
            camera(reference, ORTHOGRAPHIC),
            TemporalJitter3d::default(),
        ))
        .id();
    // Keep the reference jitter sequence running while its history is absent.
    let fresh = image(world, EXTENT);
    let baseline = world
        .spawn((
            camera(fresh, ORTHOGRAPHIC),
            TemporalJitter3d::default(),
            taa,
            HdrSettings::linear(),
        ))
        .id();
    let edge = world
        .spawn(cuboid(
            Vec3::new(2.2, 0.042, 0.02),
            Vec3::new(0.0, 0.0, -4.0),
            StandardMaterial::unlit(Color::WHITE),
        ))
        .id();
    world.get_mut::<Transform>(edge).unwrap().rotation = Quat::from_rotation_z(0.28);
    let mut runner = builder.start().unwrap();

    let mut raw_frames = Vec::new();
    let mut taa_frames = Vec::new();
    let mut samples = Vec::new();
    for i in 0..8 {
        let result = frame(&mut runner);
        let target = RenderFrameTarget::Image(primary);
        assert!(
            result
                .report
                .shared_outputs(target)
                .contains(&Render3dShared::VELOCITY_LABEL)
        );
        assert!(
            result
                .report
                .pass_ids(target)
                .contains(&PassId("nara.reconstruct"))
        );
        let view = result.report.presented_packet(target).unwrap().views()[0].id;
        samples.push(
            runner
                .runtime()
                .world()
                .resource::<ViewJitters3d>()
                .get(view)
                .unwrap()
                .current_pixels,
        );
        raw_frames.push(Pixels::read(&runner, &result, reference));
        taa_frames.push(Pixels::read(&runner, &result, primary));
        if i == 0 {
            assert_eq!(
                taa_frames[0].rgb_difference(&Pixels::read(&runner, &result, fresh)),
                0,
                "first frame"
            );
            assert!(
                taa_frames[0].rgb_difference(&raw_frames[0]) > 0,
                "first frame must resolve jitter"
            );
            change(&mut runner, |world| {
                world.entity_mut(baseline).remove::<TaaSettings>();
            });
        }
        if i >= 4 {
            assert_steady(&result);
        }
    }
    assert!(
        samples
            .iter()
            .enumerate()
            .all(|(i, sample)| !samples[..i].contains(sample))
    );
    let variation = |frames: &[Pixels]| {
        frames
            .windows(2)
            .map(|pair| pair[1].rgb_difference(&pair[0]))
            .sum::<u64>()
    };
    let raw_variation = variation(&raw_frames);
    let taa_variation = variation(&taa_frames);
    eprintln!("Eight-frame temporal variation {raw_variation} raw, {taa_variation} TAA");
    raw_frames[7].capture("taa-raw-frame-08");
    taa_frames[7].capture("taa-resolved-frame-08");
    assert!(raw_variation > 10_000 && taa_variation * 5 < raw_variation * 4);
    let visible = taa_frames[7]
        .rgba
        .as_chunks::<4>()
        .0
        .iter()
        .filter(|pixel| pixel[0] > 32)
        .count();
    assert!(
        visible > 45,
        "the converged edge remains visible ({visible} pixels)"
    );

    change(&mut runner, |world| {
        world
            .entity_mut(filtered)
            .insert(CameraLightingCut3d::default());
        world.entity_mut(baseline).insert(taa);
        world
            .entity_mut(edge)
            .insert(StandardMaterial::unlit(Color::rgb(0.7, 0.3, 0.1)));
    });
    let lighting_cut = frame(&mut runner);
    let target = RenderFrameTarget::Image(primary);
    let view = lighting_cut
        .report
        .presented_packet(target)
        .unwrap()
        .views()[0]
        .id;
    let jitter = runner
        .runtime()
        .world()
        .resource::<ViewJitters3d>()
        .get(view)
        .unwrap();
    assert_eq!(jitter.previous_pixels, samples[7]);
    let resolved = Pixels::read(&runner, &lighting_cut, primary);
    resolved.capture("taa-lighting-cut");
    assert_eq!(
        resolved.rgb_difference(&Pixels::read(&runner, &lighting_cut, fresh)),
        0
    );

    change(&mut runner, |world| {
        world.get_mut::<Transform>(edge).unwrap().translation.y = 1.1
    });
    let moved = frame(&mut runner);
    let disocclusion = Pixels::read(&runner, &moved, primary);
    disocclusion.capture("taa-disocclusion");
    assert!((54..90).all(|y| (48..144).all(|x| disocclusion.at(x, y)[0] == 0)));

    change(&mut runner, |world| {
        world.get_mut::<Transform>(edge).unwrap().translation.y = -0.8;
        world
            .get_mut::<TaaSettings>(filtered)
            .unwrap()
            .sharpen_strength = 0.25;
        world.entity_mut(baseline).insert(TaaSettings {
            blend_factor: 0.,
            sharpen_strength: 0.25,
            ..taa
        });
        for camera in [filtered, raw, baseline] {
            world.get_mut::<Camera>(camera).unwrap().reset_history();
        }
    });
    let cut = frame(&mut runner);
    let cut_pixels = Pixels::read(&runner, &cut, primary);
    cut_pixels.capture("taa-camera-cut");
    assert_eq!(
        cut_pixels.rgb_difference(&Pixels::read(&runner, &cut, fresh)),
        0,
        "camera cut"
    );

    let resized = |packet: RenderImagePacket| {
        RenderImagePacket::new(
            packet.image(),
            Extent2d {
                width: 176,
                height: 128,
            },
        )
        .unwrap()
    };
    let primary = resized(primary);
    let reference = resized(reference);
    let fresh = resized(fresh);
    change(&mut runner, |world| {
        let mut images = world.resource_mut::<RenderImageTargets>();
        images.insert(primary);
        images.insert(reference);
        images.insert(fresh);
    });
    let size_change = frame(&mut runner);
    assert_eq!(
        Pixels::read(&runner, &size_change, primary).rgb_difference(&Pixels::read(
            &runner,
            &size_change,
            fresh
        )),
        0,
        "target resize"
    );
}

#[test]
#[ignore = "requires a native Vulkan or DX12 adapter"]
fn e23_reconstruction_reuses_bindings_and_reads_warm_display_history() {
    use nara_render_core::gpu::{RenderBudgetPreset, RenderMemoryBudget};
    use nara_render_data_3d::{RenderScalePolicy, TemporalUpscaler};
    for (preset, scale) in [
        (RenderBudgetPreset::Desktop, 1.),
        (RenderBudgetPreset::CompactTbdr, 0.75),
    ] {
        let mut builder = fixture();
        let primary = builder.primary_image();
        let world = builder.app_mut().world_mut().unwrap();
        world.insert_resource(RenderMemoryBudget::for_preset(preset));
        let fresh = image(world, EXTENT);
        for (target, blend_factor) in [(primary, 0.9), (fresh, 0.)] {
            world.spawn((
                camera(target, ORTHOGRAPHIC),
                HdrSettings::linear(),
                TemporalUpscaler {
                    scale: RenderScalePolicy::Fixed(scale),
                    ..Default::default()
                },
                TaaSettings {
                    blend_factor,
                    sharpen_strength: 0.,
                    ..Default::default()
                },
            ));
        }
        let edge = world
            .spawn(cuboid(
                Vec3::new(2.2, 0.042, 0.02),
                Vec3::new(0., 0., -4.),
                StandardMaterial::unlit(Color::WHITE),
            ))
            .id();
        world.get_mut::<Transform>(edge).unwrap().rotation = Quat::from_rotation_z(0.28);
        let mut runner = builder.start().unwrap();
        let mut history_pixels = 0;
        for index in 0..132 {
            let result = frame(&mut runner);
            let passes = result.report.pass_ids(RenderFrameTarget::Image(primary));
            let report = runner
                .renderer()
                .admission_reports()
                .iter()
                .find(|r| r.target == RenderTarget::Image(primary.image()))
                .unwrap();
            use nara_render_core::gpu::ReconstructionMode;
            let tier = if scale == 1. {
                ReconstructionMode::BuiltinTier1
            } else {
                ReconstructionMode::BuiltinTier0
            };
            assert_eq!(report.resolved.reconstruction, tier);
            assert_eq!(
                report.resolution.render_rect.extent(),
                nara_render_core::quantize_render_extent(EXTENT, scale)
            );
            assert!(
                passes.contains(&PassId("nara.reconstruct"))
                    && !passes.contains(&PassId("nara.3d.rcas"))
            );
            if index >= 12 {
                assert_steady(&result);
            }
            if index < 12 {
                let warm = Pixels::read(&runner, &result, primary);
                let current = Pixels::read(&runner, &result, fresh);
                let changed = warm
                    .rgba
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .zip(current.rgba.as_chunks::<4>().0)
                    .filter(|(a, b)| a != b)
                    .count();
                if index == 0 {
                    assert_eq!(changed, 0);
                }
                history_pixels += changed;
            }
        }
        assert!(
            history_pixels > 0,
            "warm history must change resolved pixels"
        );
    }
}

#[test]
#[ignore = "requires a native Vulkan or DX12 adapter"]
fn taa_bias_selects_a_finer_pbr_mip_only_on_the_active_view() {
    let mut builder = fixture();
    let primary = builder.primary_image();
    let world = builder.app_mut().world_mut().unwrap();
    let plain = image(world, EXTENT);
    let active = world
        .spawn((
            camera(primary, ORTHOGRAPHIC),
            HdrSettings::linear(),
            TaaSettings {
                // The first frame has no history, so the comparison isolates the mip bias.
                sharpen_strength: 0.0,
                ..Default::default()
            },
        ))
        .id();
    world.spawn((camera(plain, ORTHOGRAPHIC), HdrSettings::linear()));
    world.spawn(AmbientLight {
        intensity: 0.65,
        ..Default::default()
    });

    let product = AssetProductRef::from_bytes([0x63; 32]).unwrap();
    let handle = world
        .resource_mut::<AssetServer>()
        .reserve_product::<ImageAsset>(product)
        .unwrap();
    let size = ImageExtent::new(256, 256);
    let mip_count = size.mip_level_count();
    let mut texels = Vec::new();
    for level in 0..mip_count {
        let extent = size.mip_extent(level).unwrap();
        let color = [240 - 28 * level as u8, 0, 0, 255];
        for _ in 0..extent.pixel_count() {
            texels.extend(color);
        }
    }
    publish_texture(
        world,
        handle,
        ImageAsset::with_mips(
            size,
            ImageFormat::Rgba8,
            ImageColorSpace::Linear,
            mip_count,
            texels,
        )
        .unwrap(),
    );
    world.spawn((
        Mesh3d::from_mesh(geometry::quad(Vec2::splat(2.0)).unwrap()),
        Transform::from_xyz(0.0, 0.0, -3.0),
        StandardMaterial::matte(Color::WHITE, 0.5)
            .with_base_color_texture(TextureBinding3d {
                texture: (product).into(),
                sampler: SamplerDescriptor::LINEAR_CLAMP,
                uv_set: TextureUvSet::Uv0,
                uv_transform: UvTransform2d::IDENTITY,
            })
            .unwrap(),
    ));
    let mut runner = builder.start().unwrap();
    let output = frame(&mut runner);
    let target = RenderFrameTarget::Image(primary);
    assert!(
        output
            .report
            .pass_ids(target)
            .contains(&PassId("nara.reconstruct"))
    );
    let sharper = Pixels::read(&runner, &output, primary).at(96, 72);
    let coarse = Pixels::read(&runner, &output, plain).at(96, 72);
    assert!(
        coarse[0] > 0 && sharper[0] > coarse[0] + 3,
        "TAA {sharper:?}, no TAA {coarse:?}"
    );

    change(&mut runner, |world| {
        world
            .entity_mut(active)
            .insert(MotionVectors3d { enabled: false });
    });
    let output = frame(&mut runner);
    assert!(
        !output
            .report
            .pass_ids(target)
            .contains(&PassId("nara.reconstruct"))
    );
    assert_eq!(Pixels::read(&runner, &output, primary).at(96, 72), coarse);
}

#[test]
#[ignore = "requires a native Vulkan or DX12 adapter"]
fn removing_and_reinserting_temporal_effects_preserves_explicit_motion_controls() {
    use nara_render_core::ViewPipelineId;

    let mut builder = fixture();
    let primary = builder.primary_image();
    let world = builder.app_mut().world_mut().unwrap();
    let plain = image(world, EXTENT);
    let active = world
        .spawn((camera(primary, ORTHOGRAPHIC), TaaSettings::default()))
        .id();
    world.spawn((
        camera(plain, ORTHOGRAPHIC),
        MotionBlurSettings::default(),
        MotionVectors3d { enabled: false },
    ));
    let mut runner = builder.start().unwrap();
    let target = RenderFrameTarget::Image(primary);
    let validate = |output: &RenderFrameOutput, motion, taa, blur| {
        assert_eq!(
            output
                .report
                .shared_outputs(target)
                .contains(&Render3dShared::VELOCITY_LABEL),
            motion
        );
        assert_eq!(
            output
                .report
                .pass_ids(target)
                .contains(&PassId("nara.reconstruct")),
            taa
        );
        assert_eq!(
            output
                .report
                .pass_ids(target)
                .contains(&PassId("nara.3d.motion_blur")),
            blur
        );
        assert!(
            !output
                .report
                .shared_outputs(RenderFrameTarget::Image(plain))
                .contains(&Render3dShared::VELOCITY_LABEL)
        );
    };
    validate(&frame(&mut runner), true, true, false);
    change(&mut runner, |world| {
        let mut camera = world.entity_mut(active);
        camera.remove::<TaaSettings>();
        camera.insert(MotionBlurSettings::default());
    });
    validate(&frame(&mut runner), true, false, true);
    change(&mut runner, |world| {
        world.entity_mut(active).remove::<MotionBlurSettings>();
    });
    validate(&frame(&mut runner), false, false, false);
    change(&mut runner, |world| {
        world.entity_mut(active).insert((
            TaaSettings::default(),
            MotionBlurSettings::default(),
            MotionVectors3d { enabled: false },
        ));
    });
    validate(&frame(&mut runner), false, false, false);
    change(&mut runner, |world| {
        world.entity_mut(active).remove::<MotionVectors3d>();
    });
    validate(&frame(&mut runner), true, true, true);
    change(&mut runner, |world| {
        let mut camera = world.entity_mut(active);
        camera.remove::<(TaaSettings, MotionBlurSettings)>();
        camera.insert((
            MotionVectors3d { enabled: true },
            TemporalJitter3d::default(),
        ));
    });
    let explicit = frame(&mut runner);
    validate(&explicit, true, false, false);
    let view = explicit.report.presented_packet(target).unwrap().views()[0].id;
    assert_ne!(
        runner
            .runtime()
            .world()
            .resource::<ViewJitters3d>()
            .get(view)
            .unwrap()
            .current_pixels,
        Vec2::ZERO
    );

    runner
        .renderer_mut()
        .passes_mut()
        .remove_pipeline_post_process(ViewPipelineId::RENDER_3D, PassId("nara.3d.rcas"))
        .unwrap();
    change(&mut runner, |world| {
        let mut camera = world.entity_mut(active);
        camera.remove::<(MotionVectors3d, TemporalJitter3d)>();
        camera.insert(TaaSettings::default());
    });
    // Removing only RCAS must leave temporal producer demands and reconstruction intact.
    let reconstructed = frame(&mut runner);
    validate(&reconstructed, true, true, false);
    assert!(
        !reconstructed
            .report
            .pass_ids(target)
            .contains(&PassId("nara.3d.rcas"))
    );
    assert_ne!(
        runner
            .runtime()
            .world()
            .resource::<ViewJitters3d>()
            .get(view)
            .unwrap()
            .current_pixels,
        Vec2::ZERO
    );
}

#[test]
fn camera_effect_registration_requires_the_selected_3d_pipeline() {
    use nara_post_process_3d::{CameraPostProcessRegistrationError, register_camera_post_process};
    use nara_render_core::{ViewPipelineId, gpu::RenderPassRegistry};

    let pipeline = ViewPipelineId::new("test.camera_effects");
    let mut passes = RenderPassRegistry::default();
    nara_render_3d::Gpu3dPass::default()
        .register(&mut passes)
        .unwrap();
    assert!(
        matches!(register_camera_post_process(&mut passes, pipeline),
        Err(CameraPostProcessRegistrationError::Missing3dPipeline(id)) if id == pipeline)
    );
    passes
        .register_view_pass(pipeline, nara_render_3d::Gpu3dPass::default())
        .unwrap();
    register_camera_post_process(&mut passes, pipeline).unwrap();
    register_camera_post_process(&mut passes, ViewPipelineId::RENDER_3D).unwrap();
}

#[test]
#[ignore = "requires a native Vulkan or DX12 adapter"]
fn disabled_and_zero_radius_camera_effects_skip_the_render_graph() {
    use nara_render_3d::AutoExposure3d;

    let mut builder = fixture();
    let primary = builder.primary_image();
    let camera = builder
        .app_mut()
        .world_mut()
        .unwrap()
        .spawn((
            camera(primary, PERSPECTIVE),
            TaaSettings {
                enabled: false,
                ..Default::default()
            },
            MotionBlurSettings {
                enabled: false,
                ..Default::default()
            },
            SsrSettings {
                enabled: false,
                ..Default::default()
            },
            DepthOfFieldSettings {
                max_blur_px: 0.0,
                ..Default::default()
            },
            AutoExposure3d {
                enabled: false,
                ..Default::default()
            },
        ))
        .id();
    let mut runner = builder.start().unwrap();
    let target = RenderFrameTarget::Image(primary);
    let zero_radius = frame(&mut runner);
    assert!(
        !zero_radius
            .report
            .shared_outputs(target)
            .contains(&Render3dShared::VELOCITY_LABEL)
    );
    change(&mut runner, |world| {
        world.entity_mut(camera).insert(DepthOfFieldSettings {
            enabled: false,
            ..Default::default()
        });
    });
    let disabled = frame(&mut runner);
    assert_eq!(
        disabled.report.pass_ids(target),
        zero_radius.report.pass_ids(target)
    );
    assert!(
        !disabled
            .report
            .pass_ids(target)
            .contains(&PassId("nara.reconstruct"))
    );
    for id in [
        "rcas",
        "motion_blur",
        "ssr",
        "depth_of_field",
        "auto_exposure",
    ] {
        assert!(
            !disabled
                .report
                .pass_ids(target)
                .iter()
                .any(|pass| pass.0.strip_prefix("nara.3d.") == Some(id))
        );
    }
}

#[test]
#[ignore = "requires a native Vulkan or DX12 adapter"]
fn fullscreen_velocity_binding_enables_motion_vectors_on_its_camera() {
    use nara_post_process::{
        CustomPostProcess, FullscreenMaterial, FullscreenMaterialAppExt, FullscreenShader,
    };
    use nara_render_core::{gpu::PostProcessStage, shader::PostProcessShaderAsset};

    const SHADER: &str = r"
        @group(0) @binding(0) var scene: texture_2d<f32>;
        @group(0) @binding(1) var linear_sampler: sampler;
        @group(0) @binding(5) var velocity: texture_2d<f32>;
        @fragment fn fs_main(@builtin(position) p: vec4f) -> @location(0) vec4f {
            let pixel = vec2i(p.xy);
            return textureLoad(scene, pixel, 0) + vec4f(textureLoad(velocity, pixel, 0).xy, 0.0, 0.0);
        }
    ";
    #[derive(nara_ecs::Component)]
    struct VelocityEffect(bool);
    impl FullscreenMaterial for VelocityEffect {
        const SHADER: FullscreenShader = FullscreenShader::Wgsl(SHADER);
        const STAGE: PostProcessStage = PostProcessStage::AfterView;
        type Uniform = ();
        fn uniform(&self) {}
        fn enabled(&self) -> bool {
            self.0
        }
    }

    let mut builder = fixture();
    let primary = builder.primary_image();
    builder
        .app_mut()
        .register_fullscreen_material::<VelocityEffect>()
        .unwrap();
    let world = builder.app_mut().world_mut().unwrap();
    let shader =
        nara_asset::add_asset(world, PostProcessShaderAsset::from_wgsl(SHADER).unwrap()).unwrap();
    let camera = world
        .spawn((camera(primary, PERSPECTIVE), VelocityEffect(true)))
        .id();
    let stage = VelocityEffect::STAGE;
    let mut runner = builder.start().unwrap();
    let target = RenderFrameTarget::Image(primary);
    let has_velocity = |output: &RenderFrameOutput| {
        output
            .report
            .shared_outputs(target)
            .contains(&Render3dShared::VELOCITY_LABEL)
    };
    let typed = frame(&mut runner);
    let typed_id = PassId(std::any::type_name::<VelocityEffect>());
    assert!(typed.report.pass_ids(target).contains(&typed_id));
    assert!(has_velocity(&typed));
    change(&mut runner, |world| {
        world
            .entity_mut(camera)
            .insert((VelocityEffect(false), CustomPostProcess::new(shader, stage)));
    });
    let asset = frame(&mut runner);
    assert!(!asset.report.pass_ids(target).contains(&typed_id));
    assert!(
        asset
            .report
            .pass_ids(target)
            .contains(&CustomPostProcess::pass_id(stage))
    );
    assert!(has_velocity(&asset));
    change(&mut runner, |world| {
        world.get_mut::<CustomPostProcess>(camera).unwrap().enabled = false
    });
    assert!(!has_velocity(&frame(&mut runner)));
}

#[derive(nara_ecs::Component)]
struct BloomHighlight([f32; 4]);

impl nara_post_process::FullscreenMaterial for BloomHighlight {
    const STAGE: nara_render_core::gpu::PostProcessStage =
        nara_render_core::gpu::PostProcessStage::BeforeToneMapping;
    const SHADER: nara_post_process::FullscreenShader = nara_post_process::FullscreenShader::Wgsl(
        r"
            @group(0) @binding(0) var scene: texture_2d<f32>;
            @group(0) @binding(1) var linear_sampler: sampler;
            struct Highlight { color: vec4f }
            @group(0) @binding(2) var<uniform> highlight: Highlight;
            @fragment fn fs_main(@builtin(position) p: vec4f) -> @location(0) vec4f {
                // This highlight lives on the resolved pixel grid.
                if all(vec2u(p.xy) == vec2u(96, 72)) { return highlight.color; }
                return vec4f(0.02, 0.02, 0.02, 1.0);
            }
        ",
    );
    type Uniform = [f32; 4];

    fn uniform(&self) -> Self::Uniform {
        self.0
    }
}

#[test]
#[ignore = "requires a native Vulkan or DX12 adapter"]
fn taa_resolved_bloom_keeps_a_static_highlight_stable_through_eight_jitter_samples() {
    use nara_post_process::FullscreenMaterialAppExt;

    let mut builder = fixture();
    builder
        .app_mut()
        .register_fullscreen_material::<BloomHighlight>()
        .unwrap();
    let primary = builder.primary_image();
    let camera = builder
        .app_mut()
        .world_mut()
        .unwrap()
        .spawn((
            camera(primary, ORTHOGRAPHIC),
            TaaSettings::default(),
            HdrSettings::linear(),
            BloomHighlight([12.0, 6.0, 3.0, 1.0]),
            BloomSettings {
                threshold: 0.5,
                intensity: 4.0,
                radius: 8.0,
                ..Default::default()
            },
        ))
        .id();
    let mut runner = builder.start().unwrap();
    let first = frame(&mut runner);
    let expected = Pixels::read(&runner, &first, primary);
    assert!(expected.at(97, 72)[0] > expected.at(120, 72)[0]);
    for index in 0..8 {
        let output = frame(&mut runner);
        let pixels = Pixels::read(&runner, &output, primary);
        assert_eq!(pixels.rgb_difference(&expected), 0, "jitter sample {index}");
        if index == 7 {
            pixels.capture("taa-bloom-static-highlight");
        }
    }
    change(&mut runner, |world| {
        *world.get_mut::<TaaSettings>(camera).unwrap() = TaaSettings {
            blend_factor: 0.0,
            sharpen_strength: 0.0,
            ..Default::default()
        };
    });
    let output = frame(&mut runner);
    assert_eq!(
        Pixels::read(&runner, &output, primary).rgb_difference(&expected),
        0
    );
}

#[test]
#[ignore = "requires a native Vulkan or DX12 adapter"]
fn bloom_recovers_from_nan_and_signed_infinity_and_preserves_finite_hdr() {
    use nara_post_process::FullscreenMaterialAppExt;

    let mut builder = fixture();
    builder
        .app_mut()
        .register_fullscreen_material::<BloomHighlight>()
        .unwrap();
    let primary = builder.primary_image();
    let world = builder.app_mut().world_mut().unwrap();
    let reference = image(world, EXTENT);
    let bloom = BloomSettings {
        threshold: 0.0,
        intensity: 1.0,
        radius: 8.0,
        ..Default::default()
    };
    let [test, control] = [primary, reference].map(|image| {
        world
            .spawn((
                camera(image, ORTHOGRAPHIC),
                HdrSettings::aces(),
                bloom,
                BloomHighlight([6.0, 0.5, 1.0, 1.0]),
            ))
            .id()
    });
    let mut runner = builder.start().unwrap();
    for (incoming, sanitized) in [
        ([6.0, 0.5, 1.0, 1.0], [6.0, 0.5, 1.0, 1.0]),
        (
            [f32::INFINITY, f32::NAN, f32::NEG_INFINITY, 1.0],
            [65504.0, 0.0, 0.0, 1.0],
        ),
        ([0.3, 5.0, 3.0, 1.0], [0.3, 5.0, 3.0, 1.0]),
    ] {
        change(&mut runner, |world| {
            world.get_mut::<BloomHighlight>(test).unwrap().0 = incoming;
            world.get_mut::<BloomHighlight>(control).unwrap().0 = sanitized;
        });
        let output = frame(&mut runner);
        let pixels = Pixels::read(&runner, &output, primary);
        assert_eq!(
            pixels.rgb_difference(&Pixels::read(&runner, &output, reference)),
            0,
            "{incoming:?}"
        );
    }
}

#[test]
#[ignore = "requires a native Vulkan or DX12 adapter"]
fn bloom_reprojects_velocity_and_discards_history_for_both_camera_resets() {
    let mut builder = fixture();
    let primary = builder.primary_image();
    let world = builder.app_mut().world_mut().unwrap();
    let reference = image(world, EXTENT);
    let [active, fresh] = [primary, reference].map(|target| {
        world
            .spawn((
                camera(target, ORTHOGRAPHIC),
                HdrSettings::linear(),
                BloomSettings {
                    threshold: 0.0,
                    intensity: 2.0,
                    radius: 6.0,
                    ..Default::default()
                },
                MotionVectors3d::default(),
            ))
            .id()
    });
    let material = |value| StandardMaterial::unlit(Color::rgb(value, value * 0.5, 0.05));
    let edge = world
        .spawn((
            Mesh3d::from_mesh(geometry::quad(Vec2::new(2.27, 0.14)).unwrap()),
            Transform {
                translation: Vec3::new(0.0, 0.0, -3.0),
                rotation: Quat::from_rotation_z(0.32),
                ..Default::default()
            },
            material(0.8),
        ))
        .id();
    let mut runner = builder.start().unwrap();
    for step in 0..7 {
        change(&mut runner, |world| {
            world.get_mut::<Camera>(fresh).unwrap().reset_history();
            if step == 3 {
                world.get_mut::<Camera>(active).unwrap().reset_history();
            }
            if step == 5 {
                world
                    .entity_mut(active)
                    .insert(CameraLightingCut3d::default());
            }
            world
                .entity_mut(edge)
                .insert(material(if step % 2 == 0 { 0.8 } else { 0.24 }));
            world.get_mut::<Transform>(edge).unwrap().translation.x = step as f32 * 0.038;
        });
        let output = frame(&mut runner);
        let target = RenderFrameTarget::Image(primary);
        assert!(
            output
                .report
                .shared_outputs(target)
                .contains(&Render3dShared::VELOCITY_LABEL)
        );
        let filtered = Pixels::read(&runner, &output, primary);
        let current = Pixels::read(&runner, &output, reference);
        let difference = filtered.rgb_difference(&current);
        match step {
            0 | 3 | 5 => assert_eq!(difference, 0, "history reset at frame {step}"),
            1 => assert!(
                difference > 20,
                "bloom history must affect the moving edge, got {difference}"
            ),
            _ => {}
        }
        if step >= 3 {
            assert_no_allocations(&output);
        }
    }
    for _ in 0..4 {
        frame(&mut runner);
    }
    assert_steady(&frame(&mut runner));
}

#[test]
#[ignore = "requires a native Vulkan or DX12 adapter"]
fn motion_blur_tracks_the_cube_and_preserves_the_floor() {
    let mut builder = fixture();
    let primary = builder.primary_image();
    let world = builder.app_mut().world_mut().unwrap();
    let motion = MotionBlurSettings {
        shutter_scale: 1.0,
        max_blur_px: 34.0,
        sample_count: 24,
        ..Default::default()
    };
    let camera = world
        .spawn((
            HdrSettings::linear(),
            camera(primary, ORTHOGRAPHIC),
            motion,
            Transform {
                rotation: Quat::from_rotation_x(-0.28),
                ..Default::default()
            },
        ))
        .id();
    let cube = world
        .spawn(cuboid(
            Vec3::splat(0.6),
            Vec3::new(-0.6, -0.66, -4.0),
            StandardMaterial::unlit(Color::rgb(1.0, 0.015, 0.01)),
        ))
        .id();
    world.spawn((
        Mesh3d::from_mesh(geometry::plane(Vec2::new(12.0, 12.0)).unwrap()),
        Transform::from_translation(Vec3::new(0.0, -1.15, -5.0)),
        StandardMaterial::unlit(Color::rgb(0.03, 0.08, 0.17)),
    ));
    for z in [-2.0, -2.5, -3.0, -4.0, -5.0, -6.0] {
        world.spawn(cuboid(
            Vec3::new(10.0, 0.03, 0.08),
            Vec3::new(0.0, -1.14, z),
            StandardMaterial::unlit(Color::rgb(0.12, 0.24, 0.45)),
        ));
    }
    let mut runner = builder.start().unwrap();
    frame(&mut runner);
    change(&mut runner, |world| {
        world.get_mut::<Transform>(cube).unwrap().translation.x = 0.32
    });
    let active = frame(&mut runner);
    let blurred = Pixels::read(&runner, &active, primary);
    change(&mut runner, |world| {
        world
            .get_mut::<MotionBlurSettings>(camera)
            .unwrap()
            .shutter_scale = 0.0
    });
    let frozen = frame(&mut runner);
    let sharp = Pixels::read(&runner, &frozen, primary);
    blurred.capture("motion-blur");
    sharp.capture("motion-sharp");

    let red = |[r, g, _, _]: [u8; 4]| r > g.saturating_add(85);
    let (row, left, right) = (0..EXTENT.height)
        .filter_map(|y| {
            let mut xs = (0..EXTENT.width).filter(|&x| red(sharp.at(x, y)));
            let left = xs.next()?;
            let right = xs.next_back()?;
            Some((y, left, right))
        })
        .max_by_key(|&(_, left, right)| right - left)
        .unwrap();
    assert!(right - left >= 17);
    assert!(
        blurred.at(left - 9, row)[0] > sharp.at(left - 9, row)[0] + 30,
        "missing horizontal trailing streak"
    );
    assert_eq!(blurred.at(right + 4, row), sharp.at(right + 4, row));
    assert_eq!(
        blurred.at((left + right) / 2, row),
        sharp.at((left + right) / 2, row)
    );
    let floor = (0..EXTENT.height)
        .filter(|&y| sharp.at(16, y)[2] > 0)
        .count();
    assert!(floor > 20);
    for y in 0..EXTENT.height {
        let spans_cube = (left..=right).any(|x| red(sharp.at(x, y)));
        for x in 0..EXTENT.width {
            if !spans_cube || x < left - 34 || x > right {
                assert_eq!(
                    blurred.at(x, y),
                    sharp.at(x, y),
                    "static texel at ({x}, {y})"
                );
            }
        }
    }

    change(&mut runner, |world| {
        world.get_mut::<Transform>(cube).unwrap().translation.x = -0.4;
        *world.get_mut::<MotionBlurSettings>(camera).unwrap() = motion;
        world.get_mut::<Camera>(camera).unwrap().reset_history();
    });
    let cut = frame(&mut runner);
    let cut_pixels = Pixels::read(&runner, &cut, primary);
    cut_pixels.capture("motion-camera-cut");
    let stationary = frame(&mut runner);
    assert_eq!(
        cut_pixels.rgb_difference(&Pixels::read(&runner, &stationary, primary)),
        0,
        "motion disabled for a cut"
    );
}

#[test]
#[ignore = "requires a native Vulkan or DX12 adapter"]
fn depth_of_field_separates_near_focus_and_far_layers() {
    use nara_ecs::{IntoScheduleConfigs, Res, ResMut};
    use nara_render_data::{
        AtmosphereSet, AtmosphereSettings, DofVolumeSettings, TiltShiftHook, ViewVolumeWeights,
        VolumeObserver, VolumeWeight,
    };
    let mut builder = fixture();
    let primary = builder.primary_image();
    let app = builder.app_mut();
    let payload = app.world_mut().unwrap().spawn_empty().id();
    // Supply the same per-view weights as the rig, independently of the rig dependency.
    app.add_systems(
        nara_app::CoreStage::Extract,
        (move |views: Res<nara_render_core::ExtractedViews>,
               mut weights: ResMut<ViewVolumeWeights>| {
            let generation = weights.generation() + 1;
            weights.begin(generation);
            for view in views.as_slice() {
                weights.insert(
                    view.id,
                    VolumeObserver::Eye {
                        position: Vec3::ZERO,
                        exempt: false,
                    },
                    vec![VolumeWeight {
                        entity: payload,
                        priority: 0,
                        weight: 0.5,
                    }],
                );
            }
        })
        .in_set(AtmosphereSet::Weights),
    )
    .unwrap();
    let world = app.world_mut().unwrap();
    let camera = world
        .spawn((camera(primary, ORTHOGRAPHIC), HdrSettings::linear()))
        .id();
    for (size, position, color) in [
        (
            0.64,
            Vec3::new(-1.03, 0.18, -1.65),
            Color::rgb(1.0, 0.0, 0.0),
        ),
        (
            0.74,
            Vec3::new(-0.10, 0.0, -4.37),
            Color::rgb(0.0, 1.0, 0.0),
        ),
        (1.05, Vec3::new(0.73, 0.10, -9.0), Color::rgb(0.0, 0.0, 1.0)),
    ] {
        world.spawn(cuboid(
            Vec3::splat(size),
            position,
            StandardMaterial::unlit(color),
        ));
    }
    let mut runner = builder.start().unwrap();
    let original = frame(&mut runner);
    let sharp = Pixels::read(&runner, &original, primary);
    change(&mut runner, |world| {
        world.entity_mut(camera).insert(DepthOfFieldSettings {
            enabled: true,
            focus_distance: 4.0,
            aperture_f_stop: 0.7,
            focal_length_mm: 250.0,
            max_blur_px: 14.0,
            ..Default::default()
        });
    });
    let output = frame(&mut runner);
    let bokeh = Pixels::read(&runner, &output, primary);
    sharp.capture("dof-sharp");
    bokeh.capture("dof-bokeh");
    let mut near_spread = 0;
    let mut far_spread = 0;
    let mut far_softened = 0;
    let mut focus_preserved = 0;
    let mut sharp_foreground_halo = 0;
    for y in 0..EXTENT.height {
        for x in 0..EXTENT.width {
            let [r, g, b, _] = sharp.at(x, y);
            let [nr, ng, nb, _] = bokeh.at(x, y);
            near_spread += usize::from(r == 0 && nr > 25);
            far_spread += usize::from(b == 0 && nb > 25);
            far_softened += usize::from(b > 160 && nb.saturating_add(15) < b);
            focus_preserved += usize::from(g > 160 && x >= 92 && ng == g && nb == b && nr == r);
            sharp_foreground_halo += usize::from(g == 0 && ng > 1);
        }
    }
    eprintln!(
        "DoF near spread {near_spread}, far spread {far_spread}, softened far {far_softened}, sharp focus {focus_preserved}, foreground halo {sharp_foreground_halo}"
    );
    assert!(near_spread > 80 && far_spread > 80 && far_softened > 80 && focus_preserved > 200);
    assert_eq!(sharp_foreground_halo, 0);
    assert_eq!(bokeh.at(92, 72), sharp.at(92, 72), "focused face");

    // With no authored baseline, half of a 28px volume must match the 14px reference.
    change(&mut runner, |world| {
        world.entity_mut(camera).remove::<DepthOfFieldSettings>();
        world.entity_mut(payload).insert(AtmosphereSettings {
            dof: Some(DofVolumeSettings {
                focus_distance: 4.,
                aperture_f_stop: 0.7,
                focal_length_mm: 250.,
                max_blur_px: 28.,
            }),
            tilt_shift: Some(TiltShiftHook::default()),
            ..Default::default()
        });
    });
    let volume = frame(&mut runner);
    assert_eq!(
        bokeh.rgb_difference(&Pixels::read(&runner, &volume, primary)),
        0
    );
    change(&mut runner, |world| {
        assert!(world.get::<DepthOfFieldSettings>(camera).is_none());
        world.get_mut::<AtmosphereSettings>(payload).unwrap().dof = None;
    });
    let tilt_only = frame(&mut runner);
    assert_eq!(
        sharp.rgb_difference(&Pixels::read(&runner, &tilt_only, primary)),
        0
    );
}

fn ssr_camera_pose() -> Transform {
    Transform::from_translation(Vec3::new(0.0, 2.6, 1.0))
        .try_looking_at(Vec3::new(0.0, 0.58, -4.3), Vec3::Y)
        .unwrap()
}

fn floor_mesh() -> Mesh3d {
    Mesh3d::from_mesh(geometry::plane(Vec2::new(12.0, 14.0)).unwrap())
}

fn glossy() -> StandardMaterial {
    StandardMaterial::metal(Color::rgb(0.82, 0.82, 0.82), 0.05)
        .emissive(Vec3::new(0.015, 0.02, 0.03))
}

fn ssr_settings() -> SsrSettings {
    SsrSettings {
        max_steps: 96,
        thickness: 0.24,
        ..Default::default()
    }
}

#[test]
#[ignore = "requires native GPU with EXPERIMENTAL_RAY_QUERY"]
fn ssr_reflects_offscreen_emissive_wall_with_hardware_rt() {
    use nara_post_process_3d::{SsrRuntimeStatus, SsrTracingBackend};
    use nara_render_3d::Gpu3dPass;
    use nara_render_core::gpu::{GpuDeviceRequirements, ray_tracing::ActiveRtScene};
    use nara_scene::spatial::GlobalTransform;

    // Pitch down so the lower part of the floor reflects rays back past the eye.
    let eye = Vec3::new(24., 3., 0.);
    let pose = Transform::from_translation(eye)
        .try_looking_at(Vec3::new(24., 0., -0.45), Vec3::Y)
        .unwrap();
    let mirror = |mut builder: OffscreenRunnerBuilder| {
        let image = builder.primary_image();
        let world = builder.app_mut().world_mut().unwrap();
        world.spawn((
            camera(image, PERSPECTIVE),
            pose,
            HdrSettings::linear(),
            ssr_settings(),
        ));
        world.spawn((
            floor_mesh(),
            Transform::from_translation(Vec3::X * 24.),
            glossy().metallic(0.9),
        ));
        let status = world.resource::<SsrRuntimeStatus>().clone();
        (builder.start().unwrap(), image, status)
    };
    let (mut portable, _, portable_status) = mirror(fixture());
    assert!(!portable.renderer().context().supports_inline_ray_query());
    frame(&mut portable);
    assert!(matches!(
        portable_status.backend(),
        Some(SsrTracingBackend::ScreenSpaceFallback { .. })
    ));
    portable.finish().unwrap();

    let gpu = OffscreenRunner::request_gpu(
        None,
        Some(GpuDeviceRequirements::default().with_experimental_ray_query(true)),
    )
    .unwrap();
    if !gpu.supports_inline_ray_query() {
        eprintln!(
            "Skipping RT reflection on {:?}",
            gpu.ray_tracing_device_capabilities()
        );
        return;
    }
    let (mut runner, image, status) = mirror(fixture_with_gpu(gpu.clone()));
    let output = frame(&mut runner);
    let dark = Pixels::read(&runner, &output, image);
    assert!(matches!(
        status.backend(),
        Some(SsrTracingBackend::ScreenSpaceFallback { .. })
    ));

    let wall = || {
        cuboid(
            Vec3::new(10., 11., 0.1),
            Vec3::new(24., 8.5, 2.5),
            StandardMaterial::from_color(Color::BLACK).emissive(Vec3::new(16., 0., 0.)),
        )
    };
    let (mesh, transform, material) = wall();
    // The closest corner is already behind the plane through the eye.
    assert!((Vec3::new(24., 3., 2.45) - eye).dot(pose.rotation * Vec3::Z) > 0.);
    let mut geometry = World::new();
    geometry.spawn((mesh, GlobalTransform::from_transform(transform), material));
    let mut encoder = gpu
        .device()
        .create_command_encoder(&wgpu::CommandEncoderDescriptor {
            label: Some("nara_ssr_wall_build"),
        });
    Gpu3dPass::rt_scene_collector()
        .collect(&gpu, None, &mut encoder, &mut geometry)
        .unwrap();
    gpu.queue().submit([encoder.finish()]);
    let active = geometry.remove_resource::<ActiveRtScene>().unwrap();
    change(&mut runner, |world| world.insert_resource(active));
    let output = frame(&mut runner);
    let lit = Pixels::read(&runner, &output, image);
    assert_eq!(
        status.backend(),
        Some(SsrTracingBackend::HybridScreenAndRayQuery {
            instance_count: 1,
            blas_count: 1
        })
    );
    let reflected = |pixels: &Pixels| {
        (124..140)
            .flat_map(|y| (76..116).map(move |x| (x, y)))
            .filter(|&(x, y)| {
                let [r, g, b, _] = pixels.at(x, y);
                r > 180 && g.max(b) < 100 && r > dark.at(x, y)[0].saturating_add(120)
            })
            .count()
    };
    eprintln!("Offscreen SSR red pixels {}/640", reflected(&lit));
    assert!(reflected(&lit) > 500);
    if let Some(dir) = std::env::var_os("NARA_SSR_RT_CAPTURE_DIR") {
        let stride = EXTENT.width as usize * 4;
        let pixels: Vec<_> = dark
            .rgba
            .chunks_exact(stride)
            .zip(lit.rgba.chunks_exact(stride))
            .flat_map(|(left, right)| left.iter().chain(right).copied())
            .collect();
        write_rgba8_png(
            std::path::Path::new(&dir).join("ssr_rt_offscreen_wall.png"),
            EXTENT.width * 2,
            EXTENT.height,
            &pixels,
        )
        .unwrap();
    }
    // Resume automatic extraction. Only the floor remains, then add the wall to the live world.
    change(&mut runner, |world| {
        world.remove_resource::<ActiveRtScene>();
    });
    let removed = frame(&mut runner);
    assert_eq!(reflected(&Pixels::read(&runner, &removed, image)), 0);
    change(&mut runner, |world| {
        world.spawn(wall());
    });
    let restored = frame(&mut runner);
    assert_eq!(
        status.backend(),
        Some(SsrTracingBackend::HybridScreenAndRayQuery {
            instance_count: 2,
            blas_count: 2
        })
    );
    assert!(reflected(&Pixels::read(&runner, &restored, image)) > 500);
    runner.finish().unwrap();
}

#[test]
#[ignore = "requires a native Vulkan or DX12 adapter"]
fn ssr_behind_transparent_foreground_scales_with_transmittance() {
    let mut builder = fixture();
    let primary = builder.primary_image();
    let world = builder.app_mut().world_mut().unwrap();
    let reference = image(world, EXTENT);
    let pose = ssr_camera_pose();
    world.spawn((
        camera(primary, PERSPECTIVE),
        pose,
        HdrSettings::linear(),
        ssr_settings(),
    ));
    world.spawn((camera(reference, PERSPECTIVE), pose, HdrSettings::linear()));
    world.spawn(AmbientLight {
        intensity: 0.075,
        ..Default::default()
    });
    world.spawn((
        floor_mesh(),
        Transform::from_translation(Vec3::new(0.0, 0.0, -5.0)),
        glossy(),
    ));
    world.spawn(cuboid(
        Vec3::new(1.25, 1.45, 0.65),
        Vec3::new(0.0, 0.99, -4.7),
        StandardMaterial::from_color(Color::BLACK).emissive(Vec3::new(0.9, 0.25, 0.05)),
    ));
    let material = |alpha| {
        StandardMaterial::from_asset(std::sync::Arc::new(
            Material3dAsset::new(Material3dDescriptor {
                shading_model: ShadingModel3d::Unlit,
                alpha_mode: AlphaMode::Blend(BlendMode::Premultiplied),
                base_color: Color::rgba(0.06, 0.32, 0.42, alpha),
                ..Default::default()
            })
            .unwrap(),
        ))
    };
    // A screen-facing translucent panel covers the left half of the reflection.
    let position = pose.translation + pose.rotation * Vec3::new(-0.28, 0.0, -0.6);
    let foreground = world
        .spawn(cuboid(
            Vec3::new(0.57, 0.72, 0.002),
            position,
            material(0.0),
        ))
        .id();
    world.get_mut::<Transform>(foreground).unwrap().rotation = pose.rotation;
    let mut runner = builder.start().unwrap();
    let linear_red = |pixel: [u8; 4]| Color::from_srgb_u8(pixel[0], 0, 0, 255).r;
    let difference = |a: &Pixels, b: &Pixels, x, y| linear_red(a.at(x, y)) - linear_red(b.at(x, y));
    let baseline = frame(&mut runner);
    let on = Pixels::read(&runner, &baseline, primary);
    let off = Pixels::read(&runner, &baseline, reference);
    let probes: Vec<_> = (80..137)
        .flat_map(|y| (60..91).map(move |x| (x, y)))
        .filter(|&(x, y)| difference(&on, &off, x, y) > 0.08 && on.at(x, y)[0] < 242)
        .collect();
    assert!(
        probes.len() > 25,
        "test requires visible background reflections under the panel"
    );
    let sum = |on: &Pixels, off: &Pixels| {
        probes
            .iter()
            .map(|&(x, y)| difference(on, off, x, y))
            .sum::<f32>()
    };
    let strength = sum(&on, &off);
    for alpha in [0.25, 0.5, 0.75, 1.0] {
        change(&mut runner, |world| {
            *world.get_mut::<StandardMaterial>(foreground).unwrap() = material(alpha)
        });
        let output = frame(&mut runner);
        let on = Pixels::read(&runner, &output, primary);
        let off = Pixels::read(&runner, &output, reference);
        let transmittance = sum(&on, &off) / strength;
        assert!(
            (transmittance - (1.0 - alpha)).abs() < 0.04,
            "alpha={alpha}, SSR transmittance={transmittance}"
        );
        if alpha == 0.5 {
            on.capture("ssr-transparent-foreground");
        }
        if alpha == 1.0 {
            assert!(probes.iter().all(|&(x, y)| on.at(x, y) == off.at(x, y)));
        }
    }
}

#[test]
#[ignore = "requires a native Vulkan or DX12 adapter"]
fn ssr_reflects_hdr_emission_on_glossy_pbr_and_rejects_matte() {
    for samples in [MsaaSamples::Off, MsaaSamples::X4] {
        let mut builder = fixture();
        let primary = builder.primary_image();
        let world = builder.app_mut().world_mut().unwrap();
        world.spawn(AmbientLight {
            intensity: 0.075,
            ..Default::default()
        });
        let camera = world
            .spawn((
                HdrSettings::linear(),
                Camera {
                    pipeline: nara_render_data::CameraPipeline::Pbr3d(
                        nara_render_data::Pbr3dCameraConfig {
                            msaa: samples,
                            ..Default::default()
                        },
                    ),

                    ..camera(primary, PERSPECTIVE)
                },
                ssr_camera_pose(),
                SsrSettings {
                    intensity: 0.0,
                    ..ssr_settings()
                },
            ))
            .id();
        let floor = world
            .spawn((
                floor_mesh(),
                Transform::from_translation(Vec3::new(0.0, 0.0, -5.0)),
                glossy(),
            ))
            .id();
        world.spawn(cuboid(
            Vec3::new(1.25, 1.45, 0.65),
            Vec3::new(0.0, 0.99, -4.7),
            StandardMaterial::from_color(Color::BLACK).emissive(Vec3::new(3.0, 0.35, 0.05)),
        ));
        let mut runner = builder.start().unwrap();
        let reference = frame(&mut runner);
        assert!(
            !reference
                .report
                .shared_outputs(RenderFrameTarget::Image(primary))
                .contains(&Render3dShared::SSR_SURFACE_LABEL)
        );
        let glossy_no_ssr = Pixels::read(&runner, &reference, primary);
        assert!(
            glossy_no_ssr.at(96, 62)[0] > 200,
            "emitter radiance in the scene"
        );
        change(&mut runner, |world| {
            world.get_mut::<SsrSettings>(camera).unwrap().intensity = 1.0
        });
        let output = frame(&mut runner);
        let reflected = Pixels::read(&runner, &output, primary);
        assert!(
            output
                .report
                .shared_outputs(RenderFrameTarget::Image(primary))
                .contains(&Render3dShared::SSR_SURFACE_LABEL)
        );
        assert_eq!(reflected.at(12, 12), glossy_no_ssr.at(12, 12), "sky pixel");
        let reflected_floor = (80..137)
            .flat_map(|y| (60..132).map(move |x| (x, y)))
            .filter(|&(x, y)| reflected.at(x, y)[0] > glossy_no_ssr.at(x, y)[0].saturating_add(40))
            .count();
        eprintln!("SSR brightened {reflected_floor} floor pixels at {samples:?}");
        glossy_no_ssr.capture(&format!("ssr-glossy-reference-{samples:?}"));
        reflected.capture(&format!("ssr-glossy-{samples:?}"));
        assert!(
            reflected_floor > 80,
            "emission did not reach the glossy floor"
        );

        change(&mut runner, |world| {
            *world.get_mut::<StandardMaterial>(floor).unwrap() =
                StandardMaterial::matte(Color::WHITE, 0.92);
        });
        let matte = frame(&mut runner);
        let matte_ssr = Pixels::read(&runner, &matte, primary);
        matte_ssr.capture(&format!("ssr-matte-{samples:?}"));
        change(&mut runner, |world| {
            world.get_mut::<SsrSettings>(camera).unwrap().intensity = 0.0
        });
        let matte_reference = frame(&mut runner);
        assert_eq!(
            matte_ssr.rgb_difference(&Pixels::read(&runner, &matte_reference, primary)),
            0
        );
    }
}

#[test]
#[ignore = "requires a native Vulkan or DX12 adapter"]
fn ssr_history_reprojects_glossy_hits_and_resets_without_touching_empty_tiles() {
    let mut builder = fixture();
    let primary = builder.primary_image();
    let world = builder.app_mut().world_mut().unwrap();
    let reference = image(world, EXTENT);
    let viewport = ViewportRect::new(1, 1, EXTENT.width - 1, EXTENT.height - 1).unwrap();
    let [active, fresh] = [primary, reference].map(|target| {
        world
            .spawn((
                Camera {
                    viewport: Some(viewport),
                    ..camera(target, PERSPECTIVE)
                },
                HdrSettings::linear(),
                ssr_camera_pose(),
                ssr_settings(),
            ))
            .id()
    });
    world.spawn((floor_mesh(), Transform::from_xyz(0.0, 0.0, -5.0), glossy()));
    let emission = |brightness| {
        StandardMaterial::from_color(Color::BLACK).emissive(Vec3::new(
            brightness,
            brightness * 0.15,
            0.05,
        ))
    };
    let emitter = world
        .spawn(cuboid(
            Vec3::new(1.25, 1.45, 0.65),
            Vec3::new(0.0, 0.99, -4.7),
            emission(2.0),
        ))
        .id();
    let mut runner = builder.start().unwrap();
    for step in 0..7 {
        change(&mut runner, |world| {
            world.get_mut::<Camera>(fresh).unwrap().reset_history();
            if step == 3 {
                world.get_mut::<Camera>(active).unwrap().reset_history();
            }
            if step == 5 {
                world
                    .entity_mut(active)
                    .insert(CameraLightingCut3d::default());
            }
            world
                .entity_mut(emitter)
                .insert(emission(if step % 2 == 0 { 2.0 } else { 0.38 }));
            for entity in [active, fresh] {
                world.get_mut::<Transform>(entity).unwrap().translation.x += 0.045;
            }
        });
        let output = frame(&mut runner);
        let target = RenderFrameTarget::Image(primary);
        assert!(
            output
                .report
                .pass_ids(target)
                .contains(&PassId("nara.3d.ssr"))
        );
        let resolved = Pixels::read(&runner, &output, primary);
        let current = Pixels::read(&runner, &output, reference);
        for row in 1..16 {
            for column in 1..EXTENT.width {
                assert_eq!(
                    resolved.at(column, row),
                    current.at(column, row),
                    "empty tile at {column},{row}"
                );
            }
        }
        let difference = resolved.rgb_difference(&current);
        match step {
            0 | 3 | 5 => assert_eq!(difference, 0, "history reset at frame {step}"),
            1 => assert!(
                difference > 20,
                "glossy hits must sample history, got {difference}"
            ),
            _ => {}
        }
        if step >= 3 {
            assert_no_allocations(&output);
        }
    }
    for _ in 0..4 {
        frame(&mut runner);
    }
    assert_steady(&frame(&mut runner));
}

#[test]
#[ignore = "requires a native Vulkan or DX12 adapter"]
fn ssr_uses_the_metal_tint_and_normal_map() {
    let mut builder = fixture();
    let target = builder.primary_image();
    let world = builder.app_mut().world_mut().unwrap();
    let camera = world
        .spawn((
            HdrSettings::linear(),
            camera(target, PERSPECTIVE),
            ssr_camera_pose(),
            SsrSettings {
                intensity: 0.0,
                ..ssr_settings()
            },
        ))
        .id();
    let metal = StandardMaterial::metal(Color::rgb(0.015, 0.08, 0.9), 0.05);
    let floor = world
        .spawn((
            floor_mesh(),
            Transform::from_xyz(0.0, 0.0, -5.0),
            metal.clone(),
        ))
        .id();
    world.spawn(cuboid(
        Vec3::new(1.25, 1.45, 0.65),
        Vec3::new(0.0, 0.99, -4.7),
        StandardMaterial::unlit(Color::WHITE).emissive(Vec3::splat(3.0)),
    ));
    let image = AssetProductRef::from_bytes([0x42; 32]).unwrap();
    let handle = world
        .resource_mut::<AssetServer>()
        .reserve_product::<ImageAsset>(image)
        .unwrap();
    publish_texture(
        world,
        handle,
        ImageAsset::new(
            ImageExtent::new(1, 1),
            ImageFormat::Rgba8,
            ImageColorSpace::Linear,
            vec![248, 128, 172, 255],
        )
        .unwrap(),
    );
    let bumped = metal
        .with_normal_map(TextureBinding3d {
            texture: image.into(),
            sampler: SamplerDescriptor::NEAREST_CLAMP,
            uv_set: TextureUvSet::Uv0,
            uv_transform: UvTransform2d::IDENTITY,
        })
        .unwrap();
    let mut runner = builder.start().unwrap();
    let baseline = frame(&mut runner);
    let baseline = Pixels::read(&runner, &baseline, target);
    change(&mut runner, |world| {
        world.get_mut::<SsrSettings>(camera).unwrap().intensity = 1.0
    });
    let reflected = frame(&mut runner);
    let reflected = Pixels::read(&runner, &reflected, target);
    change(&mut runner, |world| {
        *world.get_mut::<StandardMaterial>(floor).unwrap() = bumped
    });
    let redirected = frame(&mut runner);
    let redirected = Pixels::read(&runner, &redirected, target);
    reflected.capture("ssr-colored-metal");
    redirected.capture("ssr-normal-map");

    let reflected_pixels: Vec<_> = (80..137)
        .flat_map(|y| (60..132).map(move |x| (x, y)))
        .filter(|&(x, y)| {
            let [r, g, b, _] = reflected.at(x, y);
            b > baseline.at(x, y)[2].saturating_add(80)
                && b > r.saturating_add(80)
                && b > g.saturating_add(45)
        })
        .collect();
    assert!(
        reflected_pixels.len() > 80,
        "white light should reflect the base metal tint"
    );
    let redirected_pixels = reflected_pixels
        .iter()
        .filter(|&&(x, y)| reflected.at(x, y)[2] > redirected.at(x, y)[2].saturating_add(80))
        .count();
    assert!(
        redirected_pixels > reflected_pixels.len() * 3 / 4,
        "the normal map should redirect the reflection"
    );
}

#[test]
#[ignore = "requires a native Vulkan or DX12 adapter"]
fn ssr_uses_the_anisotropic_reflection_axes() {
    let mut builder = fixture();
    let target = builder.primary_image();
    let world = builder.app_mut().world_mut().unwrap();
    world.spawn((
        HdrSettings::linear(),
        camera(target, PERSPECTIVE),
        ssr_camera_pose(),
        ssr_settings(),
    ));
    let floor = world
        .spawn((floor_mesh(), Transform::from_xyz(0.0, 0.0, -5.0)))
        .id();
    world.spawn(cuboid(
        Vec3::new(1.25, 1.45, 0.65),
        Vec3::new(0.0, 0.99, -4.7),
        StandardMaterial::unlit(Color::WHITE).emissive(Vec3::splat(3.0)),
    ));
    let mut runner = builder.start().unwrap();
    let [horizontal, vertical] =
        [("x", 0.0), ("z", std::f32::consts::FRAC_PI_2)].map(|(axis, anisotropy_rotation)| {
            change(&mut runner, |world| {
                world
                    .entity_mut(floor)
                    .insert(StandardMaterial::from_asset(std::sync::Arc::new(
                        Material3dAsset::new(Material3dDescriptor {
                            base_color: Color::WHITE,
                            metallic: 1.0,
                            roughness: 0.12,
                            anisotropy_strength: 0.64,
                            anisotropy_rotation,
                            ..Default::default()
                        })
                        .unwrap(),
                    )));
            });
            let output = frame(&mut runner);
            let pixels = Pixels::read(&runner, &output, target);
            pixels.capture(&format!("ssr-anisotropic-{axis}"));
            pixels
        });
    let difference = (84..137)
        .flat_map(|y| (48..144).map(move |x| (x, y)))
        .filter(|&(x, y)| horizontal.at(x, y)[0].abs_diff(vertical.at(x, y)[0]) > 32)
        .count();
    assert!(
        difference > 80,
        "{difference} floor pixels changed when the axes rotated"
    );
}

#[test]
#[ignore = "requires a native Vulkan or DX12 adapter"]
fn e09_odd_offset_split_screen_matches_rtt_with_bloom_and_all_msaa_effects() {
    // The final sRGB pass dithers in attachment coordinates. Compare the
    // pre-dither estimates so moving a viewport does not change the test signal.
    // Match hash_pixel and quantize in post/color_ops.wesl, in 8-bit units.
    fn dither(x: u32, y: u32) -> f32 {
        let hash = |salt: u32| {
            let mut bits = x.wrapping_mul(0x9e3779b9) ^ y.wrapping_mul(0x85ebca6b) ^ salt;
            bits = (bits ^ (bits >> 16)).wrapping_mul(0x7feb352d);
            bits = (bits ^ (bits >> 15)).wrapping_mul(0x846ca68b);
            ((bits ^ (bits >> 16)) & 0x00ff_ffff) as f32 / 16777216.0
        };
        hash(0x243f6a88) + hash(0x85a308d3) - 1.0
    }

    for (samples, scaled) in [
        (MsaaSamples::Off, false),
        (MsaaSamples::X4, false),
        (MsaaSamples::X4, true),
    ] {
        let mut builder = fixture();
        let primary = builder.primary_image();
        let world = builder.app_mut().world_mut().unwrap();
        let half = Extent2d {
            width: EXTENT.width / 2 - 3,
            height: EXTENT.height - 3,
        };
        let mut objects = Vec::new();
        for (index, color) in [
            (0, Vec3::new(3.0, 0.03, 0.01)),
            (1, Vec3::new(0.01, 0.04, 3.0)),
        ] {
            let layer = RenderLayers::layer(index);
            let reference = image(world, half);
            let movement = if index == 0 { 1.0 } else { -1.0 };
            for (target, viewport) in [
                (
                    primary,
                    ViewportRect::new(1 + u32::from(index) * 96, 1, half.width, half.height),
                ),
                (reference, None),
            ] {
                world.spawn((
                    HdrSettings::linear(),
                    Camera {
                        pipeline: nara_render_data::CameraPipeline::Pbr3d(
                            nara_render_data::Pbr3dCameraConfig {
                                msaa: samples,
                                ..Default::default()
                            },
                        ),
                        viewport,
                        render_layers: layer,
                        order: i32::from(index),
                        ..camera(target, PERSPECTIVE)
                    },
                    ssr_camera_pose(),
                    TaaSettings::default(),
                    nara_render_data_3d::TemporalUpscaler {
                        scale: nara_render_data_3d::RenderScalePolicy::Fixed(if !scaled {
                            1.
                        } else if index == 0 {
                            0.75
                        } else {
                            0.5
                        }),
                        ..Default::default()
                    },
                    BloomSettings {
                        threshold: 0.25,
                        intensity: 0.8,
                        radius: 8.0,
                        ..Default::default()
                    },
                    MotionBlurSettings::default(),
                    DepthOfFieldSettings {
                        focus_distance: 8.0,
                        aperture_f_stop: 0.7,
                        focal_length_mm: 250.0,
                        ..Default::default()
                    },
                    ssr_settings(),
                ));
            }
            world.spawn((
                layer,
                floor_mesh(),
                Transform::from_translation(Vec3::new(0.0, 0.0, -5.0)),
                glossy(),
            ));
            let cube = world
                .spawn(cuboid(
                    Vec3::new(1.25, 1.45, 0.65),
                    Vec3::new(0.65 * movement, 0.99, -4.7),
                    StandardMaterial::from_color(Color::BLACK).emissive(color),
                ))
                .insert(layer)
                .id();
            objects.push((cube, movement, reference));
        }
        let mut runner = builder.start().unwrap();
        for index in 0..12 {
            change(&mut runner, |world| {
                for &(cube, direction, _) in &objects {
                    world.get_mut::<Transform>(cube).unwrap().translation.x =
                        direction * (0.65 + index as f32 * 0.06);
                }
            });
            let result = frame(&mut runner);
            if index == 0 {
                // A divergent first replay contaminates later SSR and TAA history.
                for image in [primary, objects[0].2, objects[1].2] {
                    let target = RenderFrameTarget::Image(image);
                    let passes = result.report.pass_ids(target);
                    assert_eq!(
                        passes
                            .iter()
                            .filter(|id| **id == PassId("3d.reflectance"))
                            .count(),
                        if image == primary { 2 } else { 1 }
                    );
                    assert!(
                        !passes.contains(&PassId("3d.reflectance_resolve")),
                        "{samples:?} {target:?} {passes:?}"
                    );
                }
            }
            if index < 3 {
                continue;
            }
            if index >= 4 {
                assert_steady(&result);
            }
            let target = RenderFrameTarget::Image(primary);
            assert_eq!(result.report.view_count(target), 2);
            for id in [
                "nara.3d.ssr",
                "nara.reconstruct",
                "nara.3d.motion_blur",
                "nara.3d.depth_of_field",
            ] {
                assert_eq!(
                    result
                        .report
                        .pass_ids(target)
                        .iter()
                        .filter(|pass| **pass == PassId(id))
                        .count(),
                    2
                );
            }
            let split = Pixels::read(&runner, &result, primary);
            if index == 11 {
                split.capture(&format!("split-screen-{samples:?}"));
                eprintln!(
                    "{samples:?} split screen steady allocations: {:?}",
                    result.report.work
                );
            }
            for (view, &(_, _, reference)) in objects.iter().enumerate() {
                let independent = Pixels::read(&runner, &result, reference);
                let view_start = 1 + view as u32 * 96;
                // Each reference must actually see its own moving emitter.
                let (channel, other) = if view == 0 { (0, 2) } else { (2, 0) };
                let (pixels, _) = independent.rgba.as_chunks::<4>();
                assert!(
                    pixels
                        .iter()
                        .any(|pixel| pixel[channel] > pixel[other].saturating_add(100)),
                    "{samples:?}, frame {index}, view {view} missing its layer's emitter"
                );
                let mut max_difference = 0.0_f32;
                for y in 0..half.height {
                    for x in 0..half.width {
                        let actual = split.at(view_start + x, y + 1);
                        let expected = independent.at(x, y);
                        let noise = dither(view_start + x, y + 1) - dither(x, y);
                        for (channel, (a, b)) in actual.into_iter().zip(expected).enumerate() {
                            let raw = f32::from(a) - f32::from(b);
                            let delta =
                                if channel == 3 || matches!(a, 0 | 255) || matches!(b, 0 | 255) {
                                    raw
                                } else {
                                    raw - noise
                                };
                            max_difference = max_difference.max(delta.abs());
                        }
                    }
                }
                assert!(
                    max_difference <= 2.0,
                    "{samples:?}, frame {index}, view {view}, split vs RTT difference {max_difference}"
                );
            }
        }
    }
}

#[test]
#[ignore = "requires a native Vulkan or DX12 adapter"]
fn overlapping_pip_keeps_its_depth_and_color_out_of_fullscreen_history() {
    let mut builder = fixture();
    let primary = builder.primary_image();
    let world = builder.app_mut().world_mut().unwrap();
    let reference = image(world, EXTENT);
    let viewport = ViewportRect::new(78, 40, 76, 62).unwrap();
    let pip_reference = image(world, viewport.extent());
    let fullscreen_layer = RenderLayers::layer(0);
    let pip_layer = RenderLayers::layer(1);
    for target in [primary, reference] {
        world.spawn((
            HdrSettings::linear(),
            camera(target, PERSPECTIVE).with_render_layers(fullscreen_layer),
            DepthOfFieldSettings {
                enabled: true,
                focus_distance: 4.0,
                aperture_f_stop: 0.7,
                focal_length_mm: 250.0,
                max_blur_px: 16.0,
                ..Default::default()
            },
            TaaSettings::default(),
        ));
    }
    let mut spawn_pip = |target, viewport| {
        world
            .spawn((
                HdrSettings::linear(),
                Camera {
                    viewport,
                    order: 1,
                    render_layers: pip_layer,
                    ..camera(target, PERSPECTIVE)
                },
            ))
            .id()
    };
    let pip = spawn_pip(primary, Some(viewport));
    spawn_pip(pip_reference, None);
    let subject = world
        .spawn(cuboid(
            Vec3::new(1.24, 0.82, 0.06),
            Vec3::new(0.0, 0.0, -4.0),
            StandardMaterial::unlit(Color::rgb(0.025, 0.35, 0.9)),
        ))
        .insert(fullscreen_layer)
        .id();
    world
        .spawn(cuboid(
            Vec3::new(6.0, 1.0, 0.06),
            Vec3::new(0.0, -0.5, -9.0),
            StandardMaterial::unlit(Color::rgb(0.025, 0.55, 0.12)),
        ))
        .insert(fullscreen_layer);
    world
        .spawn(cuboid(
            Vec3::new(0.22, 0.36, 0.02),
            Vec3::new(0.0, 0.0, -0.55),
            StandardMaterial::unlit(Color::rgb(0.95, 0.035, 0.01)),
        ))
        .insert(pip_layer);

    let mut runner = builder.start().unwrap();
    for i in 0..10 {
        change(&mut runner, |world| {
            world.get_mut::<Transform>(subject).unwrap().translation.x = -0.4 + i as f32 * 0.09;
            if i == 6 {
                world.despawn(pip);
            }
        });
        let result = frame(&mut runner);
        let actual = Pixels::read(&runner, &result, primary);
        let fullscreen = Pixels::read(&runner, &result, reference);
        let inset = Pixels::read(&runner, &result, pip_reference);
        if i == 5 {
            actual.capture("overlapping-pip");
        } else if i == 6 {
            actual.capture("overlapping-pip-removed");
        }
        for y in 0..EXTENT.height {
            for x in 0..EXTENT.width {
                let inset_x = x.wrapping_sub(viewport.physical_x);
                let inset_y = y.wrapping_sub(viewport.physical_y);
                let in_pip = i < 6 && inset_x < inset.extent.width && inset_y < inset.extent.height;
                let expected = if in_pip {
                    inset.at(inset_x, inset_y)
                } else {
                    fullscreen.at(x, y)
                };
                let delta = actual
                    .at(x, y)
                    .into_iter()
                    .zip(expected)
                    .map(|(actual, expected)| actual.abs_diff(expected))
                    .max()
                    .unwrap();
                assert!(
                    delta <= if in_pip { 2 } else { 1 },
                    "frame {i} pixel ({x}, {y}), {:?} vs {expected:?}",
                    actual.at(x, y)
                );
            }
        }
    }
}

#[path = "stylized/captures.rs"]
mod stylized;
#[path = "temporal/taa_history.rs"]
mod taa_history;
#[path = "temporal/tilt_shift.rs"]
mod tilt_shift;

#[test]
#[ignore = "requires native Vulkan WGPU"]
fn depth_of_field_tilt_shift_band_and_cutout_are_sharp() {
    let mut builder = fixture();
    let primary = builder.primary_image();
    let world = builder.app_mut().world_mut().unwrap();
    let camera = world
        .spawn((camera(primary, ORTHOGRAPHIC), HdrSettings::linear()))
        .id();
    // A flat chart isolates screen-space defocus. The cutout at its center
    // reveals a second, genuinely distant layer through alternating holes.
    for i in 0..16 {
        world.spawn(cuboid(
            Vec3::new(1.0 / 6.0, 4.0, 0.1),
            Vec3::new((i as f32 - 7.5) / 3.0, 0.0, -4.05),
            StandardMaterial::unlit(Color::WHITE),
        ));
    }
    world.spawn(cuboid(
        Vec3::new(6.0, 4.0, 0.1),
        Vec3::new(0.0, 0.0, -9.0),
        StandardMaterial::unlit(Color::rgb(0.0, 0.0, 1.0)),
    ));
    let product = AssetProductRef::from_bytes([0x76; 32]).unwrap();
    let handle = world
        .resource_mut::<AssetServer>()
        .reserve_product::<ImageAsset>(product)
        .unwrap();
    let pixels = (0..64)
        .flat_map(|i| [0, 255, 0, if (i + i / 8) % 2 == 0 { 255 } else { 0 }])
        .collect();
    publish_texture(
        world,
        handle,
        ImageAsset::new(
            ImageExtent::new(8, 8),
            ImageFormat::Rgba8,
            ImageColorSpace::Linear,
            pixels,
        )
        .unwrap(),
    );
    world.spawn((
        Mesh3d::from_mesh(geometry::quad(Vec2::splat(0.8)).unwrap()),
        Transform::from_xyz(0.0, 0.0, -3.99),
        StandardMaterial::unlit(Color::WHITE)
            .alpha_mode(AlphaMode::Mask { cutoff: 0.5 })
            .with_base_color_texture(TextureBinding3d {
                texture: product.into(),
                sampler: SamplerDescriptor::NEAREST_CLAMP,
                uv_set: TextureUvSet::Uv0,
                uv_transform: UvTransform2d::IDENTITY,
            })
            .unwrap(),
    ));
    let mut runner = builder.start().unwrap();
    let original = frame(&mut runner);
    let sharp = Pixels::read(&runner, &original, primary);
    change(&mut runner, |world| {
        world.entity_mut(camera).insert(DepthOfFieldSettings {
            focus_distance: 4.0,
            focus_band_height: 0.25,
            tilt_angle_radians: 0.12,
            near_blur_scale: 0.2,
            far_blur_scale: 1.0,
            max_blur_px: 18.0,
            focal_length_mm: 100.0,
            aperture_f_stop: 1.0,
            ..Default::default()
        });
    });
    let output = frame(&mut runner);
    let blurred = Pixels::read(&runner, &output, primary);
    if let Some(dir) = std::env::var_os("NARA_VISUAL_OUT_DIR") {
        std::fs::create_dir_all(&dir).unwrap();
        write_rgba8_png(
            std::path::PathBuf::from(dir).join("tilt_shift_dof.png"),
            EXTENT.width,
            EXTENT.height,
            &blurred.rgba,
        )
        .unwrap();
    }
    let contrast = |y| {
        let row = (15..177).map(|x| blurred.at(x, y)[0]);
        row.clone().max().unwrap() - row.min().unwrap()
    };
    let [top, middle, bottom] = [6, 72, 137].map(contrast);
    assert!(
        top + 20 < bottom && bottom < middle && middle > 245,
        "contrast {top}/{middle}/{bottom}"
    );
    let mut cutout = 0;
    for y in 58..86 {
        for x in 82..110 {
            let pixel = sharp.at(x, y);
            if pixel[1] > 245 && pixel[0] == 0 {
                assert_eq!(blurred.at(x, y), pixel);
                cutout += 1;
            } else {
                assert_eq!(blurred.at(x, y)[1], pixel[1]);
            }
        }
    }
    assert!(cutout > 250);
    for _ in 0..4 {
        frame(&mut runner);
    }
    assert_steady(&frame(&mut runner));
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn ssr_uses_compact_budget_before_requesting_msaa_inputs() {
    use nara_render_core::gpu::{RenderBudgetPreset, RenderMemoryBudget};
    let mut builder = fixture();
    let primary = builder.primary_image();
    let world = builder.app_mut().world_mut().unwrap();
    world.insert_resource(RenderMemoryBudget::for_preset(
        RenderBudgetPreset::CompactTbdr,
    ));
    let mut cam = camera(primary, PERSPECTIVE);
    cam.pbr_mut().unwrap().msaa = MsaaSamples::X4;
    world.spawn((
        cam,
        ssr_camera_pose(),
        HdrSettings::linear(),
        ssr_settings(),
    ));
    world.spawn((
        floor_mesh(),
        Transform::from_translation(Vec3::new(0., 0., -5.)),
        glossy(),
    ));
    let mut runner = builder.start().unwrap();
    for i in 0..6 {
        let result = frame(&mut runner);
        let passes = result.report.pass_ids(RenderFrameTarget::Image(primary));
        assert!(!passes.is_empty());
        assert!(!passes.contains(&PassId("3d.ssr_msaa_delta")), "{passes:?}");
        assert!(!passes.contains(&PassId("nara.3d.ssr")), "{passes:?}");
        if i >= 4 {
            assert_no_allocations(&result);
        }
    }
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn ssr_reflects_dark_hits_and_preserves_msaa_samples() {
    use nara_render_3d::{ProceduralSky, Skybox};
    let mut builder = fixture();
    let primary = builder.primary_image();
    let world = builder.app_mut().world_mut().unwrap();
    let reference = image(world, EXTENT);
    let pose = ssr_camera_pose();
    for target in [primary, reference] {
        let mut camera = camera(target, PERSPECTIVE);
        camera.pbr_mut().unwrap().msaa = MsaaSamples::X4;
        let mut entity = world.spawn((
            camera,
            pose,
            HdrSettings::linear(),
            // Give both surfaces a known specular IBL term, independent of sky baking.
            nara_render_3d::EnvironmentMap::try_equirectangular(2, 1, vec![[1.0; 3]; 2]).unwrap(),
            Skybox {
                procedural: Some(ProceduralSky {
                    zenith: Color::WHITE,
                    horizon: Color::WHITE,
                    ground: Color::WHITE,
                }),
                ..Default::default()
            },
        ));
        if target == primary {
            entity.insert(ssr_settings());
        }
    }
    let unlit = |base_color, alpha_mode| {
        StandardMaterial::from_asset(std::sync::Arc::new(
            Material3dAsset::new(Material3dDescriptor {
                shading_model: ShadingModel3d::Unlit,
                base_color,
                alpha_mode,
                ..Default::default()
            })
            .unwrap(),
        ))
    };
    world.spawn((
        floor_mesh(),
        Transform::from_translation(Vec3::new(0., 0., -5.)),
        glossy(),
    ));
    world.spawn(cuboid(
        Vec3::new(1.25, 1.45, 0.65),
        Vec3::new(0., 0.99, -4.7),
        unlit(Color::BLACK, AlphaMode::Opaque),
    ));
    // An opaque red diagonal occludes a blue blend draw against white sky.
    // Broadcasting the average makes the surviving red samples leak white.
    for (z, size, color, alpha, angle) in [
        (1., 0.16, Color::rgb(1., 0., 0.), AlphaMode::Opaque, 0.47),
        (
            1.3,
            0.34,
            Color::rgb(0., 0., 1.),
            AlphaMode::Blend(BlendMode::Premultiplied),
            0.,
        ),
    ] {
        let position = pose.translation + pose.rotation * (Vec3::new(-0.43, 0.28, -1.) * z);
        let (mesh, mut transform, material) = cuboid(
            Vec3::new(size * z, size * z, 0.002),
            position,
            unlit(color, alpha),
        );
        transform.rotation = pose.rotation * Quat::from_rotation_z(angle);
        world.spawn((mesh, transform, material));
    }
    let mut runner = builder.start().unwrap();
    for index in 0..8 {
        let result = frame(&mut runner);
        let passes = result.report.pass_ids(RenderFrameTarget::Image(primary));
        assert!(passes.contains(&PassId("3d.ssr_msaa_delta")), "{passes:?}");
        assert!(!passes.contains(&PassId("3d.ssr_msaa_seed")));
        let on = Pixels::read(&runner, &result, primary);
        let off = Pixels::read(&runner, &result, reference);
        if index == 4 {
            on.capture("ssr-dark-on");
            off.capture("ssr-dark-off");
        }
        if index < 4 {
            continue;
        }
        assert_no_allocations(&result);
        let mut edges = 0;
        for y in 8..55 {
            for x in 8..65 {
                let expected = off.at(x, y);
                if expected[0] > 50 && expected[2] > 50 && expected[1] < 4 {
                    edges += 1;
                    let actual = on.at(x, y);
                    assert!(
                        actual
                            .into_iter()
                            .zip(expected)
                            .all(|(a, b)| a.abs_diff(b) <= 3),
                        "edge ({x},{y}) {actual:?} vs {expected:?}"
                    );
                }
            }
        }
        assert!(edges > 16, "missing partially covered diagonal ({edges})");
        let dark_hits = (80..137)
            .flat_map(|y| (60..132).map(move |x| (x, y)))
            .filter(|&(x, y)| {
                let before = off.at(x, y)[0];
                before > 110 && on.at(x, y)[0].saturating_add(35) < before
            })
            .count();
        assert!(
            dark_hits > 40,
            "dark reflected object must replace sky IBL ({dark_hits})"
        );
    }
}

#[test]
fn stock_3d_registry_supports_pipelined_execution() {
    use nara_render_core::gpu::RenderPassRegistry;
    let mut app = App::new();
    app.add_plugins(nara_render_3d::Render3dPlugins).unwrap();
    app.add_plugins((
        nara_post_process::PostProcessPlugin,
        nara_post_process_3d::PostProcess3dPlugin,
    ))
    .unwrap();
    let passes = app.world().non_send::<RenderPassRegistry>();
    assert!(passes.supports_pipelined_execution());
}

#[cfg(target_os = "macos")]
#[test]
fn metal_taa_dejitters_first_frame_and_cuts() {
    use nara_render_core::{
        RenderFramePacket, ViewPipelineId,
        gpu::{
            GraphPass, PostProcessStage, RenderPassContext, RenderPassRegistry, WgpuRenderError,
            post_process::{PostProcessPass, PostProcessViewScope},
        },
    };
    use std::sync::{Arc, Mutex};
    struct Observe(Arc<Mutex<Vec<bool>>>);
    impl PostProcessPass for Observe {
        fn render_domain(&self) -> Option<nara_render_core::gpu::RenderDomain> {
            Some(nara_render_core::gpu::RenderDomain::Display)
        }
        fn view_scope(&self, _: &World, frame: &RenderFramePacket) -> PostProcessViewScope {
            PostProcessViewScope::Views(frame.views().iter().map(|v| v.id).collect())
        }
        fn record(
            &mut self,
            context: &mut RenderPassContext<'_>,
            _: GraphPass<'_>,
        ) -> Result<(), WgpuRenderError> {
            self.0
                .lock()
                .unwrap()
                .push(context.scene_color_dejittered());
            context.begin_color_pass("observe TAA", wgpu::LoadOp::Clear(wgpu::Color::BLACK));
            Ok(())
        }
    }
    let gpu = match OffscreenRunner::request_gpu(Some(wgpu::Backends::METAL), None) {
        Ok(gpu) => gpu,
        Err(nara_render_core::gpu::WgpuRenderError::Device(message))
            if message.contains("metal found no adapters")
                && std::env::var_os("MTL_DEBUG_LAYER").is_none() =>
        {
            eprintln!("Skipping Metal execution on a host without an adapter");
            return;
        }
        Err(error) => panic!("Metal initialization failed: {error}"),
    };
    let observed = Arc::new(Mutex::new(Vec::new()));
    let mut builder = fixture_with_gpu(gpu);
    let primary = builder.primary_image();
    let world = builder.app_mut().world_mut().unwrap();
    world
        .get_non_send_mut::<RenderPassRegistry>()
        .unwrap()
        .register_pipeline_post_process(
            ViewPipelineId::RENDER_3D,
            PassId("test.after_taa"),
            PostProcessStage::AfterView,
            Observe(observed.clone()),
        )
        .unwrap();
    let entity = world
        .spawn((
            camera(primary, ORTHOGRAPHIC),
            TaaSettings::default(),
            HdrSettings::linear(),
        ))
        .id();
    let mut runner = builder.start().unwrap();
    frame(&mut runner);
    change(&mut runner, |world| {
        world
            .entity_mut(entity)
            .insert(nara_render_data::CameraCut3d::default());
    });
    frame(&mut runner);
    change(&mut runner, |world| {
        world
            .entity_mut(entity)
            .insert(CameraLightingCut3d::default());
    });
    frame(&mut runner);
    assert_eq!(*observed.lock().unwrap(), vec![true; 3]);
}

mod gpu_native {
    use super::*;

    #[test]
    #[ignore = "requires a native WGPU adapter"]
    fn ssr_hiz_hits_thin_emissive_strip_at_low_steps_on_odd_viewport_and_is_steady() {
        let odd_extent = Extent2d {
            width: 193,
            height: 145,
        };
        let mut builder = fixture();
        let world = builder.app_mut().world_mut().unwrap();
        let target = image(world, odd_extent);
        let reference = image(world, odd_extent);
        let pose = ssr_camera_pose();
        world.spawn((
            HdrSettings::linear(),
            camera(target, PERSPECTIVE),
            pose,
            SsrSettings {
                max_steps: 16,
                thickness: 0.24,
                ..Default::default()
            },
        ));
        world.spawn((HdrSettings::linear(), camera(reference, PERSPECTIVE), pose));
        world.spawn((
            floor_mesh(),
            Transform::from_translation(Vec3::new(0.0, 0.0, -5.0)),
            glossy(),
        ));
        // A ~3-pixel-tall horizontal emissive strip ~67 pixels above its floor reflection.
        // Coarse 16-step uniform marching skips over it; Hi-Z DDA pinpoints it cleanly.
        world.spawn(cuboid(
            Vec3::new(4.0, 0.12, 0.12),
            Vec3::new(0.0, 1.6, -4.7),
            StandardMaterial::from_color(Color::BLACK).emissive(Vec3::new(4.0, 0.1, 0.05)),
        ));
        let mut runner = builder.start().unwrap();
        let mut latest_output = None;
        for i in 0..7 {
            let output = frame(&mut runner);
            if i >= 4 {
                assert_steady(&output);
            }
            latest_output = Some(output);
        }
        let output = latest_output.unwrap();
        let on = Pixels::read(&runner, &output, target);
        let off = Pixels::read(&runner, &output, reference);
        on.capture("ssr-hiz-thin-strip-on");
        off.capture("ssr-hiz-thin-strip-off");

        let direct_strip = (30..62)
            .flat_map(|y| (30..163).map(move |x| (x, y)))
            .filter(|&(x, y)| off.at(x, y)[0] > 180 && off.at(x, y)[1] < 90)
            .count();
        assert!(
            direct_strip > 100,
            "thin emissive strip must be visible ({direct_strip})"
        );
        let reflected_strip = (90..140)
            .flat_map(|y| (30..163).map(move |x| (x, y)))
            .filter(|&(x, y)| {
                let ssr = on.at(x, y);
                let base = off.at(x, y);
                ssr[0] > base[0].saturating_add(40) && ssr[0] > ssr[2].saturating_add(30)
            })
            .count();
        eprintln!("Hi-Z SSR max_steps=16 odd 193x145 reflected strip pixels: {reflected_strip}");
        assert!(
            reflected_strip > 60,
            "Hi-Z SSR must hit the thin strip at max_steps=16 ({reflected_strip})"
        );
    }

    #[test]
    #[ignore = "requires a native WGPU adapter"]
    fn ssr_hiz_grazing_glossy_floor_has_no_self_intersection_and_is_steady() {
        let odd_extent = Extent2d {
            width: 193,
            height: 145,
        };
        let mut builder = fixture();
        let world = builder.app_mut().world_mut().unwrap();
        let target = image(world, odd_extent);
        let reference = image(world, odd_extent);
        // Low grazing camera looking nearly parallel to a long glossy green floor under black sky.
        let grazing_pose = Transform::from_translation(Vec3::new(0.0, 0.35, 2.0))
            .try_looking_at(Vec3::new(0.0, 0.32, -10.0), Vec3::Y)
            .unwrap();
        world.spawn((
            HdrSettings::linear(),
            camera(target, PERSPECTIVE),
            grazing_pose,
            SsrSettings {
                max_steps: 48,
                thickness: 0.24,
                ..Default::default()
            },
        ));
        world.spawn((
            HdrSettings::linear(),
            camera(reference, PERSPECTIVE),
            grazing_pose,
        ));
        world.spawn((
            Mesh3d::from_mesh(geometry::plane(Vec2::new(24.0, 48.0)).unwrap()),
            Transform::from_translation(Vec3::new(0.0, 0.0, -20.0)),
            StandardMaterial::metal(Color::WHITE, 0.04).emissive(Vec3::new(0.0, 0.25, 0.0)),
        ));
        let mut runner = builder.start().unwrap();
        let mut latest_output = None;
        for i in 0..7 {
            let output = frame(&mut runner);
            if i >= 4 {
                assert_steady(&output);
            }
            latest_output = Some(output);
        }
        let output = latest_output.unwrap();
        let on = Pixels::read(&runner, &output, target);
        let off = Pixels::read(&runner, &output, reference);
        on.capture("ssr-hiz-grazing-floor-on");
        off.capture("ssr-hiz-grazing-floor-off");

        let floor_pixels = (0..odd_extent.height)
            .flat_map(|y| (0..odd_extent.width).map(move |x| (x, y)))
            .filter(|&(x, y)| off.at(x, y)[1] > 60)
            .count();
        assert!(
            floor_pixels > 4_000,
            "grazing floor must cover a substantial viewport region ({floor_pixels})"
        );
        let self_hits = (0..odd_extent.height)
            .flat_map(|y| (0..odd_extent.width).map(move |x| (x, y)))
            .filter(|&(x, y)| on.at(x, y)[1].abs_diff(off.at(x, y)[1]) > 2)
            .count();
        assert_eq!(
            self_hits, 0,
            "grazing glossy floor under empty sky must have zero self-intersections ({self_hits})"
        );
    }

    #[test]
    #[ignore = "requires a native WGPU adapter"]
    fn ssr_hiz_non_zero_viewport_origin_reflects_thin_strip_and_is_steady() {
        let attachment_extent = Extent2d {
            width: 256,
            height: 208,
        };
        let odd_extent = Extent2d {
            width: 193,
            height: 145,
        };
        let inset = ViewportRect::new(37, 29, odd_extent.width, odd_extent.height).unwrap();
        let mut builder = fixture();
        let world = builder.app_mut().world_mut().unwrap();
        let target = image(world, attachment_extent);
        let full_ssr = image(world, odd_extent);
        let baseline = image(world, odd_extent);
        let pose = ssr_camera_pose();
        let settings = SsrSettings {
            max_steps: 16,
            thickness: 0.24,
            ..Default::default()
        };
        world.spawn((
            HdrSettings::linear(),
            Camera {
                viewport: Some(inset),
                ..camera(target, PERSPECTIVE)
            },
            pose,
            settings,
        ));
        world.spawn((
            HdrSettings::linear(),
            camera(full_ssr, PERSPECTIVE),
            pose,
            settings,
        ));
        world.spawn((HdrSettings::linear(), camera(baseline, PERSPECTIVE), pose));
        world.spawn((
            floor_mesh(),
            Transform::from_translation(Vec3::new(0.0, 0.0, -5.0)),
            glossy(),
        ));
        world.spawn(cuboid(
            Vec3::new(4.0, 0.12, 0.12),
            Vec3::new(0.0, 1.6, -4.7),
            StandardMaterial::from_color(Color::BLACK).emissive(Vec3::new(4.0, 0.1, 0.05)),
        ));
        let mut runner = builder.start().unwrap();
        let mut latest_output = None;
        for i in 0..7 {
            let output = frame(&mut runner);
            if i >= 4 {
                assert_steady(&output);
            }
            latest_output = Some(output);
        }
        let output = latest_output.unwrap();
        let inset_pixels = Pixels::read(&runner, &output, target);
        let full_pixels = Pixels::read(&runner, &output, full_ssr);
        let off_pixels = Pixels::read(&runner, &output, baseline);
        inset_pixels.capture("ssr-hiz-nonzero-origin-inset");
        full_pixels.capture("ssr-hiz-nonzero-origin-full");

        let reflected_strip = (90..140)
            .flat_map(|y| (30..163).map(move |x| (x, y)))
            .filter(|&(x, y)| {
                let ssr = inset_pixels.at(inset.physical_x + x, inset.physical_y + y);
                let base = off_pixels.at(x, y);
                ssr[0] > base[0].saturating_add(40) && ssr[0] > ssr[2].saturating_add(30)
            })
            .count();
        assert!(
            reflected_strip > 60,
            "non-zero viewport origin Hi-Z SSR must reflect thin strip ({reflected_strip})"
        );
        let mut max_channel_diff = 0_u8;
        for y in 0..odd_extent.height {
            for x in 0..odd_extent.width {
                let actual = inset_pixels.at(inset.physical_x + x, inset.physical_y + y);
                let expected = full_pixels.at(x, y);
                for (a, b) in actual.into_iter().zip(expected) {
                    max_channel_diff = max_channel_diff.max(a.abs_diff(b));
                }
            }
        }
        assert!(
            max_channel_diff <= 4,
            "inset viewport Hi-Z SSR must match origin-(0,0) RTT within dither tolerance (max_diff={max_channel_diff})"
        );
    }

    #[test]
    #[ignore = "requires a native WGPU adapter"]
    fn ssr_hiz_toward_camera_reflection_hits_foreground_thin_wall_without_tunneling() {
        let odd_extent = Extent2d {
            width: 193,
            height: 145,
        };
        let mut builder = fixture();
        let world = builder.app_mut().world_mut().unwrap();
        let target = image(world, odd_extent);
        let reference = image(world, odd_extent);
        // Camera at origin looking down -Z: an angled glossy mirror on the left reflects rays
        // strongly back toward the camera (+Z) across a thin foreground emissive wall on the right.
        // With thickness = 0.015m and depth change ~0.04-0.06m/px, evaluating only z_enter tunnels
        // through the wall; crossing & z_exit handling produces a solid reflection.
        world.spawn((
            HdrSettings::linear(),
            camera(target, PERSPECTIVE),
            Transform::IDENTITY,
            SsrSettings {
                max_steps: 96,
                thickness: 0.015,
                max_distance: 20.0,
                ..Default::default()
            },
        ));
        world.spawn((
            HdrSettings::linear(),
            camera(reference, PERSPECTIVE),
            Transform::IDENTITY,
        ));
        let (mirror_mesh, mut mirror_transform, mirror_mat) = cuboid(
            Vec3::new(2.4, 3.6, 0.1),
            Vec3::new(-2.0, 0.0, -12.0),
            glossy(),
        );
        mirror_transform.rotation = Quat::from_rotation_y(0.42);
        world.spawn((mirror_mesh, mirror_transform, mirror_mat));
        world.spawn(cuboid(
            Vec3::new(3.1, 5.0, 0.02),
            Vec3::new(2.05, 0.0, -7.0),
            StandardMaterial::from_color(Color::BLACK).emissive(Vec3::new(4.0, 0.08, 0.04)),
        ));
        let mut runner = builder.start().unwrap();
        let mut latest_output = None;
        for i in 0..7 {
            let output = frame(&mut runner);
            if i >= 4 {
                assert_steady(&output);
            }
            latest_output = Some(output);
        }
        let output = latest_output.unwrap();
        let on = Pixels::read(&runner, &output, target);
        let off = Pixels::read(&runner, &output, reference);
        on.capture("ssr-hiz-toward-camera-wall-on");
        off.capture("ssr-hiz-toward-camera-wall-off");

        let direct_wall = (30..115)
            .flat_map(|y| (107..169).map(move |x| (x, y)))
            .filter(|&(x, y)| off.at(x, y)[0] > 180 && off.at(x, y)[2] < 90)
            .count();
        assert!(
            direct_wall > 400,
            "foreground thin emissive wall must be visible ({direct_wall})"
        );
        let is_reflected = |x: u32, y: u32| {
            let ssr = on.at(x, y);
            let base = off.at(x, y);
            ssr[0] > base[0].saturating_add(60) && ssr[0] > ssr[2].saturating_add(60)
        };
        let reflected_wall = (45..100)
            .flat_map(|y| (60..84).map(move |x| (x, y)))
            .filter(|&(x, y)| is_reflected(x, y))
            .count();
        eprintln!("Hi-Z SSR toward-camera thin wall reflected pixels: {reflected_wall}");
        assert!(
            reflected_wall > 400,
            "toward-camera reflection must solidly hit the foreground thin wall ({reflected_wall})"
        );
        let tunneled: Vec<u32> = (67..79).filter(|&x| !is_reflected(x, 72)).collect();
        assert!(
            tunneled.is_empty(),
            "toward-camera reflection must not tunnel through the foreground thin wall (missed x={tunneled:?})"
        );
    }

    #[test]
    #[ignore = "requires a native WGPU adapter"]
    fn dual_view_painterly_and_ink_crease_steady_zero_churn() {
        use nara_post_process_3d::{InkCreaseSettings3d, PainterlySettings3d};

        let mut builder = fixture();
        let primary = builder.primary_image();
        let world = builder.app_mut().world_mut().unwrap();
        let secondary = image(world, EXTENT);
        let cam_a = world
            .spawn((
                HdrSettings::linear(),
                camera(primary, PERSPECTIVE),
                Transform::from_translation(Vec3::new(0.0, 1.2, 4.5))
                    .try_looking_at(Vec3::ZERO, Vec3::Y)
                    .unwrap(),
                PainterlySettings3d {
                    enabled: true,
                    strength: 0.85,
                    brush_radius: 4.0,
                    ..Default::default()
                },
                InkCreaseSettings3d {
                    enabled: true,
                    thickness: 1.5,
                    ..Default::default()
                },
            ))
            .id();
        let cam_b = world
            .spawn((
                HdrSettings::linear(),
                camera(secondary, PERSPECTIVE),
                Transform::from_translation(Vec3::new(3.5, 1.5, 3.5))
                    .try_looking_at(Vec3::ZERO, Vec3::Y)
                    .unwrap(),
                PainterlySettings3d {
                    enabled: true,
                    strength: 0.65,
                    brush_radius: 3.0,
                    ..Default::default()
                },
                InkCreaseSettings3d {
                    enabled: true,
                    thickness: 1.25,
                    ..Default::default()
                },
            ))
            .id();
        world.spawn(AmbientLight {
            intensity: 0.8,
            ..Default::default()
        });
        world.spawn(cuboid(
            Vec3::splat(1.6),
            Vec3::ZERO,
            StandardMaterial::matte(Color::rgb(0.8, 0.45, 0.2), 0.7),
        ));
        let mut runner = builder.start().unwrap();
        for i in 0..8 {
            change(&mut runner, |world| {
                world
                    .get_mut::<PainterlySettings3d>(cam_a)
                    .unwrap()
                    .strength = 0.75 + 0.02 * (i as f32);
                world.get_mut::<InkCreaseSettings3d>(cam_b).unwrap().opacity =
                    0.8 + 0.02 * (i as f32);
            });
            let output = frame(&mut runner);
            for target in [
                RenderFrameTarget::Image(primary),
                RenderFrameTarget::Image(secondary),
            ] {
                let passes = output.report.pass_ids(target);
                assert!(passes.contains(&PassId("nara.3d.painterly")), "{passes:?}");
                assert!(passes.contains(&PassId("nara.3d.ink_crease")), "{passes:?}");
            }
            if i >= 3 {
                assert_steady(&output);
            }
        }
    }

    #[test]
    #[ignore = "requires a native WGPU adapter"]
    fn separable_motion_blur_odd_inset_max_radius_matches_origin_zero_and_is_steady() {
        let attachment_extent = Extent2d {
            width: 200,
            height: 140,
        };
        let odd_extent = Extent2d {
            width: 137,
            height: 89,
        };
        let inset = ViewportRect::new(37, 29, odd_extent.width, odd_extent.height).unwrap();
        let motion = MotionBlurSettings {
            shutter_scale: 1.0,
            max_blur_px: 64.0,
            sample_count: 24,
            ..Default::default()
        };
        let mut builder = fixture();
        let world = builder.app_mut().world_mut().unwrap();
        let inset_target = image(world, attachment_extent);
        let full_target = image(world, odd_extent);
        let pose = Transform {
            rotation: Quat::from_rotation_x(-0.2),
            ..Default::default()
        };
        world.spawn((
            HdrSettings::linear(),
            Camera {
                viewport: Some(inset),
                ..camera(inset_target, ORTHOGRAPHIC)
            },
            motion,
            pose,
        ));
        world.spawn((
            HdrSettings::linear(),
            camera(full_target, ORTHOGRAPHIC),
            motion,
            pose,
        ));
        let cube = world
            .spawn(cuboid(
                Vec3::splat(0.6),
                Vec3::new(-0.9, -0.4, -4.0),
                StandardMaterial::unlit(Color::rgb(1.0, 0.02, 0.01)),
            ))
            .id();
        world.spawn((
            Mesh3d::from_mesh(geometry::plane(Vec2::new(12.0, 12.0)).unwrap()),
            Transform::from_translation(Vec3::new(0.0, -1.1, -5.0)),
            StandardMaterial::unlit(Color::rgb(0.04, 0.1, 0.2)),
        ));
        let mut runner = builder.start().unwrap();
        let mut last = None;
        for i in 0..8 {
            change(&mut runner, |world| {
                world.get_mut::<Transform>(cube).unwrap().translation.x = -0.9 + 0.22 * (i as f32);
            });
            let output = frame(&mut runner);
            if i >= 4 {
                assert_steady(&output);
            }
            last = Some(output);
        }
        let output = last.unwrap();
        let inset_pixels = Pixels::read(&runner, &output, inset_target);
        let full_pixels = Pixels::read(&runner, &output, full_target);
        let mut max_diff = 0_u8;
        let mut red_pixels = 0_usize;
        for y in 0..odd_extent.height {
            for x in 0..odd_extent.width {
                let a = inset_pixels.at(inset.physical_x + x, inset.physical_y + y);
                let b = full_pixels.at(x, y);
                if b[0] > b[2].saturating_add(40) {
                    red_pixels += 1;
                }
                for (ca, cb) in a.into_iter().zip(b) {
                    max_diff = max_diff.max(ca.abs_diff(cb));
                }
            }
        }
        assert!(
            red_pixels > 40,
            "moving cube must be visible ({red_pixels})"
        );
        assert!(
            max_diff <= 2,
            "odd inset motion blur must match origin-(0,0) reference within dither tolerance (max_diff={max_diff})"
        );
    }
}
