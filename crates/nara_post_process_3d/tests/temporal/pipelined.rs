use crate::{PERSPECTIVE, camera, change, cuboid};
use nara_app::{App, FixedTime};
use nara_core::{Color, Quat, Vec3};
use nara_ecs::World;
use nara_post_process_3d::{InkCreaseSettings3d, PainterlySettings3d, SsrRuntimeStatus};
use nara_render_3d::{
    AmbientLight, DepthOfFieldSettings, DirectionalLight, FeatureDescriptor, MotionBlurSettings,
    Render3dPlugins, RenderFeature3d, RenderFeature3dAppExt, RenderFeature3dPrepare,
    RenderFeature3dStage, ShadowConfig3d, SsrSettings, StandardMaterial, TaaSettings,
    ViewBlackboard, ViewJitters3d,
};
use nara_render_core::{
    Extent2d, RenderFramePacket, RenderFrameTarget, ViewPipelineId,
    gpu::{ColorGradingSettings, FxaaSettings, GpuContext, GpuTelemetry, WgpuRenderError},
    graph::PassId,
};
use nara_render_host::{
    OffscreenRunner,
    RenderThreadingFallback::SyncBarrierRequested,
    RenderThreadingMode::{self, Pipelined, SingleThreaded},
    RenderThreadingStatus,
    pipelined::SyncRenderBarrier,
};
use nara_scene::spatial::Transform;
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};
use std::thread;

struct Probe {
    host: thread::ThreadId,
    extracted: bool,
    worker_draws: Arc<AtomicUsize>,
}

impl RenderFeature3d for Probe {
    fn descriptor(&self) -> FeatureDescriptor {
        FeatureDescriptor::new(RenderFeature3dStage::AfterOpaque)
    }

    fn extract_inspected(&mut self, world: &World, frames: &[&RenderFramePacket]) {
        assert_eq!(thread::current().id(), self.host);
        assert_eq!(world.resource::<ShadowConfig3d>().cascade_resolution, 256);
        assert_eq!(frames.len(), 1);
        self.extracted = true;
    }

    fn prepare(
        &mut self,
        _: &mut RenderFeature3dPrepare<'_, '_>,
        _: &mut ViewBlackboard<'_, '_>,
    ) -> Result<(), WgpuRenderError> {
        assert!(std::mem::take(&mut self.extracted));
        if thread::current().id() != self.host {
            assert_eq!(thread::current().name(), Some("nara-render-thread"));
            self.worker_draws.fetch_add(1, Ordering::Relaxed);
        }
        Ok(())
    }

    fn finish_target(&mut self, _: &RenderFramePacket, submitted: bool) {
        assert!(submitted);
        assert_eq!(thread::current().id(), self.host);
    }
}

fn render(gpu: GpuContext, mode: RenderThreadingMode) -> Vec<Vec<u8>> {
    let mut app = App::new();
    app.add_plugins(Render3dPlugins).unwrap();
    app.add_plugins((
        nara_post_process::PostProcessPlugin,
        nara_post_process_3d::PostProcess3dPlugin,
    ))
    .unwrap();
    let worker_draws = Arc::new(AtomicUsize::new(0));
    app.add_render_feature_3d(
        ViewPipelineId::RENDER_3D,
        Probe {
            host: thread::current().id(),
            extracted: false,
            worker_draws: worker_draws.clone(),
        },
    )
    .unwrap();
    let mut builder =
        OffscreenRunner::builder(gpu, app, Extent2d::new(96, 72).unwrap(), Default::default())
            .unwrap();
    let primary = builder.primary_image();
    let world = builder.app_mut().world_mut().unwrap();
    world.insert_resource(ShadowConfig3d {
        cascade_resolution: 256,
        shadow_distance: 24.0,
        ..Default::default()
    });
    world.spawn((
        DirectionalLight {
            shadows_enabled: true,
            intensity: 3.5,
            ..Default::default()
        },
        Transform {
            rotation: Quat::from_rotation_y(0.42) * Quat::from_rotation_x(-0.78),
            ..Default::default()
        },
    ));
    world.spawn(AmbientLight {
        intensity: 0.45,
        ..Default::default()
    });
    world.spawn((
        camera(primary, PERSPECTIVE),
        TaaSettings::default(),
        SsrSettings::default(),
        DepthOfFieldSettings::default(),
        MotionBlurSettings::default(),
        PainterlySettings3d::default(),
        InkCreaseSettings3d::default(),
        FxaaSettings::default(),
        ColorGradingSettings {
            exposure: 0.35,
            ..Default::default()
        },
    ));
    world.spawn(cuboid(
        Vec3::new(8., 0.2, 7.),
        Vec3::new(0., -0.8, -5.),
        StandardMaterial::matte(Color::WHITE, 0.8),
    ));
    world.init_resource::<nara_render_core::PresentedMeshes3d>();
    let mesh = world
        .spawn(cuboid(
            Vec3::splat(1.4),
            Vec3::new(0., 0., -4.),
            StandardMaterial::matte(Color::rgb(0.85, 0.15, 0.02), 0.4),
        ))
        .id();
    world
        .entity_mut(mesh)
        .insert(nara_render_data_3d::Pickable3d::Bounds);
    let mut runner = builder.start().unwrap();
    assert!(runner.renderer().passes().supports_pipelined_execution());
    runner.set_threading_mode(mode).unwrap();
    let mut samples = vec![];
    let mut target = RenderFrameTarget::Image(primary);
    let mut pending = false;
    for tick in 0..20 {
        if tick == 10 {
            let extent = Extent2d::new(112, 80).unwrap();
            runner.resize_primary(extent).unwrap();
            assert_eq!(runner.in_flight_depth(), 0);
            target = RenderFrameTarget::Image(
                nara_render_core::RenderImagePacket::new(primary.image(), extent).unwrap(),
            );
            pending = false;
        }
        change(&mut runner, |world| {
            world.get_mut::<Transform>(mesh).unwrap().translation.x = tick as f32 * 0.08 - 0.8;
            if tick == 15 {
                world.insert_resource(SyncRenderBarrier);
            }
        });
        let result = runner.step_pipelined(FixedTime::DEFAULT_TIMESTEP).unwrap();
        let barrier = matches!(tick, 10 | 15);
        let deferred = mode == Pipelined && !barrier;
        let status = if deferred {
            RenderThreadingStatus {
                requested: mode,
                effective: mode,
                pipelined_depth: 1,
                ..Default::default()
            }
        } else {
            RenderThreadingStatus::single_threaded(
                mode,
                (mode == Pipelined).then_some(SyncBarrierRequested),
            )
        };
        assert_eq!(runner.threading_status(), status);
        assert_eq!(runner.in_flight_depth(), u32::from(deferred));
        assert_eq!(result.is_some(), pending || !deferred);
        if let Some(output) = &result {
            assert_eq!(output.report.threading_status, status);
        }
        pending = deferred;
        if matches!(tick, 4 | 10 | 15 | 19) {
            let output = runner.flush_and_sync().unwrap().or(result).unwrap();
            pending = false;
            assert!(runner.flush_and_sync().unwrap().is_none());
            assert_eq!(output.report.threading_status, status);
            let passes = output.report.pass_ids(target);
            for name in [
                "3d.csm",
                "nara.3d.ssr",
                "nara.3d.taa",
                "nara.3d.motion_blur",
                "nara.3d.depth_of_field",
                "nara.3d.painterly",
                "nara.3d.ink_crease",
                "nara.color_grading",
                "nara.fxaa",
            ] {
                assert!(
                    passes.contains(&PassId(name)),
                    "missing {name} in {passes:?}"
                );
            }
            let world = runner.runtime().world();
            let packet = output.report.presented_packet(target).unwrap();
            let view = &packet.views()[0];
            let ray = nara_render_core::PresentedRay3d {
                view_layers: view.view_layers,
                window: nara_core::WindowId::PRIMARY,
                frame_index: packet.frame_index(),
                presentation: packet.presentation_stamp(),
                target: packet.logical_target(),
                camera: view.camera_entity,
                view: view.id,
                ray: nara_core::Ray3d::new(Vec3::ZERO, Vec3::NEG_Z).unwrap(),
                raster_position: nara_core::Vec2::ZERO,
                far_distance: None,
            };
            assert_eq!(
                world
                    .resource::<nara_render_core::PresentedMeshes3d>()
                    .with_view(ray, |draws, _| draws
                        .iter()
                        .any(|draw| draw.entity() == mesh)),
                Some(true)
            );
            assert!(world.resource::<ViewJitters3d>().get(view.id).is_some());
            assert!(world.resource::<SsrRuntimeStatus>().backend().is_some());
            assert_eq!(world.resource::<GpuTelemetry>().threading_status, status);
            let pixels = crate::Pixels {
                extent: target.extent(),
                rgba: runner.readback_primary(&output).unwrap(),
            };
            if mode == Pipelined && tick == 19 {
                pixels.capture("pipelined-3d");
            }
            let pixels = pixels.rgba;
            let (rgba, _) = pixels.as_chunks::<4>();
            assert!(rgba.iter().any(|p| p[0] > p[2].saturating_add(20)));
            samples.push(pixels);
        }
    }
    runner.finish().unwrap();
    assert_eq!(
        worker_draws.load(Ordering::Relaxed),
        if mode == Pipelined { 18 } else { 0 }
    );
    samples
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn pipelined_3d_shadows_and_camera_effects_match_serial_across_barriers() {
    let gpu = OffscreenRunner::request_gpu(None, None).unwrap();
    eprintln!("{:?}", gpu.adapter().get_info());
    let reference = render(gpu.clone(), SingleThreaded);
    let actual = render(gpu, Pipelined);
    assert_ne!(actual[2], actual[3]);
    for (a, b) in actual.iter().zip(reference) {
        assert_eq!(a.len(), b.len());
        assert!(a.iter().zip(b).all(|(a, b)| a.abs_diff(b) <= 1));
    }
}
