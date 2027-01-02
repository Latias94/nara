use std::{
    mem::offset_of,
    sync::{Arc, Mutex},
    time::Duration,
};

use nara_app::App;
use nara_asset::model::{
    Material3dAsset, Material3dDescriptor, MeshAsset, MeshAttributes, ShadingModel3d,
};
use nara_core::{Color, Vec2};
use nara_ecs::ChildOf;
use nara_render_core::{
    Extent2d, ExtractedViews, RenderFrame, RenderFrameBuilder, RenderFrameSourceGeneration,
    RenderImage2d, RenderImagePacket, RenderTarget, ViewLoadOp, ViewportRect,
    build_image_render_frame_packet,
    gpu::{
        GpuContext, RenderFrameOutput, RenderInput, RenderPass, RenderPassContext, Renderer,
        post_process::HdrSettings,
    },
    graph::PassId,
};
use nara_scene::{
    FloatingOrigin3d, FloatingOriginSettings3d, WorldOriginOffset3d,
    spatial::{OriginExempt, SpatialPlugin, Transform},
};

use super::*;
use crate::{
    gpu::readback::{capture_pixels, pass_with_vfx, read_image},
    vfx,
};
use nara_render_3d::{
    Camera, CameraProjection, Mesh3d, MsaaSamples, StandardMaterial, ViewBlackboard,
};

fn spawn_clock(elapsed: f64, delta: f32) -> GpuParticleSpawnClock {
    let mut clock = GpuParticleSpawnClock::default();
    clock.elapsed_seconds = elapsed;
    clock.delta_seconds = delta;
    clock
}

#[test]
fn discarded_particle_driver_releases_its_emitter_for_the_next_target() {
    let first = RenderTarget::PrimaryWindow;
    let second = RenderTarget::Image(RenderImage2d::allocate_handle().unwrap());
    let mut simulation = SimulationClock::default();
    let start = spawn_clock(10.0, 0.125);
    assert_eq!(simulation.stage(&start, 1, first, true, false), 0.125);
    assert_eq!(
        simulation.finish(Some(first), true, false),
        SimulationCommit::Step
    );
    let next = spawn_clock(10.375, 0.125);
    assert_eq!(simulation.stage(&next, 2, first, true, false), 0.375);
    assert_eq!(
        simulation.finish(Some(second), true, false),
        SimulationCommit::Noop
    );
    assert_eq!(simulation.stage(&next, 2, second, true, false), 0.0);
    assert_eq!(
        simulation.finish(Some(first), false, false),
        SimulationCommit::Noop
    );
    assert_eq!(simulation.stage(&next, 2, second, true, false), 0.375);
    assert_eq!(
        simulation.finish(Some(second), true, false),
        SimulationCommit::Step
    );
    assert_eq!(simulation.stage(&next, 2, first, true, false), 0.0);
}

#[test]
fn simulation_step_stays_accurate_across_long_uptimes_and_wind_wrap() {
    let target = RenderTarget::PrimaryWindow;
    for start in [0.0, 4096.0, 32768.0, 65536.0 - 30.0] {
        let mut simulation = SimulationClock::default();
        let mut total = 0.0;
        for frame in 1..=3600 {
            let clock = spawn_clock(start + f64::from(frame) / 60.0, 1.0 / 60.0);
            total += f64::from(simulation.stage(&clock, frame, target, true, false));
            assert_eq!(
                simulation.finish(Some(target), true, false),
                SimulationCommit::Step
            );
        }
        assert!((total - 60.0).abs() < 1e-4, "start={start}, total={total}");
    }
}

#[test]
fn paused_hidden_and_restarted_pools_only_advance_on_submission() {
    let target = RenderTarget::PrimaryWindow;
    let mut simulation = SimulationClock::default();
    let start = spawn_clock(1.0, 1.0);
    assert_eq!(simulation.stage(&start, 1, target, true, false), 0.25);
    assert_eq!(
        simulation.finish(Some(target), true, false),
        SimulationCommit::Step
    );
    assert_eq!(simulation.stage(&start, 2, target, false, false), 0.0);
    assert_eq!(
        simulation.stage(&spawn_clock(1.0, 0.0), 3, target, true, false),
        0.0
    );
    let resumed = spawn_clock(1.125, 0.125);
    assert_eq!(simulation.stage(&resumed, 4, target, true, false), 0.125);
    assert_eq!(
        simulation.finish(Some(target), true, false),
        SimulationCommit::Step
    );
    let hidden = spawn_clock(80.0, 0.125);
    assert_eq!(simulation.stage(&hidden, 5, target, true, false), 0.5);
    assert_eq!(
        simulation.finish(None, false, false),
        SimulationCommit::Noop
    );
    assert_eq!(simulation.stage(&hidden, 5, target, true, true), 0.125);
    assert_eq!(simulation.finish(None, false, true), SimulationCommit::Noop);
    assert_eq!(simulation.stage(&hidden, 5, target, true, false), 0.5);
    assert_eq!(
        simulation.finish(Some(target), true, false),
        SimulationCommit::Step
    );
    assert_eq!(
        simulation.finish(Some(target), true, true),
        SimulationCommit::ResetOnly
    );
    assert_eq!(simulation.stage(&resumed, 6, target, true, false), 0.125);
}

#[test]
fn gpu_particle_shader_and_storage_layouts_agree() {
    let module = naga::front::wgsl::parse_str(GPU_PARTICLES()).unwrap();
    let layout = |binding| {
        let (_, global) = module
            .global_variables
            .iter()
            .find(|(_, value)| (binding!=0 || matches!(&module.types[value.ty].inner,naga::TypeInner::Struct{span,..} if *span as usize==size_of::<Params>())) && value.binding == Some(naga::ResourceBinding { group: u32::from(binding==6), binding }))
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
        ("region", offset_of!(Params, region)),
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
        ("atmosphere", offset_of!(Params, atmosphere)),
        ("depth_axis", offset_of!(Params, depth_axis)),
        ("camera_high", offset_of!(Params, camera_high)),
        ("camera_low", offset_of!(Params, camera_low)),
        ("emitter_low", offset_of!(Params, emitter_low)),
        ("gust_origin", offset_of!(Params, gust_origin)),
        ("curl_origin", offset_of!(Params, curl_origin)),
        ("angular_min", offset_of!(Params, angular_min)),
        ("angular_max", offset_of!(Params, angular_max)),
        ("aerodynamics", offset_of!(Params, aerodynamics)),
        ("world_control", offset_of!(Params, world_control)),
        ("rest", offset_of!(Params, rest)),
        ("terrain_uv", offset_of!(Params, terrain_uv)),
        ("hydrology_uv", offset_of!(Params, hydrology_uv)),
        ("accumulation_uv", offset_of!(Params, accumulation_uv)),
        ("field_heights", offset_of!(Params, field_heights)),
        ("globals", offset_of!(Params, globals)),
        ("mesh_scale", offset_of!(Params, mesh_scale)),
        ("sun_direction", offset_of!(Params, sun_direction)),
        ("sun_radiance", offset_of!(Params, sun_radiance)),
        ("ambient", offset_of!(Params, ambient)),
        ("stream", offset_of!(Params, stream)),
        ("interaction", offset_of!(Params, interaction)),
        ("rules", offset_of!(Params, rules)),
        ("sdf_from_relative", offset_of!(Params, sdf_from_relative)),
        ("trail", offset_of!(Params, trail)),
        ("trail_counts", offset_of!(Params, trail_counts)),
        (
            "emitter_minus_anchor",
            offset_of!(Params, emitter_minus_anchor),
        ),
        ("atlas", offset_of!(Params, atlas)),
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
    let naga::TypeInner::Array { base, .. } = layout(1) else {
        panic!()
    };
    let naga::TypeInner::Struct { members, span } = &module.types[*base].inner else {
        panic!()
    };
    assert_eq!(*span, 112);
    assert_eq!(members[9].offset as usize, offset_of!(Particle, generation));
    assert_eq!(
        members[10].offset as usize,
        offset_of!(Particle, lineage_flags)
    );
    for binding in [17, 18] {
        let naga::TypeInner::Struct { members, .. } = layout(binding) else {
            panic!()
        };
        assert!(members.iter().map(|m| m.offset).eq([0, 4, 8, 12, 16]));
        assert!(matches!(
            module.types[members[4].ty].inner,
            naga::TypeInner::Array { stride: 64, .. }
        ));
    }
    let naga::TypeInner::Struct { members, span } = layout(3) else {
        panic!("GPU particle indirect state must be a struct");
    };
    assert_eq!(u64::from(*span), INDIRECT_BYTES);
    assert!(
        members
            .iter()
            .take(5)
            .map(|field| field.offset)
            .eq([0, 4, 8, 12, 16])
    );
    assert_eq!(
        u64::from(
            members
                .iter()
                .find(|member| member.name.as_deref() == Some("emitted"))
                .unwrap()
                .offset
        ),
        EMITTED_OFFSET
    );
}

struct BounceScene {
    app: App,
    wall: Entity,
    bounce: Entity,
    through: Entity,
    views: ExtractedViews,
    images: [RenderImagePacket; 2],
    generation: RenderFrameSourceGeneration,
}

impl BounceScene {
    fn new(samples: MsaaSamples, base: Vec3) -> Self {
        let mut app = App::new();
        app.add_plugin(SpatialPlugin).unwrap();
        vfx::install(&mut app).unwrap();
        let world = app.world_mut().unwrap();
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

                    ..Camera::pbr_3d().with_render_layers(RenderLayers::DEFAULT.with(1))
                },
                Transform::from_translation(base),
            ))
            .id();
        let auxiliary_camera = world
            .spawn((
                HdrSettings::linear(),
                Camera::pbr_3d(),
                Transform::from_translation(base),
            ))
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
        let wall = world
            .spawn((
                Mesh3d::from_mesh(wall),
                StandardMaterial::from_asset(wall_material),
                Transform::from_translation(base),
                RenderLayers::layer(1),
            ))
            .id();
        let settings = GpuParticleEmitter3d {
            max_particles: 16_384,
            spawn_rate: 0.0,
            initial_burst: 1,
            lifetime_range: nara_core::Vec2::splat(3.0),
            initial_velocity: -Vec3::Z * 3.0,
            velocity_spread: Vec3::ZERO,
            gravity: Vec3::ZERO,
            drag: 0.0,
            start_size: 0.45,
            end_size: 0.45,
            start_color: Color::rgb(1.0, 0.0, 0.0),
            end_color: Color::rgb(1.0, 0.0, 0.0),
            collision_camera: Some(camera),
            restitution: 1.0,
            soft_depth: 0.0,
            ..Default::default()
        };
        let bounce = world
            .spawn((
                settings,
                Transform::from_translation(base + Vec3::new(-0.5, 0.0, -1.0)),
            ))
            .id();
        let through = world
            .spawn((
                GpuParticleEmitter3d {
                    collision_camera: None,
                    start_color: Color::rgb(0.0, 1.0, 0.0),
                    end_color: Color::rgb(0.0, 1.0, 0.0),
                    ..settings
                },
                Transform::from_translation(base + Vec3::new(0.5, 0.0, -1.0)),
            ))
            .id();
        let extent = Extent2d::new(64, 64).unwrap();
        let viewport = ViewportRect::new(0, 0, 64, 64).unwrap();
        let image =
            RenderImagePacket::new(RenderImage2d::allocate_handle().unwrap(), extent).unwrap();
        let auxiliary_image =
            RenderImagePacket::new(RenderImage2d::allocate_handle().unwrap(), extent).unwrap();
        let main_view = ExtractedView {
            view_layers: world.get::<Camera>(camera).unwrap().render_layers.mask(),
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
            .view_mapping(Mat4::from_translation(base), viewport)
            .unwrap()
            .into(),
            order: 0,
            load: ViewLoadOp::Clear(Color::BLACK),
        };
        let mut views = ExtractedViews::default();
        views.push(main_view);
        views.push(ExtractedView {
            id: RenderViewId::try_acquire().unwrap(),
            camera_entity: auxiliary_camera,
            view_layers: RenderLayers::DEFAULT.mask(),
            target: RenderTarget::Image(auxiliary_image.image()),
            order: 1,
            ..main_view
        });
        let generation = RenderFrameSourceGeneration::try_acquire().unwrap();
        Self {
            app,
            wall,
            bounce,
            through,
            views,
            images: [image, auxiliary_image],
            generation,
        }
    }

    fn frame(&mut self, index: u64, observer_first: bool) -> RenderFrame {
        self.app
            .update_with_delta(Duration::from_millis(80))
            .unwrap();
        let world = self.app.world();
        let mut views = ExtractedViews::default();
        for view in self.views.as_slice() {
            let camera = world.get::<GlobalTransform>(view.camera_entity).unwrap();
            views.push(ExtractedView {
                mapping: CameraProjection::Orthographic {
                    zoom: 1.0,
                    height: 2.0,
                    near: 0.1,
                    far: 10.0,
                }
                .view_mapping(Mat4::from(camera.affine()), view.viewport)
                .unwrap()
                .into(),
                ..*view
            });
        }
        views.set_world_origin_offset(world.resource::<WorldOriginOffset3d>().accumulated_offset);
        self.views = views;
        let mut builder = RenderFrameBuilder::new(self.generation, index, &self.views);
        let order = if observer_first { [1, 0] } else { [0, 1] };
        for slot in order {
            builder.add_image(self.images[slot]);
        }
        builder.build().unwrap()
    }

    fn rebase_anchor(&mut self) -> Entity {
        let world = self.app.world_mut().unwrap();
        world
            .resource_mut::<FloatingOriginSettings3d>()
            .rebase_threshold = 0.0625;
        world.spawn(FloatingOrigin3d).id()
    }

    fn shift_origin(&mut self, anchor: Entity, shift: f32) {
        self.app
            .world_mut()
            .unwrap()
            .get_mut::<Transform>(anchor)
            .unwrap()
            .translation = Vec3::X * shift;
    }
}

fn particle_renderer(gpu: &GpuContext) -> Renderer {
    let mut renderer = Renderer::new(gpu.clone());
    renderer
        .passes_mut()
        .register_view_pass(nara_render_core::ViewPipelineId::RENDER_3D, pass_with_vfx())
        .unwrap();
    renderer
}

#[test]
#[ignore = "requires a native Vulkan adapter"]
fn gpu_particles_share_bounce_state_in_both_camera_orders() {
    let gpu = GpuContext::request(
        wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle_from_env()),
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
    println!(
        "GPU particle readback on {} ({:?})",
        adapter.name, adapter.backend
    );
    let far = Vec3::new(4_194_304.0, 0.0, 4_194_304.0);
    for (samples, base, observer_first) in [
        (MsaaSamples::Off, Vec3::ZERO, false),
        (MsaaSamples::X4, Vec3::ZERO, true),
        (MsaaSamples::Off, far, true),
    ] {
        let mut scene = BounceScene::new(samples, base);
        let mut renderer = particle_renderer(&gpu);
        let [image, auxiliary_image] = scene.images;
        let (bounce, through) = (scene.bounce, scene.through);
        for frame in 0..11 {
            if frame == 8 {
                scene
                    .app
                    .world_mut()
                    .unwrap()
                    .get_mut::<GpuParticleEmitter3d>(bounce)
                    .unwrap()
                    .max_particles *= 2;
            }
            if frame == 9 {
                scene
                    .app
                    .world_mut()
                    .unwrap()
                    .get_mut::<GpuParticlePlayback>(bounce)
                    .unwrap()
                    .burst(1);
            }
            if frame == 10 {
                let world = scene.app.world_mut().unwrap();
                world.despawn(bounce);
                world.despawn(through);
            }
            let batch = scene.frame(frame, observer_first);
            let output = renderer
                .render_frame(scene.app.world(), &batch, &[])
                .unwrap();
            let report = output.report;
            // Retire the frame's staging maps before measuring reuse on the next frame.
            gpu.device()
                .poll(wgpu::PollType::Wait {
                    submission_index: report.submission,
                    timeout: Some(Duration::from_secs(20)),
                })
                .unwrap();
            gpu.poll().unwrap();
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
            if matches!(frame, 0 | 7 | 8 | 9 | 10) {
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
                    matches!(frame, 0 | 7 | 9),
                    "bounce {samples:?} base {base:?} frame {frame} px={bounce_px:?} through={through_px:?}"
                );
                assert_eq!(
                    through_px[1] > 200,
                    frame == 0,
                    "through {samples:?} base {base:?} frame {frame} px={through_px:?} bounce={bounce_px:?}"
                );
                let (_, auxiliary) = output
                    .images
                    .iter()
                    .find(|(packet, _)| *packet == auxiliary_image)
                    .unwrap();
                let pixels = read_image(&gpu, auxiliary);
                assert_eq!(
                    pixels[32 * 64 + 16][0] > 200,
                    bounce_px[0] > 200,
                    "{samples:?} observer_first={observer_first} frame {frame}",
                );
            }
        }
    }
}

const REJECT_PARTICLES: PassId = PassId("test.reject_gpu_particles");

struct RejectCamera {
    camera: Entity,
    busy: bool,
}

impl RenderPass for RejectCamera {
    fn execute(&mut self, context: &mut RenderPassContext<'_>) -> Result<(), WgpuRenderError> {
        if context
            .active_view()
            .is_some_and(|view| view.camera_entity == self.camera)
        {
            return Err(if self.busy {
                WgpuRenderError::TargetsBusy
            } else {
                WgpuRenderError::InvalidTarget("test rejected particle submission")
            });
        }
        Ok(())
    }
}

fn red_particle_at(
    gpu: &GpuContext,
    output: &RenderFrameOutput,
    image: RenderImagePacket,
    x: usize,
) -> bool {
    let (_, output) = output
        .images
        .iter()
        .find(|(packet, _)| *packet == image)
        .unwrap();
    read_image(gpu, output)[32 * 64 + x][0] > 200
}

#[test]
#[ignore = "requires a native Vulkan adapter"]
fn exempt_gpu_births_survive_paused_rebases_and_aborted_multiview_submission() {
    let gpu = GpuContext::request(
        wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle_from_env()),
        None,
    )
    .unwrap();
    assert_eq!(
        gpu.adapter().get_info().backend,
        if cfg!(target_os = "macos") {
            wgpu::Backend::Metal
        } else {
            wgpu::Backend::Vulkan
        }
    );
    let mut scene = BounceScene::new(MsaaSamples::Off, Vec3::ZERO);
    let anchor = scene.rebase_anchor();
    let [primary, observer] = scene.images;
    let camera = scene.views.as_slice()[0].camera_entity;
    let observer_camera = scene.views.as_slice()[1].camera_entity;
    let world = scene.app.world_mut().unwrap();
    let relay = world.spawn(OriginExempt).id();
    world.entity_mut(camera).insert(ChildOf(relay));
    world.entity_mut(scene.bounce).insert(ChildOf(relay));
    world.despawn(scene.wall);
    world.despawn(scene.through);
    let mut settings = world.get_mut::<GpuParticleEmitter3d>(scene.bounce).unwrap();
    settings.initial_velocity = Vec3::ZERO;
    settings.collision_camera = None;
    settings.start_size = 0.125;
    settings.end_size = 0.125;

    let mut renderer = particle_renderer(&gpu);
    let initial = scene.frame(0, false);
    let output = renderer
        .render_frame(scene.app.world(), &initial, &[])
        .unwrap();
    for image in scene.images {
        assert!(red_particle_at(&gpu, &output, image, 16));
    }

    scene
        .app
        .world_mut()
        .unwrap()
        .get_mut::<GpuParticlePlayback>(scene.bounce)
        .unwrap()
        .pause();
    scene.shift_origin(anchor, 0.25);
    let retry = scene.frame(1, false);
    renderer
        .passes_mut()
        .register_view_overlay(
            ViewDimension::ThreeD,
            REJECT_PARTICLES,
            RejectCamera {
                camera: observer_camera,
                busy: false,
            },
        )
        .unwrap();
    assert!(matches!(
        renderer.render_frame(scene.app.world(), &retry, &[]),
        Err(WgpuRenderError::InvalidTarget(
            "test rejected particle submission"
        ))
    ));
    renderer
        .passes_mut()
        .remove_view_overlay(REJECT_PARTICLES)
        .unwrap();
    let output = renderer
        .render_frame(scene.app.world(), &retry, &[])
        .unwrap();
    assert!(red_particle_at(&gpu, &output, primary, 16));
    assert!(red_particle_at(&gpu, &output, observer, 24));

    scene.shift_origin(anchor, 0.375);
    scene.frame(2, false);
    scene.shift_origin(anchor, 0.125);
    let paused = scene.frame(3, true);
    let output = renderer
        .render_frame(scene.app.world(), &paused, &[])
        .unwrap();
    assert!(red_particle_at(&gpu, &output, primary, 16));
    assert!(red_particle_at(&gpu, &output, observer, 40));
    assert_eq!(
        scene
            .app
            .world()
            .resource::<WorldOriginOffset3d>()
            .generation,
        3
    );

    scene
        .app
        .world_mut()
        .unwrap()
        .entity_mut(scene.bounce)
        .remove::<ChildOf>();
    scene.shift_origin(anchor, 0.25);
    let changed = scene.frame(4, false);
    let output = renderer
        .render_frame(scene.app.world(), &changed, &[])
        .unwrap();
    assert!(red_particle_at(&gpu, &output, primary, 8));
    assert!(red_particle_at(&gpu, &output, observer, 40));

    let world = scene.app.world_mut().unwrap();
    world
        .get_mut::<Transform>(scene.bounce)
        .unwrap()
        .translation
        .x = -0.125;
    let mut playback = world.get_mut::<GpuParticlePlayback>(scene.bounce).unwrap();
    playback.play();
    playback.burst(1);
    let resumed = scene.frame(5, true);
    let output = renderer
        .render_frame(scene.app.world(), &resumed, &[])
        .unwrap();
    for (image, old, newborn) in [(primary, 8, 28), (observer, 40, 60)] {
        let (_, output) = output
            .images
            .iter()
            .find(|(packet, _)| *packet == image)
            .unwrap();
        let pixels = read_image(&gpu, output);
        assert!(pixels[32 * 64 + old][0] > 200, "old birth missing at {old}");
        assert!(
            pixels[32 * 64 + newborn][0] > 200,
            "new birth missing at {newborn}"
        );
        assert_eq!(pixels[32 * 64 + (old + newborn) / 2][0], 0);
        capture_pixels(
            &format!("gpu-particle-origin-pool-{old}"),
            MsaaSamples::Off,
            image.extent(),
            &pixels,
        );
    }
    renderer.check_errors().unwrap();
}

#[test]
#[ignore = "requires a native Vulkan adapter"]
fn gpu_particles_use_the_submitted_depth_camera_domain_across_rebase() {
    let gpu = GpuContext::request(
        wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle_from_env()),
        None,
    )
    .unwrap();
    assert_eq!(
        gpu.adapter().get_info().backend,
        if cfg!(target_os = "macos") {
            wgpu::Backend::Metal
        } else {
            wgpu::Backend::Vulkan
        }
    );
    for exempt_emitter in [false, true] {
        let mut scene = BounceScene::new(MsaaSamples::Off, Vec3::ZERO);
        let anchor = scene.rebase_anchor();
        let camera = scene.views.as_slice()[0].camera_entity;
        let observer_camera = scene.views.as_slice()[1].camera_entity;
        let world = scene.app.world_mut().unwrap();
        let relay = world.spawn((OriginExempt, nara_ecs::Disabled)).id();
        world.entity_mut(observer_camera).insert(ChildOf(relay));
        for entity in [camera, scene.wall] {
            if exempt_emitter {
                world.get_mut::<Transform>(entity).unwrap().translation.x = 1.5;
            } else {
                world.entity_mut(entity).insert(ChildOf(relay));
            }
        }
        for entity in [scene.bounce, scene.through] {
            if exempt_emitter {
                world.entity_mut(entity).insert(ChildOf(relay));
            } else {
                world.get_mut::<Transform>(entity).unwrap().translation.x += 1.5;
            }
            world
                .get_mut::<GpuParticleEmitter3d>(entity)
                .unwrap()
                .initial_velocity = -Vec3::Z * 15.0;
        }

        let mut renderer = particle_renderer(&gpu);
        let initial = scene.frame(0, false);
        renderer
            .render_frame(scene.app.world(), &initial, &[])
            .unwrap();
        scene.shift_origin(anchor, 1.5);
        let crossed = scene.frame(1, true);
        if !exempt_emitter {
            renderer
                .passes_mut()
                .register_view_overlay(
                    ViewDimension::ThreeD,
                    REJECT_PARTICLES,
                    RejectCamera {
                        camera,
                        busy: false,
                    },
                )
                .unwrap();
            assert!(matches!(
                renderer.render_frame(scene.app.world(), &crossed, &[]),
                Err(WgpuRenderError::InvalidTarget(
                    "test rejected particle submission"
                ))
            ));
            renderer
                .passes_mut()
                .remove_view_overlay(REJECT_PARTICLES)
                .unwrap();
        }
        let output = renderer
            .render_frame(scene.app.world(), &crossed, &[])
            .unwrap();
        for (image, expect_through) in [(scene.images[0], false), (scene.images[1], true)] {
            let (_, image_output) = output
                .images
                .iter()
                .find(|(packet, _)| *packet == image)
                .unwrap();
            let pixels = read_image(&gpu, image_output);
            assert!(
                pixels[32 * 64 + 16][0] > 200,
                "missing bounce, exempt emitter={exempt_emitter}"
            );
            assert_eq!(
                pixels[32 * 64 + 48][1] > 200,
                expect_through,
                "depth control, exempt emitter={exempt_emitter}"
            );
        }
        assert_eq!(
            scene
                .app
                .world()
                .resource::<WorldOriginOffset3d>()
                .generation,
            1
        );
        renderer.check_errors().unwrap();
    }
}

#[test]
#[ignore = "requires a native Vulkan adapter"]
fn paused_restart_retries_after_a_sibling_target_rejects_the_submission() {
    let gpu = GpuContext::request(
        wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle_from_env()),
        None,
    )
    .unwrap();
    let mut scene = BounceScene::new(MsaaSamples::Off, Vec3::ZERO);
    let mut renderer = particle_renderer(&gpu);
    let initial = scene.frame(0, false);
    let output = renderer
        .render_frame(scene.app.world(), &initial, &[])
        .unwrap();
    for image in scene.images {
        assert!(red_particle_at(&gpu, &output, image, 16));
    }
    let mut playback = scene
        .app
        .world_mut()
        .unwrap()
        .get_mut::<GpuParticlePlayback>(scene.bounce)
        .unwrap();
    playback.restart();
    playback.pause();
    let retry = scene.frame(1, false);
    renderer
        .passes_mut()
        .register_view_overlay(
            ViewDimension::ThreeD,
            REJECT_PARTICLES,
            RejectCamera {
                camera: scene.views.as_slice()[1].camera_entity,
                busy: false,
            },
        )
        .unwrap();
    assert!(matches!(
        renderer.render_frame(scene.app.world(), &retry, &[]),
        Err(WgpuRenderError::InvalidTarget(
            "test rejected particle submission"
        ))
    ));
    renderer
        .passes_mut()
        .remove_view_overlay(REJECT_PARTICLES)
        .unwrap();
    let output = renderer
        .render_frame(scene.app.world(), &retry, &[])
        .unwrap();
    for image in scene.images {
        assert!(!red_particle_at(&gpu, &output, image, 16));
    }
    scene
        .app
        .world_mut()
        .unwrap()
        .get_mut::<GpuParticlePlayback>(scene.bounce)
        .unwrap()
        .play();
    let resumed = scene.frame(2, false);
    let output = renderer
        .render_frame(scene.app.world(), &resumed, &[])
        .unwrap();
    for image in scene.images {
        assert!(red_particle_at(&gpu, &output, image, 16));
    }
}

fn vulkan_without_bc() -> GpuContext {
    use nara_render_core::gpu::GpuDeviceErrors;
    use std::{
        future::Future,
        pin::pin,
        sync::Mutex,
        task::{Context, Poll, Waker},
    };

    #[derive(Default)]
    struct Errors(Mutex<Option<String>>);

    impl GpuDeviceErrors for Errors {
        fn observe_error(&self, _: &mut u64) -> Option<String> {
            self.0.lock().unwrap().take()
        }

        fn on_device_lost(&self, _: &Arc<dyn Fn() + Send + Sync>) {}
    }

    fn ready<T>(request: impl Future<Output = T>) -> T {
        let Poll::Ready(value) = pin!(request).poll(&mut Context::from_waker(Waker::noop())) else {
            panic!("expected a synchronous native device request");
        };
        value
    }

    let mut descriptor = wgpu::InstanceDescriptor::new_without_display_handle_from_env();
    descriptor.backends = if cfg!(target_os = "macos") {
        wgpu::Backends::METAL
    } else {
        wgpu::Backends::VULKAN
    };
    let instance = wgpu::Instance::new(descriptor);
    let adapter = ready(instance.request_adapter(&Default::default())).unwrap();
    let (device, queue) = ready(adapter.request_device(&Default::default())).unwrap();
    let errors = Arc::new(Errors::default());
    let handler = Arc::clone(&errors);
    device.on_uncaptured_error(Arc::new(move |error| {
        *handler.0.lock().unwrap() = Some(error.to_string());
    }));
    GpuContext::from_shared(instance, adapter, device, queue, errors)
}

#[test]
#[ignore = "requires a native Vulkan adapter"]
fn gpu_particles_use_committed_collision_depth_while_the_producer_is_busy() {
    let gpu = vulkan_without_bc();
    let mut scene = BounceScene::new(MsaaSamples::Off, Vec3::ZERO);
    let mut renderer = particle_renderer(&gpu);
    let [primary, observer] = scene.images;
    let mut emitter = scene
        .app
        .world_mut()
        .unwrap()
        .get_mut::<GpuParticleEmitter3d>(scene.bounce)
        .unwrap();
    emitter.initial_velocity.x = 0.5;
    emitter.collision_friction = 0.0;
    let initial = scene.frame(0, false);
    let output = renderer
        .render_frame(scene.app.world(), &initial, &[])
        .unwrap();
    assert!(red_particle_at(&gpu, &output, observer, 16));
    assert!(!red_particle_at(&gpu, &output, observer, 25));
    renderer
        .passes_mut()
        .register_view_overlay(
            ViewDimension::ThreeD,
            REJECT_PARTICLES,
            RejectCamera {
                camera: scene.views.as_slice()[0].camera_entity,
                busy: true,
            },
        )
        .unwrap();
    // The rejected producer recordings see no wall. The observer still collides with the last
    // committed wall and owns the simulation step when the producer's encoder is dropped.
    scene
        .app
        .world_mut()
        .unwrap()
        .get_mut::<Transform>(scene.wall)
        .unwrap()
        .translation
        .x = 10.0;
    for index in 1..=6 {
        let frame = scene.frame(index, false);
        let output = renderer
            .render_frame(scene.app.world(), &frame, &[])
            .unwrap();
        assert_eq!(output.images.len(), 1);
        assert_eq!(output.images[0].0, observer);
        if index == 6 {
            assert!(red_particle_at(&gpu, &output, observer, 25));
        }
        drop(output);
        gpu.device()
            .poll(wgpu::PollType::wait_indefinitely())
            .unwrap();
        renderer.poll_gpu().unwrap();
    }
    renderer
        .passes_mut()
        .remove_view_overlay(REJECT_PARTICLES)
        .unwrap();
    scene
        .app
        .world_mut()
        .unwrap()
        .get_mut::<Transform>(scene.wall)
        .unwrap()
        .translation
        .x = 0.0;
    let recovered = scene.frame(7, false);
    let output = renderer
        .render_frame(scene.app.world(), &recovered, &[])
        .unwrap();
    for image in [primary, observer] {
        assert!(red_particle_at(&gpu, &output, image, 25));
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
    assert_eq!(
        gpu.adapter().get_info().backend,
        if cfg!(target_os = "macos") {
            wgpu::Backend::Metal
        } else {
            wgpu::Backend::Vulkan
        }
    );
    let mut app = App::new();
    app.add_plugin(SpatialPlugin).unwrap();
    vfx::install(&mut app).unwrap();
    let world = app.world_mut().unwrap();
    world.resource_mut::<FloatingOriginSettings3d>().enabled = false;
    let base = Vec3::new(4_194_304.0, 0.0, 4_194_304.0);
    let samples = MsaaSamples::Off;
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

                ..Camera::pbr_3d()
            },
            Transform::from_translation(base),
        ))
        .id();
    let anchor = world
        .spawn((FloatingOrigin3d, Transform::from_translation(base * 2.0)))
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
        Mesh3d::from_mesh(Arc::new(wall)),
        StandardMaterial::from_asset(Arc::new(wall_material)),
        Transform::from_translation(base),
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
        Transform::from_translation(base + Vec3::new(0.0, 0.25, -1.0)),
    ));
    world.spawn((
        GpuParticleEmitter3d {
            max_particles: 8,
            spawn_rate: 0.0,
            initial_burst: 1,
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
        Transform::from_translation(base + Vec3::new(0.0, -0.25, -1.0)),
    ));

    let mut renderer = Renderer::new(gpu.clone());
    renderer
        .passes_mut()
        .register_view_pass(nara_render_core::ViewPipelineId::RENDER_3D, pass_with_vfx())
        .unwrap();
    let extent = Extent2d::new(64, 64).unwrap();
    let viewport = ViewportRect::from_extent(extent).unwrap();
    let image = RenderImagePacket::new(RenderImage2d::allocate_handle().unwrap(), extent).unwrap();
    let generation = RenderFrameSourceGeneration::try_acquire().unwrap();
    let view_id = RenderViewId::try_acquire().unwrap();
    let projection = CameraProjection::Orthographic {
        zoom: 1.0,
        height: 2.0,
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
                .get_mut::<Transform>(anchor)
                .unwrap()
                .translation = -base;
        }
        app.update_with_delta(Duration::from_micros(15_625))
            .unwrap();
        let world = app.world();
        let position = world.get::<GlobalTransform>(camera).unwrap().translation();
        let mut views = ExtractedViews::default();
        views.push(ExtractedView {
            view_layers: nara_render_core::RenderLayerMask::DEFAULT,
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
        drop(output);
        gpu.device()
            .poll(wgpu::PollType::wait_indefinitely())
            .unwrap();
        renderer.poll_gpu().unwrap();
    }
    renderer.check_errors().unwrap();
}

#[test]
fn checked_trail_storage_and_four_commit_states() {
    let limits = wgpu::Limits {
        max_storage_buffer_binding_size: 128,
        ..Default::default()
    };
    let mut trail = crate::GpuParticleTrail3d {
        max_trails: 2,
        samples_per_trail: 4,
        ..Default::default()
    };
    assert_eq!(TrailSize::checked(trail, 2, &limits).unwrap().bytes, 128);
    trail.samples_per_trail += 1;
    assert!(TrailSize::checked(trail, 2, &limits).is_err());
    trail.samples_per_trail = u32::MAX;
    trail.max_trails = u32::MAX;
    assert!(TrailSize::checked(trail, u32::MAX, &limits).is_err());
    let mut clock = SimulationClock::default();
    let owner = RenderTarget::PrimaryWindow;
    assert_eq!(
        clock.finish(Some(owner), true, false),
        SimulationCommit::Noop
    );
    assert_eq!(
        clock.finish(Some(owner), true, true),
        SimulationCommit::ResetOnly
    );
    clock.stage(&spawn_clock(0.1, 0.1), 1, owner, true, true);
    assert_eq!(
        clock.finish(Some(owner), true, true),
        SimulationCommit::ResetAndStep
    );
    clock.stage(&spawn_clock(0.2, 0.1), 2, owner, true, false);
    assert_eq!(
        clock.finish(Some(owner), true, false),
        SimulationCommit::Step
    );
}
#[test]
#[ignore = "requires a native Vulkan adapter"]
fn particle_prewarm_uses_one_physical_pipeline_per_cold_dispatch() {
    use nara_render_3d::{
        EffectPsoContext3d, EffectPsoPassKind as Pass, EffectPsoRecipeKey3d, EffectPsoView3d,
        PsoPrewarmOutcome as Outcome, RenderEffects3d,
    };
    let gpu = vulkan_without_bc();
    let device = gpu.device();
    let scene = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
        label: None,
        entries: &nara_render_3d::scene_lighting_layout_entries(),
    });
    let mut context = EffectPsoContext3d {
        per_sample_shading: false,
        device,
        scene_lighting_layout: Some(&scene),
        pipeline_cache: None,
        allow_dispatch: false,
    };
    let view = EffectPsoView3d {
        color_format: wgpu::TextureFormat::Rgba16Float,
        depth_format: Some(wgpu::TextureFormat::Depth32Float),
        sample_count: 1,
    };
    let mut particles = GpuParticles::default();
    assert_ne!(particles.pso_shader_fingerprint(), [0; 32]);
    for (pass, count) in [
        (Pass::Compute, COMPUTE.len() as u64),
        (Pass::AfterTransparent, 16),
        (Pass::ReactiveMask, 4),
    ] {
        for variant in 0..count {
            let recipe = EffectPsoRecipeKey3d {
                owner: OWNER,
                pass,
                view,
                variant,
            };
            context.allow_dispatch = false;
            assert!(matches!(
                particles.prewarm_pso(&context, &recipe),
                Outcome::Pending
            ));
            context.allow_dispatch = true;
            assert!(matches!(
                particles.prewarm_pso(&context, &recipe),
                Outcome::Resident { cache_hit: false }
            ));
            context.allow_dispatch = false;
            assert!(matches!(
                particles.prewarm_pso(&context, &recipe),
                Outcome::Resident { cache_hit: true }
            ));
        }
    }
    let state = particles.device.gpu.as_ref().unwrap();
    assert_eq!(state.draws.len(), 20);
    assert!(state.emitters.is_empty() && state.events.is_empty());
    assert_eq!(particles.capture, 0);
    let mut effects = crate::gpu::Effects::default();
    context.allow_dispatch = true;
    assert!(matches!(
        effects.decals.prewarm(
            &context,
            EffectPsoView3d {
                sample_count: 4,
                ..view
            }
        ),
        Outcome::Unsupported
    ));
    for (pass, variant) in [
        (Pass::ProjectedDecal, 0),
        (Pass::SortedTransparency, 0),
        (Pass::SortedTransparency, 8),
        (Pass::SortedTransparency, 12),
        (Pass::SortedTransparency, 24),
        (Pass::ReactiveMask, 0),
        (Pass::ReactiveMask, 4),
    ] {
        let recipe = EffectPsoRecipeKey3d {
            owner: crate::gpu::OWNER,
            pass,
            view,
            variant,
        };
        assert!(matches!(
            effects.prewarm_pso(&context, &recipe),
            Outcome::Resident { cache_hit: false }
        ));
        assert!(matches!(
            effects.prewarm_pso(&context, &recipe),
            Outcome::Resident { cache_hit: true }
        ));
    }
    gpu.poll().unwrap();
}
#[test]
#[ignore = "requires a native Vulkan adapter"]
fn event_only_birth_after_death_and_bounded_ribbon() {
    let gpu = vulkan_without_bc();
    let mut renderer = particle_renderer(&gpu);
    let mut scene = BounceScene::new(MsaaSamples::Off, Vec3::ZERO);
    let id = scene.bounce;
    let w = scene.app.world_mut().unwrap();
    w.despawn(scene.through);
    let mut e = w.get_mut::<GpuParticleEmitter3d>(id).unwrap();
    e.max_particles = 4;
    e.initial_velocity = Vec3::X * 2.;
    e.lifetime_range = Vec2::splat(0.2);
    e.start_size = 0.12;
    e.end_size = 0.12;
    e.collision_camera = None;
    w.entity_mut(id).insert((
        crate::ParticleInteractions3d {
            sub_emitters: vec![crate::SubEmitterRule3d {
                trigger: crate::SubEmitterTrigger3d::OnDeath,
                emitter: 0,
                spawn_count: 2,
                cooldown: 0.,
            }],
            ..Default::default()
        },
        crate::GpuParticleTrail3d {
            max_trails: 4,
            samples_per_trail: 4,
            width: 0.1,
            ..Default::default()
        },
        crate::VfxLighting3d {
            lit: false,
            reactive: true,
        },
    ));
    for frame in 0..6 {
        let batch = scene.frame(frame, false);
        let out = renderer
            .render_frame(scene.app.world(), &batch, &[])
            .unwrap();
        let image = &out
            .images
            .iter()
            .find(|p| p.0 == scene.images[0])
            .unwrap()
            .1;
        let pixels = read_image(&gpu, image);
        let red = pixels.iter().filter(|p| p[0] > 100).count();
        assert_eq!(red > 0, frame != 3, "frame {frame}: {red}");
        if frame == 2 {
            assert!(pixels[32 * 64 + 19][0] > 50);
            capture_pixels(
                "ribbon",
                MsaaSamples::Off,
                scene.images[0].extent(),
                &pixels,
            );
        }
    }
}

#[test]
#[ignore = "requires a native Vulkan adapter"]
fn lit_particles_use_scene_ambient_and_write_an_opt_in_reactive_mask() {
    for msaa in [MsaaSamples::Off, MsaaSamples::X4] {
        verify_lighting_and_mask(msaa);
    }
}

fn verify_lighting_and_mask(msaa: MsaaSamples) {
    use nara_render_core::gpu::{GraphPass, PostProcessPass, PostProcessStage};
    struct Probe(wgpu::Buffer);
    impl PostProcessPass for Probe {
        fn required_view_transients(&self) -> &[&'static str] {
            &[nara_render_3d::Render3dShared::REACTIVE_MASK_LABEL]
        }
        fn record(
            &mut self,
            context: &mut RenderPassContext<'_>,
            graph: GraphPass<'_>,
        ) -> Result<(), WgpuRenderError> {
            let texture = graph.read(1)?.texture.unwrap();
            assert_eq!(texture.format(), wgpu::TextureFormat::R8Unorm);
            assert_eq!(texture.sample_count(), 1);
            context.encoder.copy_texture_to_buffer(
                wgpu::TexelCopyTextureInfo {
                    origin: wgpu::Origin3d { x: 0, y: 32, z: 0 },
                    ..texture.as_image_copy()
                },
                wgpu::TexelCopyBufferInfo {
                    buffer: &self.0,
                    layout: Default::default(),
                },
                wgpu::Extent3d {
                    width: 64,
                    height: 1,
                    depth_or_array_layers: 1,
                },
            );
            Ok(())
        }
    }
    let gpu = vulkan_without_bc();
    let mut scene = BounceScene::new(msaa, Vec3::ZERO);
    let mut renderer = particle_renderer(&gpu);
    let w = scene.app.world_mut().unwrap();
    w.entity_mut(scene.bounce).insert(crate::VfxLighting3d {
        lit: true,
        reactive: true,
    });
    let light = w
        .spawn(nara_render_3d::AmbientLight {
            intensity: 0.,
            ..Default::default()
        })
        .id();
    let mut samples = vec![];
    for (index, intensity) in [0.0, 1.0].into_iter().enumerate() {
        scene
            .app
            .world_mut()
            .unwrap()
            .get_mut::<nara_render_3d::AmbientLight>(light)
            .unwrap()
            .intensity = intensity;
        let frame = scene.frame(index as u64, false);
        let out = renderer
            .render_frame(scene.app.world(), &frame, &[])
            .unwrap();
        let image = &out
            .images
            .iter()
            .find(|i| i.0 == scene.images[0])
            .unwrap()
            .1;
        let pixels = read_image(&gpu, image);
        samples.push(pixels[32 * 64 + 16][0]);
        capture_pixels(
            if index == 0 {
                "ambient-off"
            } else {
                "ambient-on"
            },
            msaa,
            scene.images[0].extent(),
            &pixels,
        );
    }
    assert!(samples[1] > samples[0].saturating_add(60), "{samples:?}");
    let buffer = gpu.device().create_buffer(&wgpu::BufferDescriptor {
        label: Some("particle reactive mask"),
        size: 64,
        usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
        mapped_at_creation: false,
    });
    renderer
        .passes_mut()
        .register_post_process(
            PassId("test.vfx.mask"),
            PostProcessStage::BeforeToneMapping,
            Probe(buffer.clone()),
        )
        .unwrap();
    let world = scene.app.world_mut().unwrap();
    world.spawn((
        crate::Billboard3d {
            size: Vec2::splat(0.2),
            ..Default::default()
        },
        Transform::from_translation(Vec3::new(0., 0., -1.)),
        crate::VfxLighting3d {
            lit: true,
            reactive: true,
        },
    ));
    let frame = scene.frame(2, false);
    renderer
        .render_frame(scene.app.world(), &frame, &[])
        .unwrap();
    let slice = buffer.slice(..);
    slice.map_async(wgpu::MapMode::Read, |result| result.unwrap());
    gpu.device()
        .poll(wgpu::PollType::wait_indefinitely())
        .unwrap();
    let mask = slice.get_mapped_range().unwrap();
    assert!(mask[16] > 200, "{mask:?}");
    assert!(mask[32] > 200, "CPU billboard missing from mask: {mask:?}");
    assert_eq!(mask[48], 0);
}

#[test]
#[ignore = "requires a native Vulkan adapter"]
fn analytical_and_scaled_sdf_planes_bounce_particles_without_depth() {
    let gpu = vulkan_without_bc();
    let mut reference = None;
    for (sdf, base) in [
        (true, Vec3::ZERO),
        (false, Vec3::ZERO),
        (false, Vec3::new(100_000.0, 250.25, -100_000.0)),
        (false, Vec3::new(1_000_000.0, 0.0, 1_000_000.0)),
    ] {
        let mut scene = BounceScene::new(MsaaSamples::Off, base);
        let mut renderer = particle_renderer(&gpu);
        let w = scene.app.world_mut().unwrap();
        w.get_mut::<GpuParticleEmitter3d>(scene.bounce)
            .unwrap()
            .collision_camera = None;
        if sdf {
            // Voxel center distances -3/8, -1/8, 1/8, 3/8. Z = -1.5 is the zero plane.
            let samples = [0xb600u16, 0xb000, 0x3000, 0x3600]
                .into_iter()
                .flat_map(|v| [v; 16])
                .collect::<Vec<_>>();
            w.insert_resource(StaticSdfVolume3d {
                dimensions: [4; 3],
                samples: samples.into(),
                world_to_uv: Mat4::from_translation(Vec3::new(0.5, 0.5, 1.25))
                    * Mat4::from_scale(Vec3::new(0.25, 0.125, 0.5)),
            });
        } else {
            w.spawn(crate::ParticleInteractions3d {
                colliders: vec![crate::ParticleCollider3d::Plane {
                    normal: Vec3::Z,
                    distance: base.z - 1.5,
                }],
                attractors: vec![crate::ParticleAttractor3d::Point {
                    position: base - Vec3::Z,
                    radius: 2.0,
                    strength: 2.0,
                }],
                ..Default::default()
            });
        }
        for index in 0..=5 {
            let frame = scene.frame(index, false);
            let out = renderer
                .render_frame(scene.app.world(), &frame, &[])
                .unwrap();
            if index == 5 {
                let image = &out
                    .images
                    .iter()
                    .find(|i| i.0 == scene.images[0])
                    .unwrap()
                    .1;
                let pixels = read_image(&gpu, image);
                assert!(pixels[32 * 64 + 16][0] > 100, "sdf={sdf}");
                if !sdf {
                    // The two emitters share the plane and accelerate toward each other.
                    assert!(pixels[32 * 64 + 24][0] > 100 && pixels[32 * 64 + 39][1] > 100);
                    let expected = reference.get_or_insert_with(|| pixels.clone());
                    for (i, (a, b)) in pixels.iter().zip(expected.iter()).enumerate() {
                        assert!(
                            a.iter().zip(b).all(|(x, y)| x.abs_diff(*y) <= 1),
                            "pixel {i} at {base:?}: {a:?} vs {b:?}"
                        );
                    }
                }
                capture_pixels(
                    if sdf { "sdf-plane" } else { "analytical-plane" },
                    MsaaSamples::Off,
                    scene.images[0].extent(),
                    &pixels,
                );
            }
            drop(out);
            gpu.device()
                .poll(wgpu::PollType::wait_indefinitely())
                .unwrap();
            renderer.poll_gpu().unwrap();
        }
    }
}

#[test]
#[ignore = "requires a native Vulkan adapter"]
fn collision_edge_queues_one_birth_in_a_different_emitter_on_the_next_step() {
    let gpu = vulkan_without_bc();
    let mut renderer = particle_renderer(&gpu);
    let mut scene = BounceScene::new(MsaaSamples::Off, Vec3::ZERO);
    let w = scene.app.world_mut().unwrap();
    // A stopped first sibling must not retire the shared double-buffered queue.
    let first = w.spawn(GpuParticleEmitter3d::default()).id();
    w.get_mut::<GpuParticlePlayback>(first).unwrap().stop();
    let family = |index| crate::effect::Family {
        owner: scene.bounce,
        stream: first,
        index,
        seed: 42,
        cone: None,
        analytical: true,
        depth: false,
        radius: 0.,
        ribbon_only: false,
        budgets: nara_asset::vfx::VfxEffectBudgets3d::default(),
    };
    w.entity_mut(scene.bounce).insert((
        family(1),
        crate::ParticleInteractions3d {
            colliders: vec![crate::ParticleCollider3d::Plane {
                normal: Vec3::Z,
                distance: -1.3,
            }],
            sub_emitters: vec![crate::SubEmitterRule3d {
                trigger: crate::SubEmitterTrigger3d::OnCollision,
                emitter: 2,
                spawn_count: 1,
                cooldown: 1.,
            }],
            ..Default::default()
        },
    ));
    w.entity_mut(first).insert(family(0));
    w.entity_mut(scene.through).insert(family(2));
    for id in [scene.bounce, scene.through] {
        let mut settings = w.get_mut::<GpuParticleEmitter3d>(id).unwrap();
        settings.max_particles = 8;
        settings.collision_camera = None;
        settings.start_size = 0.12;
        settings.end_size = 0.12;
        if id == scene.through {
            settings.initial_burst = 0;
            settings.initial_velocity = Vec3::X * 3.;
        }
    }
    for index in 0..=5 {
        let frame = scene.frame(index, index % 2 == 1);
        let out = renderer
            .render_frame(scene.app.world(), &frame, &[])
            .unwrap();
        let image = &out
            .images
            .iter()
            .find(|i| i.0 == scene.images[0])
            .unwrap()
            .1;
        let pixels = read_image(&gpu, image);
        let green: Vec<_> = pixels[32 * 64..33 * 64]
            .iter()
            .enumerate()
            .filter_map(|(x, p)| (p[1] > 100).then_some(x))
            .collect();
        if index <= 2 {
            assert!(green.is_empty());
        }
        if index >= 4 {
            let center = 16. + (index - 3) as f32 * 0.08 * 3. * 32.;
            assert!(
                !green.is_empty() && green.iter().all(|&x| (x as f32 - center).abs() < 3.),
                "frame {index}: {green:?}"
            );
        }
        if index == 5 {
            capture_pixels(
                "collision-birth",
                MsaaSamples::Off,
                scene.images[0].extent(),
                &pixels,
            );
        }
    }
}

#[test]
fn cpu_and_gpu_lighting_are_isolated_between_views_of_one_target() {
    use nara_render_3d::RenderEffects3d;
    let mut scene = BounceScene::new(MsaaSamples::Off, Vec3::ZERO);
    let mut views = ExtractedViews::default();
    let lit = scene.views.as_slice()[0];
    let unlit = ExtractedView {
        target: lit.target,
        ..scene.views.as_slice()[1]
    };
    views.push(lit);
    views.push(unlit);
    scene.views = views;
    let w = scene.app.world_mut().unwrap();
    let lighting = crate::VfxLighting3d {
        lit: true,
        reactive: false,
    };
    w.entity_mut(scene.bounce)
        .insert((RenderLayers::layer(1), lighting));
    w.spawn((
        crate::Billboard3d::default(),
        Transform::from_translation(-Vec3::Z),
        RenderLayers::layer(1),
        lighting,
    ));
    w.spawn((
        crate::Billboard3d::default(),
        Transform::from_translation(-Vec3::Z),
    ));
    let batch = scene.frame(1, false);
    let frames: Vec<_> = batch.packets().iter().collect();
    let w = scene.app.world();
    let mut cpu = crate::gpu::Effects::default();
    let mut gpu = GpuParticles::default();
    gpu.inspect_demand(w, &frames);
    for view in [unlit, lit] {
        assert!(gpu.is_active_for_view(&view));
        assert_eq!(gpu.needs_scene_lighting_for_view(&view), view.id == lit.id);
        assert_eq!(
            cpu.inspect_lighting_demand_for_view(w, &view),
            view.id == lit.id
        );
    }
    gpu.extract_inspected(w, &frames);
    cpu.begin_frame(1, &frames);
    cpu.extract(
        w,
        lit.target,
        RenderLayers::DEFAULT.with(1),
        &|_, _, _| true,
        &mut std::iter::empty(),
    );
    assert!(cpu.needs_scene_lighting());
    assert!(cpu.needs_scene_lighting_for_target(lit.target));
    for view in [lit, unlit] {
        assert!(cpu.has_transparency(&nara_render_3d::ViewVisibility::capture(w, &view)));
        assert_eq!(gpu.needs_scene_lighting_for_view(&view), view.id == lit.id);
        assert_eq!(cpu.needs_scene_lighting_for_view(&view), view.id == lit.id);
    }
    // A camera sharing the lit layer can still miss its captured billboard.
    let away = ExtractedView {
        mapping: CameraProjection::Orthographic {
            zoom: 1.,
            height: 2.,
            near: 0.1,
            far: 10.,
        }
        .view_mapping(Mat4::from_translation(Vec3::X * 20.), lit.viewport)
        .unwrap()
        .into(),
        ..lit
    };
    assert!(!cpu.inspect_lighting_demand_for_view(w, &away));
    assert!(!cpu.needs_scene_lighting_for_view(&away));
}

#[test]
fn activity_and_lighting_share_finite_view_eligibility() {
    let mut scene = BounceScene::new(MsaaSamples::Off, Vec3::ZERO);
    let mut gpu = GpuParticles::default();

    assert!(
        !gpu.descriptor()
            .flags
            .contains(nara_render_3d::FeatureFlags::SCENE_LIGHTING)
    );
    let w = scene.app.world_mut().unwrap();
    w.entity_mut(scene.bounce).insert(RenderLayers::layer(1));
    for step in 0..5 {
        let w = scene.app.world_mut().unwrap();
        match step {
            1 => {
                w.entity_mut(scene.bounce).insert(crate::VfxLighting3d {
                    lit: true,
                    reactive: false,
                });
            }
            2 => {
                w.get_mut::<GpuParticlePlayback>(scene.bounce)
                    .unwrap()
                    .stop();
            }
            3 => {
                w.get_mut::<GpuParticlePlayback>(scene.bounce)
                    .unwrap()
                    .play();
                w.get_mut::<GpuParticleEmitter3d>(scene.bounce)
                    .unwrap()
                    .max_particles = 0;
            }
            4 => {
                w.get_mut::<GpuParticleEmitter3d>(scene.bounce)
                    .unwrap()
                    .max_particles = 2;
            }
            _ => {}
        }
        let batch = scene.frame(step, false);
        let frames: Vec<_> = batch.packets().iter().collect();
        if step == 4 {
            scene
                .app
                .world_mut()
                .unwrap()
                .entity_mut(scene.bounce)
                .insert(GlobalTransform::from_affine(
                    nara_core::Affine3A::from_translation(Vec3::splat(f32::NAN)),
                ));
        }
        let w = scene.app.world();

        gpu.inspect_demand(w, &frames);
        for (i, view) in scene.views.as_slice().iter().enumerate() {
            assert_eq!(gpu.needs_scene_lighting_for_view(view), step == 1 && i == 0);
        }
        let inspected = gpu.demand.clone();
        gpu.extract_inspected(w, &frames);
        assert_eq!(gpu.demand, inspected);
        assert_eq!(inspected.iter().any(|(e, ..)| *e == scene.bounce), step < 2);
        for (i, view) in scene.views.as_slice().iter().enumerate() {
            assert!(gpu.is_active_for_view(view)); // The unlit sibling remains visible.
            assert_eq!(gpu.needs_scene_lighting_for_view(view), step == 1 && i == 0);
        }
    }
}

#[test]
#[ignore = "requires a native Vulkan adapter"]
fn gpu_particles_surviving_slot_keeps_history_until_settled_trail_expires() {
    let gpu = vulkan_without_bc();
    let step_trails = trail_probe(&gpu, VfxBlendMode::Additive, 2, 2, 8);
    let mut rows = [Particle::zeroed(); 2];
    for (step, expected) in [0, 2, 2, 0, 0].into_iter().enumerate() {
        for (slot, row) in rows.iter_mut().enumerate() {
            row.generation = 1;
            row.velocity_life[3] = if slot == 0 && step >= 2 { 0. } else { 1. };
            let age = step.min(2) as f32 * 0.1;
            row.offset_age = [age, 0., 0., age];
            if step >= 3 {
                // Once expired, even a zero minimum distance must not emit stationary segments.
                row.rest_timer = if step == 3 { 0.6 } else { 0.65 };
            }
        }
        assert_eq!(step_trails(&rows).len(), expected, "step {step}");
    }
}

fn trail_probe(
    gpu: &GpuContext,
    blend: VfxBlendMode,
    capacity: u32,
    slots: u32,
    max_segments: u32,
) -> impl Fn(&[Particle]) -> Vec<[u32; 4]> + '_ {
    let device = gpu.device();
    let mut state = DeviceParticles::new(
        device,
        None,
        RenderMemoryBudget::default().resolved_vfx_gpu_budget_bytes(),
    );
    let size = TrailSize::checked(
        crate::GpuParticleTrail3d {
            max_trails: slots,
            samples_per_trail: 4,
            ..Default::default()
        },
        capacity,
        &device.limits(),
    )
    .unwrap();
    for &i in trails::stages(blend) {
        state.ensure_compute(i, gpu.into()).unwrap();
    }
    let buffer = |size, usage| {
        device.create_buffer(&wgpu::BufferDescriptor {
            label: None,
            size,
            usage,
            mapped_at_creation: false,
        })
    };
    use wgpu::BufferUsages as U;
    let storage = U::STORAGE | U::COPY_DST | U::COPY_SRC;
    let uniform = buffer(size_of::<Params>() as u64, U::UNIFORM | U::COPY_DST);
    let ranks = buffer(u64::from(capacity + size.groups) * 4, storage);
    let particles = buffer(PARTICLE_STRIDE * u64::from(capacity), storage);
    let headers = buffer(32 * u64::from(slots), storage);
    let points = buffer(size.bytes, storage);
    let segments = buffer(16 * u64::from(max_segments), storage);
    let args = buffer(16, storage);
    let readback = buffer(16 + segments.size(), U::COPY_DST | U::MAP_READ);
    let group = device.create_bind_group(&wgpu::BindGroupDescriptor {
        label: None,
        layout: state.trail_layout.as_ref().unwrap(),
        entries: &[
            (0, &uniform),
            (4, &ranks),
            (6, &particles),
            (23, &headers),
            (24, &points),
            (25, &segments),
            (26, &args),
        ]
        .map(|(binding, b)| wgpu::BindGroupEntry {
            binding,
            resource: b.as_entire_binding(),
        }),
    });
    let mut params = Params::zeroed();
    params.counts[0] = capacity;
    params.stream[0] = 1;
    params.trail_counts = [slots, 4, size.groups, 0];
    params.trail = [0.5, 0.1, 0., 0.];
    gpu.queue()
        .write_buffer(&uniform, 0, bytemuck::bytes_of(&params));
    move |rows| {
        gpu.queue()
            .write_buffer(&particles, 0, bytemuck::cast_slice(rows));
        let mut encoder = device.create_command_encoder(&Default::default());
        {
            let mut pass = encoder.begin_compute_pass(&Default::default());
            pass.set_bind_group(0, &group, &[]);
            for (i, groups) in size.dispatches(blend) {
                pass.set_pipeline(state.compute[i].as_ref().unwrap());
                pass.dispatch_workgroups(groups, 1, 1);
            }
        }
        encoder.copy_buffer_to_buffer(&args, 0, &readback, 0, Some(16));
        encoder.copy_buffer_to_buffer(&segments, 0, &readback, 16, segments.size());
        gpu.queue().submit([encoder.finish()]);
        let slice = readback.slice(..);
        slice.map_async(wgpu::MapMode::Read, |result| result.unwrap());
        device.poll(wgpu::PollType::wait_indefinitely()).unwrap();
        gpu.poll().unwrap();
        let result = {
            let mapped = slice.get_mapped_range().unwrap();
            let records: &[[u32; 4]] = bytemuck::cast_slice(&mapped);
            let [vertices, count, first, base] = records[0];
            assert_eq!([vertices, first, base], [6, 0, 0]);
            assert!(count <= max_segments);
            records[1..1 + count as usize].to_vec()
        };
        readback.unmap();
        result
    }
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn gpu_particles_ribbon_segments_preserve_slot_order_and_clamp_indirect_count() {
    let gpu = vulkan_without_bc();
    // After five writes the four-point rings wrap to head 1. Faster aging slots
    // lose their second segment exactly at the lifetime boundary. Slot 64 restarts.
    let mut expected = Vec::new();
    for slot in 0..129 {
        if slot % 5 == 0 || slot == 64 {
            continue;
        }
        let offsets: &[u32] = if slot % 2 == 0 { &[0, 3, 2] } else { &[0] };
        expected.extend(offsets.iter().map(|offset| [1, slot, 1, slot * 4 + offset]));
    }
    for blend in [VfxBlendMode::Alpha, VfxBlendMode::Additive] {
        for limit in [129 * 4, expected.len() as u32 - 1] {
            let step_trails = trail_probe(&gpu, blend, 256, 129, limit);
            let mut rows = [Particle::zeroed(); 129];
            for step in 0..10 {
                let t = step.min(4) as f32 * 0.125;
                for (slot, row) in rows.iter_mut().enumerate() {
                    row.generation = if slot == 64 && step >= 4 { 2 } else { 1 };
                    row.velocity_life[3] = if slot % 5 == 0 { 0. } else { 2. };
                    row.offset_age = [t, 0., 0., if slot % 2 == 0 { t } else { t * 2. }];
                }
                let actual = step_trails(&rows);
                if step < 4 {
                    continue;
                }
                let count = expected.len().min(limit as usize);
                assert_eq!(actual.len(), count);
                if blend == VfxBlendMode::Alpha {
                    assert_eq!(actual, &expected[..count]);
                } else {
                    let unique: std::collections::HashSet<_> = actual.iter().collect();
                    assert_eq!(unique.len(), count);
                    assert!(actual.iter().all(|segment| expected.contains(segment)));
                }
            }
        }
    }
}

#[test]
#[ignore = "requires a native Vulkan adapter"]
fn gpu_particles_cpu_lit_billboards_respect_area_sidedness_size_and_fog() {
    use nara_render_3d::{AmbientLight, AreaLight3d, Fog3d, FogMode3d};
    let gpu = vulkan_without_bc();
    let mut renderer = particle_renderer(&gpu);
    let mut scene = BounceScene::new(MsaaSamples::Off, Vec3::ZERO);
    let w = scene.app.world_mut().unwrap();
    for e in [scene.wall, scene.bounce, scene.through] {
        w.despawn(e);
    }
    w.spawn(AmbientLight {
        intensity: 0.,
        ..Default::default()
    });
    let light = w
        .spawn((
            AreaLight3d {
                width: 0.3,
                height: 0.3,
                ..Default::default()
            },
            Transform::default()
                .with_rotation(nara_core::Quat::from_rotation_y(std::f32::consts::PI)),
        ))
        .id();
    // The second target has no lit receiver. Switch packet order each frame.
    w.spawn((
        crate::Billboard3d {
            size: Vec2::splat(0.12),
            ..Default::default()
        },
        Transform::from_xyz(0., 0., -1.),
    ));
    for (x, blend) in [(-0.25, VfxBlendMode::Alpha), (0.25, VfxBlendMode::Additive)] {
        w.spawn((
            crate::Billboard3d {
                size: Vec2::splat(0.35),
                ..Default::default()
            },
            crate::VfxLighting3d {
                lit: true,
                reactive: false,
            },
            RenderLayers::layer(1),
            crate::VfxBlend3d(blend),
            Transform::from_xyz(x, 0., -1.),
        ));
    }
    let mut samples = vec![];
    for step in 0..4 {
        let w = scene.app.world_mut().unwrap();
        match step {
            1 => w.get_mut::<AreaLight3d>(light).unwrap().two_sided = true,
            2 => w.get_mut::<AreaLight3d>(light).unwrap().width = 2.,
            3 => {
                w.entity_mut(scene.views.as_slice()[0].camera_entity)
                    .insert(Fog3d {
                        mode: FogMode3d::Linear {
                            start: 0.,
                            end: 0.5,
                        },
                        color: Color::rgb(0., 0., 1.),
                        ..Default::default()
                    });
            }
            _ => {}
        }
        let batch = scene.frame(step, step % 2 == 0);
        let output = renderer
            .render_frame(scene.app.world(), &batch, &[])
            .unwrap();
        let pixels = read_image(
            &gpu,
            &output
                .images
                .iter()
                .find(|v| v.0 == scene.images[0])
                .unwrap()
                .1,
        );
        let other = read_image(
            &gpu,
            &output
                .images
                .iter()
                .find(|v| v.0 == scene.images[1])
                .unwrap()
                .1,
        );
        assert_eq!(other[32 * 64 + 24][0], 0);
        assert!(other[32 * 64 + 32][0] > 200);
        samples.push([pixels[32 * 64 + 24], pixels[32 * 64 + 40]]);
        if step == 3 {
            capture_pixels(
                "cpu-lit-fog",
                MsaaSamples::Off,
                scene.images[0].extent(),
                &pixels,
            );
        }
    }
    assert!(
        samples[0][0][0] < samples[1][0][0] && samples[1][0][0] < samples[2][0][0],
        "{samples:?}"
    );
    assert!(
        samples[3][0][2] > 200 && samples[3][0][0] < 5,
        "{samples:?}"
    );
    assert!(samples[3][1][2] < 5 && samples[3][1][0] < 5, "{samples:?}");
}

#[test]
fn collision_cooldown_retains_sub_millisecond_precision() {
    let mut w = World::new();
    let e = w
        .spawn(crate::ParticleInteractions3d {
            sub_emitters: vec![crate::SubEmitterRule3d {
                emitter: 1,
                trigger: crate::SubEmitterTrigger3d::OnCollision,
                spawn_count: 1,
                cooldown: 0.10025,
            }],
            ..Default::default()
        })
        .id();
    let deadline = f32::from_bits(Options::capture(w.entity(e)).rules[0][3]);
    assert_eq!(deadline, 0.10025);
    assert!(12. / 120. < deadline && 13. / 120. > deadline);
}

const PARTICLE_MATH_PROBE: &str = r#"
    @group(0) @binding(30) var<storage,read_write> probe: vec4f;
    @compute @workgroup_size(1) fn check_particle_math() {
        // 90-degree yaw orthonormal world-to-view basis with nonzero lateral/vertical offsets.
        let normal=mat3x3f(vec3f(0.,0.,1.),vec3f(0.,1.,0.),vec3f(-1.,0.,0.));
        var age=0.;
        for(var i=0;i<12;i++) { age+=1./120.; }
        probe=vec4f(vfx_fog_depth(normal,vec3f(-5.,2.,3.)),
            f32(collision_ready(0u,age,0.10025)),
            f32(collision_ready(0u,age+1./120.,0.10025)),
            f32(collision_ready(256u,age+1./120.,0.10025)));
    }
"#;

#[test]
#[ignore = "requires a native Vulkan adapter"]
fn gpu_particles_lit_fog_uses_projection_depth_and_cooldown_waits_for_deadline() {
    use wgpu::BufferUsages as U;
    let gpu = vulkan_without_bc();
    let device = gpu.device();
    // Exercise the functions linked into the actual particle module.
    let source = GPU_PARTICLES().to_owned() + PARTICLE_MATH_PROBE;
    let module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
        label: None,
        source: wgpu::ShaderSource::Wgsl(source.into()),
    });
    let pipeline = device.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
        label: None,
        layout: None,
        module: &module,
        entry_point: Some("check_particle_math"),
        compilation_options: Default::default(),
        cache: None,
    });
    let buffer = |usage| {
        device.create_buffer(&wgpu::BufferDescriptor {
            label: None,
            size: 16,
            usage,
            mapped_at_creation: false,
        })
    };
    let out = buffer(U::STORAGE | U::COPY_SRC);
    let read = buffer(U::MAP_READ | U::COPY_DST);
    let group = device.create_bind_group(&wgpu::BindGroupDescriptor {
        label: None,
        layout: &pipeline.get_bind_group_layout(0),
        entries: &[wgpu::BindGroupEntry {
            binding: 30,
            resource: out.as_entire_binding(),
        }],
    });
    let mut encoder = device.create_command_encoder(&Default::default());
    {
        let mut pass = encoder.begin_compute_pass(&Default::default());
        pass.set_pipeline(&pipeline);
        pass.set_bind_group(0, &group, &[]);
        pass.dispatch_workgroups(1, 1, 1);
    }
    encoder.copy_buffer_to_buffer(&out, 0, &read, 0, Some(16));
    gpu.queue().submit([encoder.finish()]);
    let slice = read.slice(..);
    slice.map_async(wgpu::MapMode::Read, |result| result.unwrap());
    device.poll(wgpu::PollType::wait_indefinitely()).unwrap();
    gpu.check_signal(&mut 0).unwrap();
    let values: [f32; 4] = bytemuck::pod_read_unaligned(&slice.get_mapped_range().unwrap());
    assert_eq!(values, [5., 0., 1., 0.]);
}

#[test]
fn gpu_particle_shader_lowers_to_msl_with_hardware_depth_visibility() {
    use naga::back::msl;

    let source = GPU_PARTICLES();
    let compact: String = source.split_whitespace().collect();
    assert!(!compact.contains("input.position.z<opaque"));
    assert!(compact.contains("input.position.z>=opaque"));
    assert!(!compact.contains("@builtin(sample_index)"));
    assert!(!compact.contains("select(0u,ranks[index],group<groups)"));
    let with_probe = format!("{source}{PARTICLE_MATH_PROBE}");
    for wgsl in [source, with_probe.as_str()] {
        let module = naga::front::wgsl::parse_str(wgsl).unwrap();
        let info = naga::valid::Validator::new(
            naga::valid::ValidationFlags::all(),
            naga::valid::Capabilities::default(),
        )
        .validate(&module)
        .unwrap();
        let mut options = msl::Options {
            lang_version: (3, 0),
            fake_missing_bindings: false,
            ..Default::default()
        };
        // Each entry point has its own Metal resource slots, including runtime array lengths.
        for (index, entry) in module.entry_points.iter().enumerate() {
            let usage = info.get_entry_point(index);
            let mut slots = msl::EntryPointResources::default();
            let (mut buffers, mut textures, mut samplers) = (0.., 0.., 0..);
            for (handle, global) in module.global_variables.iter() {
                let Some(binding) = global.binding else {
                    continue;
                };
                if usage[handle].is_empty() {
                    continue;
                }
                let mut target = msl::BindTarget::default();
                match module.types[global.ty].inner {
                    naga::TypeInner::Image { .. } => target.texture = textures.next(),
                    naga::TypeInner::Sampler { .. } => {
                        target.sampler = samplers.next().map(msl::BindSamplerTarget::Resource)
                    }
                    _ => target.buffer = buffers.next(),
                }
                target.mutable = usage[handle].contains(naga::valid::GlobalUse::WRITE);
                assert!(slots.resources.insert(binding, target).is_none());
            }
            slots.sizes_buffer = buffers.next();
            options
                .per_entry_point_map
                .insert(entry.name.clone(), slots);
        }
        let (_, translated) =
            msl::write_string(&module, &info, &options, &Default::default()).unwrap();
        assert_eq!(
            translated.entry_point_names.len(),
            module.entry_points.len()
        );
        for (entry, result) in module.entry_points.iter().zip(translated.entry_point_names) {
            result.unwrap_or_else(|error| panic!("{}: {error}", entry.name));
        }
    }
}

#[test]
fn trail_scan_dispatches_cover_partial_groups_and_reuse_emitter_ranks() {
    use crate::shader::builtin::*;
    let lanes = GPU_PARTICLES_CS_RANK_DEAD_WORKGROUP_SIZE;
    assert_eq!(GPU_PARTICLES_CS_TRAIL_RANK_WORKGROUP_SIZE, lanes);
    assert_eq!(GPU_PARTICLES_CS_TRAIL_SCATTER_WORKGROUP_SIZE, lanes);
    assert_eq!(GPU_PARTICLES_CS_TRAIL_UPDATE_WORKGROUP_SIZE, lanes);
    assert_eq!(GPU_PARTICLES_CS_TRAIL_COMPACT_WORKGROUP_SIZE, lanes);
    assert_eq!(GPU_PARTICLES_CS_TRAIL_PREFIX_WORKGROUP_SIZE, [256, 1, 1]);
    assert_eq!(GPU_PARTICLES_CS_PREFIX_DEAD_WORKGROUP_SIZE, [256, 1, 1]);
    assert_eq!(GPU_PARTICLES_CS_PREFIX_ALIVE_WORKGROUP_SIZE, [256, 1, 1]);
    assert_eq!(GPU_PARTICLES_CS_EXPAND_EVENTS_WORKGROUP_SIZE, [256, 1, 1]);
    let max = crate::MAX_GPU_PARTICLES_PER_EMITTER;
    for (count, capacity) in [(1, 1), (64, 64), (65, 129), (129, max), (max, max)] {
        let trail = crate::GpuParticleTrail3d {
            max_trails: count,
            samples_per_trail: 4,
            ..Default::default()
        };
        let size = TrailSize::checked(trail, capacity, &wgpu::Limits::default()).unwrap();
        let groups = count.div_ceil(lanes[0]);
        assert_eq!(size.groups, groups);
        assert_eq!(size.bytes, u64::from(count) * 4 * 16);
        assert!(size.groups <= capacity.div_ceil(lanes[0]));
        let passes = |blend| {
            size.dispatches(blend)
                .map(|(i, n)| (COMPUTE[i], n))
                .collect::<Vec<_>>()
        };
        assert_eq!(
            passes(VfxBlendMode::Alpha),
            [
                ("cs_trail_rank", groups),
                ("cs_trail_prefix", 1),
                ("cs_trail_scatter", groups)
            ]
        );
        assert_eq!(
            passes(VfxBlendMode::Additive),
            [("cs_trail_update", groups), ("cs_trail_compact", groups)]
        );
        let limited = wgpu::Limits {
            max_compute_workgroups_per_dimension: groups - 1,
            ..Default::default()
        };
        assert!(TrailSize::checked(trail, capacity, &limited).is_err());
    }
}

fn particle_frame_pixels(
    gpu: &GpuContext,
    renderer: &mut Renderer,
    scene: &mut BounceScene,
    frame: u64,
) -> Vec<[u8; 4]> {
    let batch = scene.frame(frame, false);
    let output = renderer
        .render_frame(scene.app.world(), &batch, &[])
        .unwrap();
    let (_, main) = output
        .images
        .iter()
        .find(|(image, _)| *image == scene.images[0])
        .unwrap();
    let pixels = read_image(gpu, main);
    gpu.poll().unwrap();
    renderer.check_errors().unwrap();
    if frame >= 3 {
        assert_eq!(output.report.work.created_buffer_calls, 0, "frame {frame}");
        assert_eq!(output.report.work.created_texture_calls, 0, "frame {frame}");
    }
    pixels
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn gpu_particles_msaa_edge_preserves_unoccluded_samples_with_soft_depth() {
    let gpu = vulkan_without_bc();
    let mut renderer = particle_renderer(&gpu);
    let mut scene = BounceScene::new(MsaaSamples::X4, Vec3::ZERO);
    let world = scene.app.world_mut().unwrap();
    world.despawn(scene.through);
    // The wall ends at x = 16.5 px, 1/32 unit in front of the billboard's solid center.
    // Its resolved depth would suppress almost all the surviving light if used for fading.
    world.get_mut::<Transform>(scene.wall).unwrap().translation = Vec3::new(-1.484375, 0., 1.03125);
    let mut emitter = world.get_mut::<GpuParticleEmitter3d>(scene.bounce).unwrap();
    emitter.collision_camera = None;
    emitter.initial_velocity = Vec3::ZERO;
    emitter.soft_depth = 1.;
    for frame in 0..6 {
        let pixels = particle_frame_pixels(&gpu, &mut renderer, &mut scene, frame);
        for y in 30..34 {
            let [hidden, edge, visible] = [15, 16, 17].map(|x| pixels[y * 64 + x][0]);
            assert!(
                hidden < 5 && visible > 245,
                "frame {frame}: {hidden}, {visible}"
            );
            // Two out of four samples survive, encoded as sRGB after linear resolve.
            assert!(
                (170..=205).contains(&edge),
                "frame {frame}, row {y}: {edge}"
            );
        }
        if frame == 5 {
            capture_pixels(
                "gpu-particle-edge",
                MsaaSamples::X4,
                scene.images[0].extent(),
                &pixels,
            );
        }
    }
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn gpu_particles_overlapping_ribbons_replay_bit_exactly_without_steady_allocations() {
    let gpu = vulkan_without_bc();
    for blend in [VfxBlendMode::Alpha, VfxBlendMode::Additive] {
        let mut renderer = particle_renderer(&gpu);
        let mut scene = BounceScene::new(MsaaSamples::Off, Vec3::ZERO);
        let world = scene.app.world_mut().unwrap();
        world.despawn(scene.through);
        let mut emitter = world.get_mut::<GpuParticleEmitter3d>(scene.bounce).unwrap();
        emitter.max_particles = 129;
        emitter.initial_burst = 64;
        emitter.initial_velocity = Vec3::X * 2.;
        emitter.collision_camera = None;
        emitter.blend = blend;
        emitter.lifetime_range = Vec2::splat(0.4);
        emitter.start_size = 0.;
        emitter.end_size = 0.;
        emitter.start_color = Color::rgba(1., 0., 0., 0.1);
        emitter.end_color = Color::rgba(0., 0., 1., 0.1);
        world
            .entity_mut(scene.bounce)
            .insert(crate::GpuParticleTrail3d {
                max_trails: 129,
                samples_per_trail: 4,
                lifetime: 1.,
                width: 0.2,
                ..Default::default()
            });
        let mut reference = None;
        for frame in 0..16 {
            // Repeat the simulation, including compaction. The second burst is younger
            // and redder, and must blend on top of the first workgroup's bluer trails.
            let mut playback = scene
                .app
                .world_mut()
                .unwrap()
                .get_mut::<GpuParticlePlayback>(scene.bounce)
                .unwrap();
            match frame % 4 {
                0 if frame > 0 => playback.restart(),
                1 => playback.burst(65),
                _ => {}
            }
            let pixels = particle_frame_pixels(&gpu, &mut renderer, &mut scene, frame);
            if frame % 4 != 3 {
                continue;
            }
            let [red, _, blue, _] = pixels[32 * 64 + 19];
            assert!(
                red > 100 && blue > 100,
                "{blend:?} frame {frame}: {red}, {blue}"
            );
            if blend == VfxBlendMode::Alpha {
                assert!(red > blue, "frame {frame}: {red}, {blue}");
                if let Some(previous) = &reference {
                    assert!(&pixels == previous, "alpha replay changed on frame {frame}");
                } else {
                    reference = Some(pixels);
                }
            }
        }
    }
}

#[test]
fn shared_trail_admission_counts_dual_buffers_and_resize_peak() {
    let full = TrailSize::checked(
        crate::GpuParticleTrail3d {
            max_trails: 64,
            samples_per_trail: 16,
            ..Default::default()
        },
        64,
        &wgpu::Limits::default(),
    )
    .unwrap();
    let bytes = full.resident_bytes().unwrap();
    assert_eq!(bytes, 2 * 64 * 16 * 16 + 32 * 64 + 16);
    let base = EmitterGpu::storage_bytes(64).unwrap();
    let budget = GpuByteBudget::new(2 * base + bytes + bytes / 2);
    let previous = budget.reserve(base + bytes).unwrap();
    let other = budget.reserve(base).unwrap();
    let lower = full.fit(budget.limit() - budget.used()).unwrap();
    assert!(lower.count < full.count);
    let reduced = budget.reserve(lower.resident_bytes().unwrap()).unwrap();
    assert!(budget.reserve(bytes).is_none());
    assert_eq!(
        full.admit(Some(lower), budget.limit() - budget.used()),
        Some(lower)
    );
    drop(previous);
    assert!(budget.reserve(bytes).is_some());
    assert_eq!(
        full.admit(Some(lower), budget.limit() - budget.used()),
        Some(full)
    );
    drop((other, reduced));
    assert_eq!(budget.used(), 0);
}

#[test]
#[ignore = "requires a native Vulkan adapter"]
fn gpu_particles_alpha_camera_flip_and_dynamic_residency() {
    let gpu = vulkan_without_bc();
    let mut scene = BounceScene::new(MsaaSamples::Off, Vec3::ZERO);
    let mut renderer = particle_renderer(&gpu);
    let camera = scene.views.as_slice()[0].camera_entity;
    let w = scene.app.world_mut().unwrap();
    w.despawn(scene.wall);
    for (e, z, color) in [
        (scene.bounce, -1., Color::rgba(1., 0., 0., 0.6)),
        (scene.through, -2., Color::rgba(0., 0., 1., 0.6)),
    ] {
        w.entity_mut(e).insert(Transform::from_xyz(0., 0., z));
        let mut emitter = w.get_mut::<GpuParticleEmitter3d>(e).unwrap();
        emitter.blend = VfxBlendMode::Alpha;
        emitter.initial_velocity = Vec3::ZERO;
        emitter.collision_camera = None;
        emitter.start_color = color;
        emitter.end_color = color;
        emitter.max_particles = 1;
    }
    for index in 0..=1 {
        if index == 1 {
            scene.app.world_mut().unwrap().entity_mut(camera).insert(
                Transform::from_xyz(0., 0., -3.)
                    .with_rotation(nara_core::Quat::from_rotation_y(std::f32::consts::PI)),
            );
        }
        let pixels = particle_frame_pixels(&gpu, &mut renderer, &mut scene, index);
        let [red, _, blue, _] = pixels[32 * 64 + 32];
        assert!(red > 0 && blue > 0);
        assert_eq!(red > blue, index == 0, "{red} {blue}");
        if let Some(dir) = std::env::var_os("NARA_TEST_READBACK_DIR") {
            nara_render_host::write_rgba8_png(
                std::path::PathBuf::from(dir).join(format!("alpha-{index}.png")),
                64,
                64,
                bytemuck::cast_slice(&pixels),
            )
            .unwrap();
        }
    }
    for i in 2..=4 {
        let w = scene.app.world_mut().unwrap();
        if i == 2 {
            w.entity_mut(scene.bounce)
                .insert(crate::GpuParticleTrail3d {
                    max_trails: 1,
                    samples_per_trail: 4,
                    ..Default::default()
                });
        }
        if i < 4 {
            w.insert_resource(StaticSdfVolume3d {
                dimensions: [4; 3],
                samples: vec![i as u16; 64].into(),
                world_to_uv: Mat4::IDENTITY,
            });
        }
        let packet = scene.frame(i, false);
        let out = renderer
            .render_frame(scene.app.world(), &packet, &[])
            .unwrap();
        {
            let work = out
                .report
                .resource_work()
                .expect("GPU resource metering is enabled");
            assert!(work.issued_buffer_write_calls > 0);
            if i == 2 {
                assert!(work.pass_allocation_bytes >= 176);
            }
            assert_eq!(work.issued_texture_write_calls, u64::from(i < 4));
        }
        drop(out);
        gpu.device()
            .poll(wgpu::PollType::wait_indefinitely())
            .unwrap();
        renderer.poll_gpu().unwrap();
    }
    let w = scene.app.world_mut().unwrap();
    let id = scene.bounce;
    w.entity_mut(id).insert(InheritedVisibility::HIDDEN);
    assert_eq!(pool_policy(w, id, 120), Some(true));
    assert_eq!(pool_policy(w, id, 121), None);
    w.entity_mut(id).remove::<crate::GpuParticleTrail3d>();
    assert_eq!(pool_policy(w, id, 1), Some(false));
    w.get_mut::<GpuParticleEmitter3d>(id).unwrap().max_particles = 0;
    assert_eq!(pool_policy(w, id, 1), None);
}

#[test]
fn first_event_queue_aborts_but_published_shared_stream_survives() {
    let first = RenderTarget::PrimaryWindow;
    let other = RenderTarget::Image(RenderImage2d::allocate_handle().unwrap());
    let fresh = || {
        let buffers = std::array::from_fn(|_| {
            PoolBuffer(ResidentBuffer::new(LABEL, wgpu::BufferUsages::STORAGE).unwrap())
        });
        EventQueue::unpublished(buffers, 4, first)
    };
    let mut queue = fresh();
    assert!(queue.settle_target(other, false));
    assert!(!queue.settle_target(first, false));
    assert!(!fresh().finish_submission(false));
    let mut published = fresh();
    assert!(published.settle_target(first, true));
    assert!(published.finish_submission(true));
    published.generation = 17;
    let mut replacement = fresh();
    replacement.previous = Some(Box::new(published));
    assert!(replacement.settle_target(other, false));
    assert!(replacement.previous.is_some());
    assert!(replacement.settle_target(first, false));
    assert_eq!(replacement.generation, 17);
    assert!(replacement.previous.is_none());
    assert!(replacement.resizable_by(other));
    let mut shared = fresh();
    shared.owner = Some(first);
    shared.stepped = true;
    shared.stepped_targets.push(first);
    assert!(shared.settle_target(first, true));
    // Parity and step advance once at submission finish, not on an individual target settle.
    assert_eq!(shared.step, 0);
    assert_eq!(shared.parity, 0);
    assert!(shared.finish_submission(true));
    assert_eq!(shared.step, 1);
    assert_eq!(shared.parity, 1);
    shared.owner = Some(other);
    shared.stepped = true;
    shared.stepped_targets.push(other);
    assert!(shared.settle_target(first, false));
    assert_eq!(shared.owner, Some(other));
    assert!(shared.settle_target(other, false));
    assert!(shared.finish_submission(false));
    assert_eq!(shared.step, 1);
    assert_eq!(shared.parity, 1);
}

#[test]
fn live_particle_budget_trims_hidden_pools_before_visible_allocations() {
    use nara_render_core::gpu::RenderBudgetPreset::*;
    let mut world = World::new();
    let mut particles = GpuParticles::default();
    let mut hidden: Vec<_> = (0..9)
        .map(|age| {
            let entity = world.spawn_empty().id();
            HiddenPool {
                entity,
                stream: entity,
                age,
                bytes: 4 << 20,
                events: 0,
            }
        })
        .collect();
    for (preset, total, slots) in [
        (Desktop, 256, 8),
        (BalancedUma, 96, 4),
        (CompactTbdr, 32, 1),
    ] {
        world.insert_resource(RenderMemoryBudget::for_preset(preset));
        particles.extract(&world, &[]);
        assert_eq!(particles.gpu_limit, total << 20);
        let mut streams = Default::default();
        retain_hidden(
            &mut hidden,
            &mut streams,
            &RenderMemoryBudget::effective(&world),
            36 << 20,
            |_| {},
        );
        assert_eq!(streams.len(), slots);
        hidden.retain(|pool| streams.contains(&pool.stream));
    }
    let mut budget = RenderMemoryBudget::effective(&world);
    budget.vfx_hidden_pool_budget_bytes = Some(8 << 20);
    budget.vfx_gpu_budget_bytes = Some(4 << 20);
    world.insert_resource(budget);
    particles.extract(&world, &[]);
    assert_eq!(particles.gpu_limit, 4 << 20);
    use nara_core::MemoryPressureLevel::*;
    for (pressure, gpu, hidden) in [(Elevated, 2, 4), (Critical, 1, 0), (Nominal, 4, 8)] {
        world.insert_resource(nara_render_core::gpu::RenderMemoryPressure(pressure));
        particles.extract(&world, &[]);
        assert_eq!(particles.gpu_limit, gpu << 20);
        assert_eq!(
            nara_render_core::gpu::RenderMemoryPressure::budget(&world)
                .resolved_vfx_hidden_pool_budget_bytes(),
            hidden << 20
        );
    }
    // One hidden pool fits in isolation, but visible allocations occupy half the cap.
    let mut evicted = Vec::new();
    retain_hidden(
        &mut hidden,
        &mut Default::default(),
        &budget,
        6 << 20,
        |id| evicted.push(id),
    );
    assert_eq!(evicted, [hidden[0].entity]);
    budget.vfx_gpu_budget_bytes = Some(3 << 20);
    retain_hidden(&mut hidden, &mut Default::default(), &budget, 0, |id| {
        evicted.push(id)
    });
    assert_eq!(evicted.len(), 2);
    budget.vfx_gpu_budget_bytes = Some(32 << 20);
    budget.vfx_hidden_pool_budget_bytes = Some(0);
    retain_hidden(
        &mut hidden,
        &mut Default::default(),
        &budget,
        4 << 20,
        |id| evicted.push(id),
    );
    assert_eq!(evicted.len(), 3);
}

#[test]
fn hidden_eviction_is_order_independent_and_charges_a_family_once() {
    let mut world = World::new();
    let mut ids = std::array::from_fn::<_, 4, _>(|_| world.spawn_empty().id());
    ids.sort_by_key(|id| id.to_bits());
    let [old, a, b, c] = ids;
    for order in [[old, a, b, c], [c, b, a, old]] {
        let mut hidden = order.map(|entity| HiddenPool {
            entity,
            age: if entity == old { 2 } else { 1 },
            stream: a,
            bytes: 15 << 20,
            events: 2 << 20,
        });
        let mut evicted = Vec::new();
        retain_hidden(
            &mut hidden,
            &mut Default::default(),
            &RenderMemoryBudget::default(),
            0,
            |id| evicted.push(id),
        );
        assert_eq!(evicted, [c, old]);
    }
}

#[test]
fn additive_pipeline_runs_survive_camera_distance_reversal() {
    for eye in [-10_f32, 10.] {
        let mut items = [0., 3., 1., 2.]
            .into_iter()
            .enumerate()
            .map(|(extraction, x)| DrawOrder {
                is_particle: true,
                alpha: false,
                extraction,
                entity: extraction as u64,
                depth: x - eye,
            })
            .collect::<Vec<_>>();
        items.sort_by(|a, b| a.depth.abs().total_cmp(&b.depth.abs()));
        items.sort_by(|a, b| a.compare(*b));
        assert_eq!(
            items.iter().map(|o| o.extraction).collect::<Vec<_>>(),
            [0, 1, 2, 3]
        );
    }
}

fn budgeted_renderer(gpu: &GpuContext, world: &mut World, limit: u64) -> Renderer {
    world.insert_resource(RenderMemoryBudget {
        vfx_gpu_budget_bytes: Some(limit),
        ..RenderMemoryBudget::effective(world)
    });
    let mut pass = nara_render_3d::Gpu3dPass::default();
    pass.register_feature(GpuParticles::default());
    let mut renderer = Renderer::new(gpu.clone());
    renderer
        .passes_mut()
        .register_view_pass(nara_render_core::ViewPipelineId::RENDER_3D, pass)
        .unwrap();
    renderer
}

#[test]
#[ignore = "requires a native Vulkan adapter"]
fn gpu_particles_peak_sdf_resize_binds_neutral_then_retries_on_release() {
    let gpu = vulkan_without_bc();
    let mut scene = BounceScene::new(MsaaSamples::Off, Vec3::ZERO);
    let mut renderer = budgeted_renderer(&gpu, scene.app.world_mut().unwrap(), 600_000);
    let w = scene.app.world_mut().unwrap();
    w.despawn(scene.through);
    w.get_mut::<GpuParticleEmitter3d>(scene.bounce)
        .unwrap()
        .max_particles = 32;
    // Initialize renderer-wide fallbacks before isolating the SDF upload counts.
    let initial = scene.frame(0, false);
    let output = renderer
        .render_frame(scene.app.world(), &initial, &[])
        .unwrap();
    let work = output
        .report
        .resource_work()
        .expect("GPU resource metering");
    assert!(work.pass_allocation_bytes >= 64 * interactions::MAX_PARTICLE_INTERACTORS as u64 + 14);
    drop(output);
    gpu.device()
        .poll(wgpu::PollType::wait_indefinitely())
        .unwrap();
    renderer.poll_gpu().unwrap();
    for (index, width) in [64, 60, 60].into_iter().enumerate() {
        if index < 2 {
            scene
                .app
                .world_mut()
                .unwrap()
                .insert_resource(StaticSdfVolume3d {
                    dimensions: [width, 64, 64],
                    samples: vec![0; width as usize * 4096].into(),
                    world_to_uv: Mat4::IDENTITY,
                });
        }
        let frame = scene.frame(index as u64 + 1, false);
        let output = renderer
            .render_frame(scene.app.world(), &frame, &[])
            .unwrap();
        let work = output
            .report
            .resource_work()
            .expect("GPU resource metering");
        assert_eq!(work.issued_texture_write_calls, u64::from(index != 1));
        if index != 1 {
            assert!(work.pass_allocation_bytes >= u64::from(width) * 64 * 64 * 2);
        }
        drop(output);
        gpu.device()
            .poll(wgpu::PollType::wait_indefinitely())
            .unwrap();
        renderer.poll_gpu().unwrap();
    }
    scene
        .app
        .world_mut()
        .unwrap()
        .resource_mut::<StaticSdfVolume3d>()
        .dimensions = [0, 64, 64];
    let invalid = scene.frame(4, false);
    assert!(matches!(
        renderer.render_frame(scene.app.world(), &invalid, &[]),
        Err(WgpuRenderError::InvalidTarget("invalid particle SDF"))
    ));
}

#[test]
#[ignore = "requires a native Vulkan adapter"]
fn gpu_particles_shrinking_pool_recovers_on_the_next_admission() {
    let gpu = vulkan_without_bc();
    let mut scene = BounceScene::new(MsaaSamples::Off, Vec3::ZERO);
    let mut renderer = budgeted_renderer(
        &gpu,
        scene.app.world_mut().unwrap(),
        EmitterGpu::storage_bytes(16384).unwrap() + 65536,
    );
    let w = scene.app.world_mut().unwrap();
    w.despawn(scene.wall);
    w.despawn(scene.through);
    w.get_mut::<GpuParticleEmitter3d>(scene.bounce)
        .unwrap()
        .collision_camera = None;
    for index in 0..4 {
        if index == 1 {
            scene
                .app
                .world_mut()
                .unwrap()
                .get_mut::<GpuParticleEmitter3d>(scene.bounce)
                .unwrap()
                .max_particles = 8192;
        }
        // Recovery must not replay the old one-shot. Only the explicit burst may draw again.
        if index == 3 {
            scene
                .app
                .world_mut()
                .unwrap()
                .get_mut::<GpuParticlePlayback>(scene.bounce)
                .unwrap()
                .burst(1);
        }
        let frame = scene.frame(index, false);
        let out = renderer
            .render_frame(scene.app.world(), &frame, &[])
            .unwrap();
        assert_eq!(
            red_particle_at(&gpu, &out, scene.images[0], 16),
            matches!(index, 0 | 3)
        );
        drop(out);
        renderer.poll_gpu().unwrap();
    }
}

#[derive(Clone, Default)]
struct Probe(Arc<Mutex<GpuParticles>>, Arc<Mutex<Vec<bool>>>);

impl RenderFeature3d for Probe {
    fn descriptor(&self) -> nara_render_3d::FeatureDescriptor {
        self.0.lock().unwrap().descriptor()
    }
    fn inspect_demand(&mut self, world: &World, frames: &[&RenderFramePacket]) {
        self.1.lock().unwrap().clear();
        self.0.lock().unwrap().inspect_demand(world, frames);
    }
    fn extract_inspected(&mut self, world: &World, frames: &[&RenderFramePacket]) {
        self.1.lock().unwrap().clear();
        self.0.lock().unwrap().extract_inspected(world, frames);
    }
    fn is_active_for_view(&self, view: &ExtractedView) -> bool {
        self.0.lock().unwrap().is_active_for_view(view)
    }
    fn prepare(
        &mut self,
        context: &mut RenderFeature3dPrepare<'_, '_>,
        board: &mut ViewBlackboard<'_, '_>,
    ) -> Result<(), WgpuRenderError> {
        self.0.lock().unwrap().prepare(context, board)
    }
    fn draw(
        &mut self,
        pass: &mut wgpu::RenderPass<'_>,
        board: &mut ViewBlackboard<'_, '_>,
    ) -> Result<(), WgpuRenderError> {
        let mut particles = self.0.lock().unwrap();
        *self.1.lock().unwrap() = particles
            .device
            .draws
            .iter()
            .map(|draw| draw.mesh.is_some())
            .collect();
        particles.draw(pass, board)
    }
    fn finish_target(&mut self, frame: &RenderFramePacket, submitted: bool) {
        self.0.lock().unwrap().finish_target(frame, submitted);
    }
    fn finish_frame_extraction(&mut self, submitted: bool) {
        self.0.lock().unwrap().finish_frame_extraction(submitted);
    }
    fn clear_caches(&mut self) {
        self.0.lock().unwrap().clear_caches();
    }
}

fn noop_context(limits: wgpu::Limits) -> GpuContext {
    use nara_render_core::gpu::{GpuDeviceRequirements, GpuShaderContract};
    let mut instance = wgpu::InstanceDescriptor::new_without_display_handle();
    instance.backends = wgpu::Backends::NOOP;
    instance.backend_options.noop = wgpu::NoopBackendOptions {
        enable: true,
        limits: Some(limits.clone()),
        features: Some(wgpu::Features::empty()),
        ..Default::default()
    };
    GpuContext::request_with_requirements(
        wgpu::Instance::new(instance),
        None,
        GpuDeviceRequirements {
            contract: GpuShaderContract::Restricted,
            required_limits: limits,
            ..Default::default()
        },
    )
    .unwrap()
}

#[test]
fn visible_set_rejection_leaves_base_fields_and_budget_untouched() {
    for (max_bindings_per_bind_group, rejected) in
        [(26, "cs_trail_rank"), (28, "unlit GPU particles")]
    {
        let limits = wgpu::Limits {
            max_bindings_per_bind_group,
            ..Default::default()
        };
        let gpu = noop_context(limits);
        assert_eq!(
            gpu.device().limits().max_bindings_per_bind_group,
            max_bindings_per_bind_group
        );

        let probe = Probe::default();
        let mut pass = nara_render_3d::Gpu3dPass::default();
        pass.register_feature(probe.clone());
        let mut renderer = Renderer::new(gpu);
        renderer
            .passes_mut()
            .register_view_pass(nara_render_core::ViewPipelineId::RENDER_3D, pass)
            .unwrap();
        let mut scene = BounceScene::new(MsaaSamples::Off, Vec3::ZERO);
        scene.images = scene
            .images
            .map(|image| image.with_post_process_mode(nara_render_core::PostProcessMode::Disabled));
        let world = scene.app.world_mut().unwrap();
        world.despawn(scene.wall);
        world
            .entity_mut(scene.through)
            .insert(crate::GpuParticleTrail3d::default());

        let frame = scene.frame(0, false);
        let result = renderer.render_frame(scene.app.world(), &frame, &[]);
        assert!(
            matches!(
                result,
                Err(WgpuRenderError::PipelineRequirements { label, .. }) if label == rejected
            ),
            "expected {rejected} rejection, got {:?}",
            result.err()
        );
        {
            let particles = probe.0.lock().unwrap();
            assert_eq!(particles.admission.len(), 2);
            assert_eq!(
                particles.emitters[particles.admission[0].index].entity,
                scene.bounce
            );
            assert_eq!(
                particles.emitters[particles.admission[1].index].entity,
                scene.through
            );
            assert!(particles.device.draws.is_empty());
            assert!(particles.device.gpu.is_none());
            assert!(particles.saved_budget.is_none());
        }
        renderer.check_errors().unwrap();

        scene
            .app
            .world_mut()
            .unwrap()
            .entity_mut(scene.through)
            .remove::<crate::GpuParticleTrail3d>();
        let frame = scene.frame(1, false);
        renderer
            .render_frame(scene.app.world(), &frame, &[])
            .unwrap();
        let particles = probe.0.lock().unwrap();
        let state = particles.device.gpu.as_ref().unwrap();
        assert!(state.fields.is_some());
        assert_eq!(state.emitters.len(), 2);
    }
}

struct Harness {
    gpu: GpuContext,
    renderer: Renderer,
    probe: Probe,
    frame: u64,
    created_buffers: u64,
}
impl Harness {
    fn new() -> Self {
        Self::with_device(vulkan_without_bc())
    }
    fn noop() -> Self {
        let gpu = noop_context(wgpu::Limits::default());
        Self::with_device(gpu)
    }
    fn with_device(gpu: GpuContext) -> Self {
        let probe = Probe::default();
        let mut pass = nara_render_3d::Gpu3dPass::default();
        pass.register_feature(probe.clone());
        let mut renderer = Renderer::new(gpu.clone());
        renderer
            .passes_mut()
            .register_view_pass(nara_render_core::ViewPipelineId::RENDER_3D, pass)
            .unwrap();
        Self {
            gpu,
            renderer,
            probe,
            frame: 0,
            created_buffers: 0,
        }
    }
    fn draw(&mut self, scene: &mut BounceScene, limit: u64) -> usize {
        scene
            .app
            .world_mut()
            .unwrap()
            .insert_resource(RenderMemoryBudget {
                vfx_gpu_budget_bytes: Some(limit),
                vfx_hidden_pool_budget_bytes: Some(4 << 20),
                ..RenderMemoryBudget::desktop()
            });
        let frame = scene.frame(self.frame, false);
        self.frame += 1;
        let output = self
            .renderer
            .render_frame(scene.app.world(), &frame, &[])
            .unwrap();
        self.created_buffers = output.report.work.created_buffer_calls;
        self.probe.1.lock().unwrap().len()
    }
    fn drain(&mut self) {
        self.gpu
            .device()
            .poll(wgpu::PollType::wait_indefinitely())
            .unwrap();
        self.renderer.poll_gpu().unwrap();
    }
    fn inspect<T>(&self, read: impl FnOnce(&DeviceParticles) -> T) -> T {
        read(self.probe.0.lock().unwrap().device.gpu.as_ref().unwrap())
    }
}

fn single() -> BounceScene {
    let mut scene = BounceScene::new(MsaaSamples::Off, Vec3::ZERO);
    let world = scene.app.world_mut().unwrap();
    world.despawn(scene.wall);
    world.despawn(scene.through);
    world
        .get_mut::<GpuParticleEmitter3d>(scene.bounce)
        .unwrap()
        .collision_camera = None;
    scene
}

mod noop_budget {
    use super::*;

    fn small_scene() -> BounceScene {
        let mut scene = single();
        scene
            .app
            .world_mut()
            .unwrap()
            .get_mut::<GpuParticleEmitter3d>(scene.bounce)
            .unwrap()
            .max_particles = 32;
        scene.images = scene
            .images
            .map(|image| image.with_post_process_mode(nara_render_core::PostProcessMode::Disabled));
        scene
    }
    #[test]
    fn particle_mask_demand_tracks_reactive_layers_without_suppressing_color() {
        let mut scene = small_scene();
        let mut replay = crate::gpu::vfx::ReactiveReplay::default();
        scene
            .app
            .world_mut()
            .unwrap()
            .insert_resource(StaticSdfVolume3d {
                dimensions: [1; 3],
                samples: vec![0].into(),
                world_to_uv: nara_core::Mat4::IDENTITY,
            });
        let mut particles = GpuParticles::with_replay(&replay);
        assert!(Arc::ptr_eq(&particles.masks, &replay.device.particles));
        assert!(
            !particles
                .descriptor()
                .flags
                .contains(nara_render_3d::FeatureFlags::WRITE_REACTIVE_MASK)
        );
        for (frame, reactive) in [false, true, false].into_iter().enumerate() {
            scene
                .app
                .world_mut()
                .unwrap()
                .entity_mut(scene.bounce)
                .insert((
                    RenderLayers::layer(1),
                    crate::VfxLighting3d {
                        lit: false,
                        reactive,
                    },
                ));
            let batch = scene.frame(frame as u64, false);
            let frames: Vec<_> = batch.packets().iter().collect();
            replay.extract(scene.app.world(), &frames);
            particles.extract(scene.app.world(), &frames);
            particles.clear_caches();
            assert!(particles.interactions.sdf.is_some());
            let views = scene.views.as_slice();
            assert!(particles.is_active_for_view(&views[0]));
            assert_eq!(replay.is_active_for_view(&views[0]), reactive);
            assert!(!replay.is_active_for_view(&views[1]));
        }
    }

    #[test]
    fn degraded_pools_count_each_emitter_once_across_targets() {
        let mut harness = Harness::noop();
        let mut scene = small_scene();
        let diagnostics = crate::VfxBudgetDiagnostics::default();
        scene
            .app
            .world_mut()
            .unwrap()
            .insert_resource(diagnostics.clone());
        assert_eq!(harness.draw(&mut scene, 0), 0);
        assert_eq!(diagnostics.degraded_particle_pools(), 1);
        assert_eq!(harness.draw(&mut scene, 4 << 20), 1);
        assert_eq!(diagnostics.degraded_particle_pools(), 0);
    }

    #[test]
    fn queue_growth_retries_after_peak_without_replaying_the_burst() {
        let mut harness = Harness::noop();
        let mut scene = small_scene();
        assert_eq!(harness.draw(&mut scene, 4 << 20), 1);
        harness.drain();
        let cap = harness
            .inspect(|gpu| gpu.budget.used() - EventQueue::bytes(0) + EventQueue::bytes(4096));
        scene
            .app
            .world_mut()
            .unwrap()
            .entity_mut(scene.bounce)
            .insert(crate::ParticleInteractions3d {
                sub_emitters: vec![crate::SubEmitterRule3d {
                    trigger: crate::SubEmitterTrigger3d::OnDeath,
                    emitter: 0,
                    spawn_count: 1,
                    cooldown: 0.,
                }],
                ..Default::default()
            });
        harness.draw(&mut scene, cap);
        harness.drain();
        assert_eq!(harness.draw(&mut scene, cap), 1);
        harness.inspect(|gpu| {
            assert_eq!(gpu.events[&scene.bounce].capacity, 4096);
            assert_eq!(gpu.budget.used(), cap);
        });
        harness.drain();
        let mut state = harness.probe.0.lock().unwrap();
        state.clear_caches();
        let world = scene.app.world();
        let generation = world
            .get::<GpuParticlePlayback>(scene.bounce)
            .unwrap()
            .generation(GpuParticleDimension::ThreeD);
        assert_eq!(
            state.cursors.baseline(world.id(), scene.bounce, generation),
            1
        );
    }
    #[test]
    fn removed_sdf_releases_samples_without_visible_emitters() {
        let mut harness = Harness::noop();
        let mut scene = small_scene();
        let samples: Arc<[u16]> = vec![0; 8].into();
        scene
            .app
            .world_mut()
            .unwrap()
            .insert_resource(StaticSdfVolume3d {
                dimensions: [2; 3],
                samples: samples.clone(),
                world_to_uv: Mat4::IDENTITY,
            });
        assert_eq!(harness.draw(&mut scene, 4 << 20), 1);
        harness.drain();
        assert!(Arc::strong_count(&samples) > 1);
        let world = scene.app.world_mut().unwrap();
        world.despawn(scene.bounce);
        world.remove_resource::<StaticSdfVolume3d>();
        harness.draw(&mut scene, 4 << 20);
        harness.drain();
        assert_eq!(Arc::strong_count(&samples), 1);
        harness.inspect(|gpu| assert!(gpu.fields.as_ref().is_none_or(|f| f.sdf().is_none())));
    }
    #[test]
    fn optional_trails_leave_room_for_the_second_views_uniform() {
        let mut harness = Harness::noop();
        let mut scene = small_scene();
        let world = scene.app.world_mut().unwrap();
        world.entity_mut(scene.bounce).insert((
            crate::GpuParticleTrail3d {
                max_trails: 1,
                samples_per_trail: 2,
                ..Default::default()
            },
            crate::VfxLighting3d {
                lit: false,
                reactive: true,
            },
        ));
        let cap = interactions::FieldsGpu::MIN_BYTES
            + EmitterGpu::storage_bytes(32).unwrap()
            + EventQueue::bytes(0)
            + 2 * size_of::<Params>() as u64;
        for _ in 0..2 {
            assert_eq!(harness.draw(&mut scene, cap), 1);
            harness.drain();
            let state = harness.probe.0.lock().unwrap();
            let gpu = state.device.gpu.as_ref().unwrap();
            assert_eq!(gpu.budget.used(), cap);
            assert!(gpu.emitters[&scene.bounce].trail.is_none());
            assert_eq!(state.masks.len(), 2);
            assert!(state.degraded.contains(&scene.bounce));
        }
    }

    fn shared_collision_scene(harness: &mut Harness) -> (BounceScene, Entity, Entity) {
        let mut scene = small_scene();
        let emitter = scene.bounce;
        // Simulate in the main view while sourcing depth from the auxiliary camera.
        let camera = scene.views.as_slice()[1].camera_entity;
        let world = scene.app.world_mut().unwrap();
        world
            .get_mut::<GpuParticleEmitter3d>(emitter)
            .unwrap()
            .collision_camera = Some(camera);
        // Keep depth textures live when one emitter loses collision or changes layers.
        let other = *world.get::<GpuParticleEmitter3d>(emitter).unwrap();
        let sibling = world.spawn((other, Transform::from_xyz(0., 0., -1.))).id();
        for _ in 0..3 {
            harness.draw(&mut scene, 4 << 20);
            harness.drain();
        }
        (scene, camera, sibling)
    }

    #[test]
    fn camera_cut_reuses_collision_uniform_until_camera_or_layer_is_lost() {
        for remove_camera in [false, true] {
            let mut harness = Harness::noop();
            let (mut scene, camera, sibling) = shared_collision_scene(&mut harness);
            let emitter = scene.bounce;
            let uniform_id = |gpu: &DeviceParticles| {
                gpu.emitters[&emitter]
                    .views
                    .values()
                    .find_map(|view| view.collision_uniform.as_ref()?.0.allocation_id())
            };
            let original = harness
                .inspect(uniform_id)
                .expect("collision depth is ready");
            scene
                .app
                .world_mut()
                .unwrap()
                .entity_mut(camera)
                .insert(nara_render_3d::CameraCut3d::default());
            for phase in ["cut", "restored depth"] {
                harness.draw(&mut scene, 4 << 20);
                harness.drain();
                assert_eq!(harness.inspect(uniform_id), Some(original), "{phase}");
                assert_eq!(harness.created_buffers, 0, "{phase}");
            }
            let world = scene.app.world_mut().unwrap();
            if remove_camera {
                // A paused emitter still prepares draws, but never claims a simulation step.
                world
                    .get_mut::<GpuParticlePlayback>(emitter)
                    .unwrap()
                    .pause();
                world.entity_mut(camera).remove::<Camera>();
            } else {
                world.entity_mut(emitter).insert(RenderLayers::layer(1));
            }
            harness.draw(&mut scene, 4 << 20);
            harness.drain();
            assert_eq!(harness.inspect(uniform_id), None);
            harness.inspect(|gpu| {
                assert_eq!(
                    gpu.emitters[&sibling]
                        .views
                        .values()
                        .any(|v| v.collision_uniform.is_some()),
                    !remove_camera
                );
            });
        }
    }

    #[test]
    fn paused_emitter_releases_collision_uniform_and_charge_when_collision_is_disabled() {
        let mut harness = Harness::noop();
        let (mut scene, camera, _) = shared_collision_scene(&mut harness);
        let emitter = scene.bounce;
        let world = scene.app.world_mut().unwrap();
        world
            .get_mut::<GpuParticlePlayback>(emitter)
            .unwrap()
            .pause();
        world
            .entity_mut(camera)
            .insert(nara_render_3d::CameraCut3d::default());
        harness.draw(&mut scene, 4 << 20);
        harness.drain();
        let before = harness.inspect(|gpu| {
            assert!(
                gpu.emitters[&emitter]
                    .views
                    .values()
                    .any(|view| view.collision_uniform.is_some())
            );
            gpu.budget.used()
        });
        scene
            .app
            .world_mut()
            .unwrap()
            .get_mut::<GpuParticleEmitter3d>(emitter)
            .unwrap()
            .collision_camera = None;
        harness.draw(&mut scene, 4 << 20);
        harness.drain();
        harness.inspect(|gpu| {
            assert!(
                gpu.emitters[&emitter]
                    .views
                    .values()
                    .all(|view| view.collision_uniform.is_none())
            );
            assert_eq!(gpu.budget.used() + size_of::<Params>() as u64, before);
        });
    }

    #[test]
    fn invalidated_depth_keeps_the_collision_uniform_for_the_next_sample() {
        let mut harness = Harness::noop();
        let mut scene = small_scene();
        let emitter = scene.bounce;
        scene
            .app
            .world_mut()
            .unwrap()
            .get_mut::<GpuParticleEmitter3d>(emitter)
            .unwrap()
            .collision_camera = Some(scene.views.as_slice()[0].camera_entity);
        let uniform = |gpu: &DeviceParticles| {
            gpu.emitters[&emitter]
                .views
                .values()
                .find_map(|v| v.collision_uniform.as_ref()?.0.allocation_id())
        };
        for _ in 0..3 {
            harness.draw(&mut scene, 4 << 20);
            harness.drain();
        }
        let allocation = harness.inspect(uniform).unwrap();
        // A new source has no valid previous collision depth.
        scene.generation = RenderFrameSourceGeneration::try_acquire().unwrap();
        for _ in 0..2 {
            harness.draw(&mut scene, 4 << 20);
            harness.drain();
            assert_eq!(harness.inspect(uniform), Some(allocation));
        }
    }

    #[test]
    fn tight_collision_budget_keeps_base_draws_and_distinct_mask_views() {
        let mut harness = Harness::noop();
        let mut scene = small_scene();
        let w = scene.app.world_mut().unwrap();
        w.get_mut::<GpuParticleEmitter3d>(scene.bounce)
            .unwrap()
            .collision_camera = Some(scene.views.as_slice()[0].camera_entity);
        w.entity_mut(scene.bounce).insert(crate::VfxLighting3d {
            lit: false,
            reactive: true,
        });
        assert_eq!(harness.draw(&mut scene, 4 << 20), 1);
        harness.drain();
        let cap = harness.inspect(|gpu| {
            assert!(gpu.collision.resident_bytes() > 0);
            gpu.budget.used()
        });
        for _ in 0..2 {
            assert_eq!(harness.draw(&mut scene, cap), 1);
            harness.drain();
            let state = harness.probe.0.lock().unwrap();
            assert_eq!(state.masks.len(), 2);
            for view in scene.views.as_slice() {
                assert_eq!(state.masks.count(&view.id), 1);
            }
            let gpu = state.device.gpu.as_ref().unwrap();
            assert!(gpu.budget.used() <= cap);
            assert!(
                gpu.emitters[&scene.bounce]
                    .views
                    .values()
                    .all(|v| v.collision_uniform.is_none())
            );
        }
    }

    #[test]
    fn multi_view_mesh_particle_budget_keeps_consistent_geometry_and_indirect_count() {
        for index_count in [36usize, 3usize] {
            for tight_budget in [true, false] {
                let mut harness = Harness::noop();
                let mut scene = small_scene();
                let world = scene.app.world_mut().unwrap();
                let mut emitter = world.get_mut::<GpuParticleEmitter3d>(scene.bounce).unwrap();
                emitter.renderer = GpuParticleRenderer3d::Mesh;
                world.entity_mut(scene.bounce).insert(crate::VfxLighting3d {
                    lit: false,
                    reactive: true,
                });
                // Partial submesh range forces CompactIndices upload against vfx_gpu_budget_bytes.
                let mut raw_indices = vec![0u32, 1, 2];
                for _ in 0..(index_count / 3) {
                    raw_indices.extend_from_slice(&[0, 1, 2]);
                }
                let mesh = MeshAsset::from_streams(
                    vec![Vec3::ZERO, Vec3::X, Vec3::Y],
                    Indices::U32(raw_indices),
                    MeshAttributes::default(),
                    MeshTopology::TriangleList,
                    vec![nara_asset::model::SubMeshRange {
                        first_index: 3,
                        index_count: index_count as u32,
                    }],
                )
                .unwrap();
                world.entity_mut(scene.bounce).insert(GpuParticleMesh3d(
                    nara_asset::AssetSlot::inline(Arc::new(mesh)),
                ));
                let base = interactions::FieldsGpu::MIN_BYTES
                    + EmitterGpu::storage_bytes(32).unwrap()
                    + EventQueue::bytes(0)
                    + 2 * size_of::<Params>() as u64;
                let compact_bytes =
                    (index_count as u64 * 4).next_multiple_of(wgpu::COPY_BUFFER_ALIGNMENT);
                let cap = if tight_budget {
                    base
                } else {
                    base + compact_bytes
                };
                assert_eq!(harness.draw(&mut scene, cap), 1);
                let state = harness.probe.0.lock().unwrap();
                let gpu = state.device.gpu.as_ref().unwrap();
                let expected_primitive = if tight_budget { 6 } else { index_count as u32 };
                assert_eq!(
                    gpu.emitters[&scene.bounce].last_primitive_count,
                    Some(expected_primitive),
                    "index_count={index_count} tight={tight_budget}"
                );
                // Reactive masks capture the exact Draw per view across both views in the submission.
                assert_eq!(state.masks.len(), 2);
                for view in scene.views.as_slice() {
                    let draws = state.masks.remove(&view.id).unwrap();
                    assert_eq!(draws.len(), 1);
                    let mesh_count = draws[0].mesh.as_ref().map(|m| m.indices.count);
                    if tight_budget {
                        assert_eq!(mesh_count, None);
                    } else {
                        assert_eq!(mesh_count, Some(index_count as u32));
                    }
                }
            }
        }
    }

    #[test]
    fn multi_target_family_siblings_both_step_and_advance_queue_parity_once() {
        let mut harness = Harness::noop();
        let mut scene = BounceScene::new(MsaaSamples::Off, Vec3::ZERO);
        scene.images = scene
            .images
            .map(|image| image.with_post_process_mode(nara_render_core::PostProcessMode::Disabled));
        let world = scene.app.world_mut().unwrap();
        world.despawn(scene.wall);
        // Main camera (Target 0) sees layer 1; auxiliary camera (Target 1) sees layer 0.
        let main_cam = scene.views.as_slice()[0].camera_entity;
        world.get_mut::<Camera>(main_cam).unwrap().render_layers = RenderLayers::layer(1);
        let mut updated_views = ExtractedViews::default();
        for (idx, mut view) in scene.views.as_slice().iter().copied().enumerate() {
            if idx == 0 {
                view.view_layers = RenderLayers::layer(1).mask();
            }
            updated_views.push(view);
        }
        scene.views = updated_views;
        let family = |index| crate::effect::Family {
            owner: scene.bounce,
            stream: scene.bounce,
            index,
            seed: 7,
            cone: None,
            analytical: true,
            depth: false,
            radius: 0.0,
            ribbon_only: false,
            budgets: nara_asset::vfx::VfxEffectBudgets3d::default(),
        };
        for (entity, index, layer) in [
            (scene.bounce, 0, RenderLayers::layer(1)),
            (scene.through, 1, RenderLayers::DEFAULT),
        ] {
            let mut settings = world.get_mut::<GpuParticleEmitter3d>(entity).unwrap();
            settings.max_particles = 32;
            settings.collision_camera = None;
            world.entity_mut(entity).insert((family(index), layer));
        }

        harness.draw(&mut scene, 4 << 20);
        harness.drain();
        harness.inspect(|gpu| {
            // Both Target 0 (bounce) and Target 1 (through) stepped in the same submission!
            assert!(gpu.emitters[&scene.bounce].clock.committed.is_some());
            assert!(gpu.emitters[&scene.through].clock.committed.is_some());
            let queue = &gpu.events[&scene.bounce];
            assert_eq!(queue.step, 1);
            assert_eq!(queue.parity, 1);
            assert!(queue.owner.is_none());
            assert!(queue.stepped_targets.is_empty());
        });

        // Second submission advances both siblings again and flips parity back to 0.
        harness.draw(&mut scene, 4 << 20);
        harness.drain();
        harness.inspect(|gpu| {
            let b_frame = gpu.emitters[&scene.bounce].clock.committed.unwrap().0;
            let t_frame = gpu.emitters[&scene.through].clock.committed.unwrap().0;
            assert_eq!(b_frame, t_frame);
            let queue = &gpu.events[&scene.bounce];
            assert_eq!(queue.step, 2);
            assert_eq!(queue.parity, 0);
        });
    }

    #[test]
    fn hidden_family_sibling_reset_advances_stream_generation_for_earlier_view() {
        let mut harness = Harness::noop();
        let mut scene = BounceScene::new(MsaaSamples::Off, Vec3::ZERO);
        scene.images = scene
            .images
            .map(|image| image.with_post_process_mode(nara_render_core::PostProcessMode::Disabled));
        let world = scene.app.world_mut().unwrap();
        world.despawn(scene.wall);
        let main_cam = scene.views.as_slice()[0].camera_entity;
        world.get_mut::<Camera>(main_cam).unwrap().render_layers = RenderLayers::layer(1);
        let mut updated_views = ExtractedViews::default();
        for (idx, mut view) in scene.views.as_slice().iter().copied().enumerate() {
            if idx == 0 {
                view.view_layers = RenderLayers::layer(1).mask();
            }
            updated_views.push(view);
        }
        scene.views = updated_views;
        let family = |index| crate::effect::Family {
            owner: scene.bounce,
            stream: scene.bounce,
            index,
            seed: 9,
            cone: None,
            analytical: true,
            depth: false,
            radius: 0.0,
            ribbon_only: false,
            budgets: nara_asset::vfx::VfxEffectBudgets3d::default(),
        };
        for (entity, index, layer) in [
            (scene.bounce, 0, RenderLayers::layer(1)),
            (scene.through, 1, RenderLayers::DEFAULT),
        ] {
            let mut settings = world.get_mut::<GpuParticleEmitter3d>(entity).unwrap();
            settings.max_particles = 32;
            settings.collision_camera = None;
            world.entity_mut(entity).insert((family(index), layer));
        }

        harness.draw(&mut scene, 4 << 20);
        harness.drain();
        let gen_before = harness.inspect(|gpu| gpu.events[&scene.bounce].generation);

        // Restart ONLY `through` (invisible to View 0 / layer 1), then render View 0 first.
        scene
            .app
            .world_mut()
            .unwrap()
            .get_mut::<GpuParticlePlayback>(scene.through)
            .unwrap()
            .restart();
        harness.draw(&mut scene, 4 << 20);
        harness.drain();
        harness.inspect(|gpu| {
            assert!(gpu.resetting.contains(&scene.bounce));
            assert_eq!(gpu.events[&scene.bounce].generation, gen_before + 1);
        });

        // Resize ONLY `bounce` (visible to View 0): once View 0 replaces its pool, View 1 must
        // still detect `state.previous.is_some()` and keep `gpu.resetting` populated for the family.
        let gen_before_resize = harness.inspect(|gpu| gpu.events[&scene.bounce].generation);
        scene
            .app
            .world_mut()
            .unwrap()
            .get_mut::<GpuParticleEmitter3d>(scene.bounce)
            .unwrap()
            .max_particles = 64;
        harness.draw(&mut scene, 4 << 20);
        harness.drain();
        harness.inspect(|gpu| {
            assert!(gpu.resetting.contains(&scene.bounce));
            assert_eq!(gpu.events[&scene.bounce].generation, gen_before_resize + 1);
        });
    }

    #[test]
    fn rollback_rewind_triggers_in_place_reset_without_burst_or_freeze() {
        assert!(
            crate::shader::builtin::GPU_PARTICLES()
                .contains("select(0u, delta, delta <= 2147483647u)")
        );
        let mut harness = Harness::noop();
        let mut scene = small_scene();
        scene
            .app
            .world_mut()
            .unwrap()
            .get_mut::<GpuParticleEmitter3d>(scene.bounce)
            .unwrap()
            .spawn_rate = 100.0;
        for _ in 0..4 {
            harness.draw(&mut scene, 4 << 20);
            harness.drain();
        }
        let (alloc_before, elapsed_before, total_before) = harness.inspect(|gpu| {
            let state = &gpu.emitters[&scene.bounce];
            (
                state.storage.particles.0.allocation_id().unwrap(),
                state.clock.committed.unwrap().1,
                state.committed_total.unwrap(),
            )
        });
        assert!(elapsed_before > 0.2);
        assert!(total_before > 10);

        // Simulate rollback/rewind: elapsed_seconds and total jump backward without replacing identity.
        {
            let world = scene.app.world_mut().unwrap();
            let mut clock = world
                .get_mut::<GpuParticleSpawnClock>(scene.bounce)
                .unwrap();
            clock.elapsed_seconds = 0.05;
            clock.total = 4;
            clock.current = 1;
            clock.delta_seconds = 0.016;
        }
        // Build a frame packet directly without calling app.update_with_delta so the rewound clock is preserved.
        let batch = {
            let mut builder =
                RenderFrameBuilder::new(scene.generation, harness.frame, &scene.views);
            for image in scene.images {
                builder.add_image(image);
            }
            harness.frame += 1;
            builder.build().unwrap()
        };
        harness
            .renderer
            .render_frame(scene.app.world(), &batch, &[])
            .unwrap();
        harness.drain();
        harness.inspect(|gpu| {
            let state = &gpu.emitters[&scene.bounce];
            // In-place reset: same particle storage buffer allocation, no freeze, updated clock & total.
            assert_eq!(
                state.storage.particles.0.allocation_id().unwrap(),
                alloc_before
            );
            assert_eq!(state.clock.committed.unwrap().1, 0.05);
            assert_eq!(state.committed_total, Some(4));
            assert!(!state.rewind_reset);
        });
    }

    #[test]
    fn paused_trail_drawn_on_view_zero_survives_view_one_make_room() {
        let mut harness = Harness::noop();
        let mut scene = small_scene();
        let world = scene.app.world_mut().unwrap();
        world
            .entity_mut(scene.bounce)
            .insert(crate::GpuParticleTrail3d {
                max_trails: 4,
                samples_per_trail: 4,
                ..Default::default()
            });
        assert_eq!(harness.draw(&mut scene, 4 << 20), 2);
        harness.drain();

        // Pause the emitter so state.clock.pending is None while View 0 still draws its trail.
        scene
            .app
            .world_mut()
            .unwrap()
            .get_mut::<GpuParticlePlayback>(scene.bounce)
            .unwrap()
            .pause();

        assert_eq!(harness.draw(&mut scene, 4 << 20), 2);
        {
            let mut state = harness.probe.0.lock().unwrap();
            let capture = state.capture;
            let live = state.live_streams.clone();
            let gpu = state.device.gpu.as_mut().unwrap();
            assert!(gpu.emitters[&scene.bounce].clock.pending.is_none());
            assert_eq!(gpu.emitters[&scene.bounce].last_used, capture);
            assert!(gpu.emitters[&scene.bounce].trail.is_some());
            // Pressure during the same capture (e.g. View 1 calling make_room) must not evict
            // the paused trail already drawn on View 0.
            let pressure = gpu.available() + 1;
            gpu.make_room(pressure, &live, capture);
            assert!(
                gpu.emitters[&scene.bounce].trail.is_some(),
                "paused trail drawn on View 0 must not be evicted during View 1 make_room"
            );
            // On a subsequent capture before the emitter is used, make_room may shed the trail.
            gpu.make_room(pressure, &live, capture + 1);
            assert!(gpu.emitters[&scene.bounce].trail.is_none());
        }
        harness.drain();
    }

    #[test]
    fn paused_or_zero_dt_rewind_preserves_cursor_without_resume_burst() {
        let mut harness = Harness::noop();
        let mut scene = small_scene();
        let render_raw = |harness: &mut Harness, scene: &BounceScene| {
            let batch = {
                let mut builder =
                    RenderFrameBuilder::new(scene.generation, harness.frame, &scene.views);
                for image in scene.images {
                    builder.add_image(image);
                }
                harness.frame += 1;
                builder.build().unwrap()
            };
            harness
                .renderer
                .render_frame(scene.app.world(), &batch, &[])
                .unwrap();
            harness.drain();
        };

        // Advance emitter to total = 500.
        {
            let world = scene.app.world_mut().unwrap();
            let mut clock = world
                .get_mut::<GpuParticleSpawnClock>(scene.bounce)
                .unwrap();
            clock.elapsed_seconds = 5.0;
            clock.total = 500;
            clock.current = 5;
            clock.delta_seconds = 0.016;
        }
        render_raw(&mut harness, &scene);
        let identity = scene
            .app
            .world()
            .get::<GpuParticlePlayback>(scene.bounce)
            .unwrap()
            .generation(GpuParticleDimension::ThreeD)
            .clone();
        let world_id = scene.app.world().id();
        harness.inspect(|gpu| {
            assert_eq!(gpu.emitters[&scene.bounce].committed_total, Some(500));
        });

        // Rewind while paused (playing = false, total = 100, current = 0).
        {
            let world = scene.app.world_mut().unwrap();
            world
                .get_mut::<GpuParticlePlayback>(scene.bounce)
                .unwrap()
                .pause();
            let mut clock = world
                .get_mut::<GpuParticleSpawnClock>(scene.bounce)
                .unwrap();
            clock.elapsed_seconds = 1.0;
            clock.total = 100;
            clock.current = 0;
            clock.delta_seconds = 0.016;
        }
        render_raw(&mut harness, &scene);
        {
            let state = harness.probe.0.lock().unwrap();
            let emitter = &state.device.gpu.as_ref().unwrap().emitters[&scene.bounce];
            assert_eq!(emitter.committed_total, Some(100));
            assert!(emitter.clock.committed.is_none());
            assert!(!emitter.rewind_reset);
            assert_eq!(
                state.cursors.baseline(world_id, scene.bounce, &identity),
                100
            );
        }

        // Resume at total = 102, current = 2 -> cursor baseline is 100 (2 births, NOT 102).
        {
            let world = scene.app.world_mut().unwrap();
            world
                .get_mut::<GpuParticlePlayback>(scene.bounce)
                .unwrap()
                .play();
            let mut clock = world
                .get_mut::<GpuParticleSpawnClock>(scene.bounce)
                .unwrap();
            clock.elapsed_seconds = 1.016;
            clock.total = 102;
            clock.current = 2;
            clock.delta_seconds = 0.016;
        }
        let baseline_before_resume =
            harness
                .probe
                .0
                .lock()
                .unwrap()
                .cursors
                .baseline(world_id, scene.bounce, &identity);
        assert_eq!(baseline_before_resume, 100);
        assert_eq!(102u32.wrapping_sub(baseline_before_resume), 2);
        render_raw(&mut harness, &scene);
        harness.inspect(|gpu| {
            let emitter = &gpu.emitters[&scene.bounce];
            assert_eq!(emitter.committed_total, Some(102));
            assert_eq!(emitter.clock.committed.unwrap().1, 1.016);
        });

        // Zero-dt rewind while playing must also retain cursor = 40 without bursting on resume.
        {
            let world = scene.app.world_mut().unwrap();
            let mut clock = world
                .get_mut::<GpuParticleSpawnClock>(scene.bounce)
                .unwrap();
            clock.elapsed_seconds = 0.4;
            clock.total = 40;
            clock.current = 0;
            clock.delta_seconds = 0.0;
        }
        render_raw(&mut harness, &scene);
        {
            let state = harness.probe.0.lock().unwrap();
            let emitter = &state.device.gpu.as_ref().unwrap().emitters[&scene.bounce];
            assert_eq!(emitter.committed_total, Some(40));
            assert!(emitter.clock.committed.is_none());
            assert_eq!(
                state.cursors.baseline(world_id, scene.bounce, &identity),
                40
            );
        }

        // Capacity resize combined with paused rewind must also record rewind baseline = 20.
        {
            let world = scene.app.world_mut().unwrap();
            world
                .get_mut::<GpuParticlePlayback>(scene.bounce)
                .unwrap()
                .pause();
            world
                .get_mut::<GpuParticleEmitter3d>(scene.bounce)
                .unwrap()
                .max_particles = 128;
            let mut clock = world
                .get_mut::<GpuParticleSpawnClock>(scene.bounce)
                .unwrap();
            clock.elapsed_seconds = 0.2;
            clock.total = 20;
            clock.current = 0;
            clock.delta_seconds = 0.016;
        }
        render_raw(&mut harness, &scene);
        {
            let state = harness.probe.0.lock().unwrap();
            let emitter = &state.device.gpu.as_ref().unwrap().emitters[&scene.bounce];
            assert_eq!(emitter.capacity, 128);
            assert_eq!(emitter.committed_total, Some(20));
            assert!(emitter.clock.committed.is_none());
            assert!(!emitter.rewind_reset);
            assert_eq!(
                state.cursors.baseline(world_id, scene.bounce, &identity),
                20
            );
        }
    }

    #[test]
    fn u32_wraparound_rewind_check_and_submission_cleanup() {
        let mut harness = Harness::noop();
        let mut scene = small_scene();
        let mesh = MeshAsset::from_streams(
            vec![Vec3::ZERO, Vec3::X, Vec3::Y],
            Indices::U32(vec![0, 1, 2]),
            MeshAttributes::default(),
            MeshTopology::TriangleList,
            vec![nara_asset::model::SubMeshRange {
                first_index: 0,
                index_count: 3,
            }],
        )
        .unwrap();
        {
            let world = scene.app.world_mut().unwrap();
            world
                .get_mut::<GpuParticleEmitter3d>(scene.bounce)
                .unwrap()
                .renderer = GpuParticleRenderer3d::Mesh;
            world.entity_mut(scene.bounce).insert(GpuParticleMesh3d(
                nara_asset::AssetSlot::inline(Arc::new(mesh)),
            ));
        }
        assert_eq!(harness.draw(&mut scene, 4 << 20), 1);
        assert!(harness.probe.1.lock().unwrap()[0]);
        harness.drain();
        // P2-2: completed submissions must clear transient draws and resolved meshes.
        {
            let state = harness.probe.0.lock().unwrap();
            assert!(state.device.draws.is_empty());
            assert!(state.device.resolved_meshes.is_empty());
        }

        // P2-3: modular wraparound check distinguishes u32::MAX -> 0 advance from rewind.
        {
            let mut state = harness.probe.0.lock().unwrap();
            let emitter = state
                .device
                .gpu
                .as_mut()
                .unwrap()
                .emitters
                .get_mut(&scene.bounce)
                .unwrap();
            emitter.clock.committed = Some((1, 1.0));
            emitter.committed_total = Some(u32::MAX - 1);
            let mut forward = GpuParticleSpawnClock::default();
            forward.elapsed_seconds = 1.016;
            forward.delta_seconds = 0.016;
            forward.total = 1;
            forward.current = 3;
            assert!(!emitter.needs_rewind_reset(&forward));
            assert_eq!(forward.total.wrapping_sub(forward.current), u32::MAX - 1);

            emitter.committed_total = Some(1);
            let mut backward = GpuParticleSpawnClock::default();
            backward.elapsed_seconds = 1.016;
            backward.delta_seconds = 0.016;
            backward.total = u32::MAX - 1;
            backward.current = 0;
            assert!(emitter.needs_rewind_reset(&backward));
        }
    }
}

mod gpu_particles_budget {
    use super::*;

    #[test]
    #[ignore = "requires a native Vulkan adapter"]
    fn persistent_pool_retires_at_zero_and_rebuilds() {
        let mut harness = Harness::new();
        let mut scene = single();
        let desktop = RenderMemoryBudget::desktop().resolved_vfx_gpu_budget_bytes();
        scene
            .app
            .world_mut()
            .unwrap()
            .entity_mut(scene.bounce)
            .insert(crate::GpuParticleTrail3d {
                max_trails: 64,
                samples_per_trail: 4,
                ..Default::default()
            });
        assert_eq!(harness.draw(&mut scene, desktop), 2);
        harness.inspect(|gpu| assert!(gpu.emitters[&scene.bounce].trail.is_some()));
        assert_eq!(harness.draw(&mut scene, 0), 0);
        harness.drain();
        harness.inspect(|gpu| {
            assert!(gpu.emitters.is_empty() && gpu.events.is_empty() && gpu.fields.is_none());
            assert_eq!(gpu.budget.used(), 0);
        });
        assert_eq!(harness.draw(&mut scene, desktop), 2);
    }

    #[test]
    #[ignore = "requires a native Vulkan adapter"]
    fn cold_zero_and_tiny_limits_skip_fields_then_recover() {
        for limit in [0, 1, interactions::FieldsGpu::MIN_BYTES - 1] {
            let mut harness = Harness::new();
            let mut scene = single();
            assert_eq!(harness.draw(&mut scene, limit), 0);
            harness.inspect(|gpu| {
                assert!(gpu.fields.is_none());
                assert_eq!(gpu.budget.used(), 0);
            });
            assert_eq!(harness.draw(&mut scene, 4 << 20), 1);
        }
    }

    #[test]
    #[ignore = "requires a native Vulkan adapter"]
    fn same_epoch_switch_keeps_outstanding_world_charges() {
        let mut harness = Harness::new();
        let mut a = single();
        let mut b = single();
        let limit = 4 << 20;
        assert_eq!(harness.draw(&mut a, limit), 1);
        // Pin the same reservation a queue ticket holds so this stays deterministic
        // even on drivers which complete the previous frame during the next submit.
        let ticket = harness.inspect(|gpu| gpu.budget.reserve(gpu.available()).unwrap());
        let cap = ticket.bytes();
        assert_eq!(harness.draw(&mut b, cap), 0);
        harness.drain();
        harness.inspect(|gpu| assert_eq!(gpu.budget.used(), cap));
        drop(ticket);
        harness.inspect(|gpu| assert_eq!(gpu.budget.used(), 0));
        assert_eq!(harness.draw(&mut b, cap), 1);
    }

    #[test]
    #[ignore = "requires a native Vulkan adapter"]
    fn visible_admission_evicts_the_hidden_pool_immediately() {
        let mut harness = Harness::new();
        let mut scene = BounceScene::new(MsaaSamples::Off, Vec3::ZERO);
        let world = scene.app.world_mut().unwrap();
        let mut first = world.get_mut::<GpuParticleEmitter3d>(scene.bounce).unwrap();
        first.max_particles = 26_000;
        first.collision_camera = None;
        world
            .entity_mut(scene.through)
            .insert(RenderLayers::layer(3));
        assert_eq!(harness.draw(&mut scene, 4 << 20), 1);
        harness.drain();
        harness.inspect(|gpu| assert!(gpu.budget.used() > 2 << 20));
        let world = scene.app.world_mut().unwrap();
        world
            .entity_mut(scene.bounce)
            .insert(RenderLayers::layer(3));
        world.entity_mut(scene.through).remove::<RenderLayers>();
        assert_eq!(harness.draw(&mut scene, 4 << 20), 1);
        harness.inspect(|gpu| {
            assert!(!gpu.emitters.contains_key(&scene.bounce));
            assert!(!gpu.events.contains_key(&scene.bounce));
            assert!(gpu.emitters.contains_key(&scene.through));
            assert!(gpu.budget.used() <= 4 << 20);
        });
    }

    #[test]
    #[ignore = "requires a native Vulkan adapter"]
    fn orphaned_events_do_not_evict_a_hidden_sibling() {
        let mut harness = Harness::new();
        let mut scene = BounceScene::new(MsaaSamples::Off, Vec3::ZERO);
        let world = scene.app.world_mut().unwrap();
        world
            .get_mut::<GpuParticleEmitter3d>(scene.bounce)
            .unwrap()
            .collision_camera = None;
        world
            .entity_mut(scene.bounce)
            .insert(crate::ParticleInteractions3d {
                sub_emitters: vec![crate::SubEmitterRule3d {
                    trigger: crate::SubEmitterTrigger3d::OnDeath,
                    emitter: 0,
                    spawn_count: 1,
                    cooldown: 0.,
                }],
                ..Default::default()
            });
        assert_eq!(harness.draw(&mut scene, 8 << 20), 2);
        harness.drain();
        let cap = harness.inspect(|gpu| {
            assert_eq!(gpu.events[&scene.bounce].capacity, 4096);
            interactions::FieldsGpu::MIN_BYTES
                + gpu.emitters[&scene.through].resident_bytes().unwrap()
                + EventQueue::bytes(0)
        });
        let world = scene.app.world_mut().unwrap();
        world.despawn(scene.bounce);
        world
            .entity_mut(scene.through)
            .insert(RenderLayers::layer(3));
        harness.draw(&mut scene, cap);
        harness.inspect(|gpu| {
            assert!(gpu.emitters.contains_key(&scene.through));
            assert!(!gpu.events.contains_key(&scene.bounce));
            assert_eq!(gpu.budget.used(), cap);
        });
    }

    #[test]
    #[ignore = "requires a native Vulkan adapter"]
    fn collision_history_respects_one_mib_at_1080p() {
        let mut harness = Harness::new();
        let mut scene = BounceScene::new(MsaaSamples::Off, Vec3::ZERO);
        let world = scene.app.world_mut().unwrap();
        world.despawn(scene.through);
        world
            .get_mut::<GpuParticleEmitter3d>(scene.bounce)
            .unwrap()
            .max_particles = 32;
        let extent = Extent2d::new(1920, 1080).unwrap();
        scene.images[0] = RenderImagePacket::new(scene.images[0].image(), extent).unwrap();
        let mut views = ExtractedViews::default();
        for mut view in scene.views.as_slice().iter().copied() {
            if view.target == RenderTarget::Image(scene.images[0].image()) {
                view.viewport = ViewportRect::from_extent(extent).unwrap();
            }
            views.push(view);
        }
        scene.views = views;
        assert_eq!(harness.draw(&mut scene, 1 << 20), 1);
        harness.inspect(|gpu| {
            assert_eq!(gpu.collision.resident_bytes(), 0);
            assert!(gpu.budget.used() <= 1 << 20);
        });
        assert_eq!(harness.draw(&mut scene, 16 << 20), 1);
        harness.inspect(|gpu| {
            assert_eq!(gpu.collision.resident_bytes(), 1920 * 1080 * 4);
            assert!(gpu.budget.used() >= 1920 * 1080 * 4);
        });
    }

    #[test]
    #[ignore = "requires a native Vulkan adapter"]
    fn compact_mesh_copy_respects_one_mib_and_retries() {
        let mut harness = Harness::new();
        let mut scene = single();
        let world = scene.app.world_mut().unwrap();
        let mut emitter = world.get_mut::<GpuParticleEmitter3d>(scene.bounce).unwrap();
        emitter.max_particles = 32;
        emitter.renderer = GpuParticleRenderer3d::Mesh;
        let mesh = MeshAsset::from_streams(
            vec![Vec3::ZERO, Vec3::X, Vec3::Y],
            Indices::U32([0, 1, 2].repeat(100_001)),
            MeshAttributes::default(),
            MeshTopology::TriangleList,
            vec![nara_asset::model::SubMeshRange {
                first_index: 3,
                index_count: 300_000,
            }],
        )
        .unwrap();
        world
            .entity_mut(scene.bounce)
            .insert(GpuParticleMesh3d(nara_asset::AssetSlot::inline(Arc::new(
                mesh,
            ))));
        assert_eq!(harness.draw(&mut scene, 1 << 20), 1);
        {
            let state = harness.probe.0.lock().unwrap();
            assert!(!harness.probe.1.lock().unwrap()[0]);
            assert!(state.degraded.contains(&scene.bounce));
        }
        harness.inspect(|gpu| {
            assert!(gpu.compact_indices.is_empty());
            assert!(gpu.budget.used() <= 1 << 20);
        });
        assert_eq!(harness.draw(&mut scene, 2 << 20), 1);
        assert!(harness.probe.1.lock().unwrap()[0]);
        harness.inspect(|gpu| {
            assert_eq!(gpu.compact_indices.len(), 1);
            assert!((1_200_000..=2 << 20).contains(&gpu.budget.used()));
        });
    }

    #[test]
    #[ignore = "requires a native Vulkan adapter"]
    fn nonzero_shrink_preserves_the_nearer_visible_pool_and_its_identity() {
        let mut harness = Harness::new();
        let mut scene = BounceScene::new(MsaaSamples::Off, Vec3::ZERO);
        let world = scene.app.world_mut().unwrap();
        world
            .get_mut::<GpuParticleEmitter3d>(scene.bounce)
            .unwrap()
            .collision_camera = None;
        world
            .get_mut::<Transform>(scene.bounce)
            .unwrap()
            .translation
            .z = -5.;
        assert_eq!(harness.draw(&mut scene, 8 << 20), 2);
        let kept = harness.inspect(|gpu| {
            gpu.emitters[&scene.through]
                .storage
                .particles
                .0
                .allocation_id()
                .unwrap()
        });
        for _ in 0..2 {
            assert_eq!(harness.draw(&mut scene, 2 << 20), 1);
            harness.drain();
            harness.inspect(|gpu| {
                assert!(gpu.budget.used() <= 2 << 20);
                assert!(!gpu.emitters.contains_key(&scene.bounce));
                assert_eq!(
                    gpu.emitters[&scene.through]
                        .storage
                        .particles
                        .0
                        .allocation_id(),
                    Some(kept)
                );
            });
        }
    }
}

#[test]
fn restricted_particle_initialization_fails_before_shader_layout_or_field_allocation() {
    for (buffers, bindings) in [(1, 32), (2, 32), (8, 8), (8, 20)] {
        let (device, _) = wgpu::Device::noop(&wgpu::DeviceDescriptor {
            required_limits: wgpu::Limits {
                max_storage_buffers_per_shader_stage: buffers,
                max_storage_buffers_in_vertex_stage: buffers,
                max_storage_buffers_in_fragment_stage: buffers,
                max_bindings_per_bind_group: bindings,
                ..Default::default()
            },
            ..Default::default()
        });
        assert_eq!(
            device.limits().max_storage_buffers_per_shader_stage,
            buffers
        );
        assert!(matches!(
            DeviceParticles::admit_visible(None, (&device).into(), &[]),
            Err(WgpuRenderError::PipelineRequirements { .. })
        ));
        if bindings == 8 {
            assert!(matches!(
                DeviceParticles::admit_draw_group((&device).into(), &draw_entries(false)),
                Err(WgpuRenderError::PipelineRequirements { .. })
            ));
        }
    }
}

#[test]
fn restricted_storage_rejects_large_emitter_before_allocation() {
    let emitter = GpuParticleEmitter3d {
        max_particles: 16_384,
        ..Default::default()
    };
    for (limits, expected) in [
        (
            wgpu::Limits {
                max_storage_buffer_binding_size: 1 << 20,
                ..Default::default()
            },
            "particle storage buffer exceeds device max_storage_buffer_binding_size",
        ),
        (
            wgpu::Limits {
                max_buffer_size: 1 << 20,
                ..Default::default()
            },
            "particle storage buffer exceeds device max_buffer_size",
        ),
    ] {
        let (device, _) = wgpu::Device::noop(&wgpu::DeviceDescriptor {
            required_limits: limits,
            ..Default::default()
        });
        let limits = device.limits();
        assert!(matches!(
            EmitterGpu::checked_storage_sizes(emitter.capacity(), &limits),
            Err(WgpuRenderError::Capacity(message)) if message == expected
        ));
        assert!(EmitterGpu::checked_storage_sizes(8192, &limits).is_ok());
    }
}

#[test]
fn emission_consumption_survives_eviction_abort_and_cache_reset() {
    let mut particles = GpuParticles::default();
    let mut world = World::new();
    let e = world.spawn_empty().id();
    let id = world.id();
    let generation = Arc::new(());
    let births = |state: &GpuParticles, total: u32| {
        total.wrapping_sub(state.cursors.baseline(id, e, &generation))
    };
    assert_eq!(births(&particles, 100), 100);
    particles
        .cursors
        .commit(id, e, &generation, 100, SimulationCommit::Noop);
    assert_eq!(births(&particles, 104), 104);
    particles
        .cursors
        .commit(id, e, &generation, 104, SimulationCommit::Step);
    particles.clear_caches();
    assert_eq!(births(&particles, 104), 0);
    assert_eq!(births(&particles, 113), 9);
    assert_eq!(
        particles
            .cursors
            .baseline(World::new().id(), e, &generation),
        0
    );
    let restart = Arc::new(());
    assert_eq!(particles.cursors.baseline(id, e, &restart), 0);
    particles
        .cursors
        .commit(id, e, &restart, 100, SimulationCommit::ResetAndStep);
    assert_eq!(particles.cursors.baseline(id, e, &restart), 100);
}

#[test]
fn shared_queue_excludes_foreign_resizes_and_retires_only_on_commit() {
    let owner = RenderTarget::PrimaryWindow;
    let other = RenderTarget::Image(RenderImage2d::allocate_handle().unwrap());
    let buffers = std::array::from_fn(|_| {
        PoolBuffer(ResidentBuffer::new(LABEL, wgpu::BufferUsages::STORAGE).unwrap())
    });
    let mut queue = EventQueue::unpublished(buffers, 0, owner);
    assert!(!queue.resizable_by(other));
    assert!(queue.settle_target(owner, true));
    assert!(queue.finish_submission(true));
    queue.owner = Some(owner);
    assert!(!queue.resizable_by(other));
    assert!(queue.resizable_by(owner));
    assert!(queue.settle_target(owner, true));
    assert!(queue.finish_submission(true));
    assert!(queue.resizable_by(other));
    let budget = GpuByteBudget::new(EventQueue::bytes(4096));
    let old = budget.reserve(EventQueue::bytes(0)).unwrap();
    assert!(!fits(&budget, EventQueue::bytes(4096)));
    queue.lifetime.retire_for = Some(owner);
    assert!(queue.settle_target(owner, false));
    queue.lifetime.retire_for = Some(owner);
    assert!(queue.settle_target(other, true));
    assert!(!queue.settle_target(owner, true));
    // Aborting the non-resetting owner must preserve a foreign target's reset flag.
    queue.owner = Some(owner);
    queue.reset = true;
    queue.reset_by = Some(other);
    assert!(queue.settle_target(owner, false));
    assert_eq!(queue.owner, None);
    assert!(queue.reset);
    assert_eq!(queue.reset_by, Some(other));
    assert!(queue.settle_target(other, false));
    assert!(!queue.reset);
    assert_eq!(queue.reset_by, None);
    drop(old);
    assert!(fits(&budget, EventQueue::bytes(4096)));
}

#[test]
fn optional_collision_uniform_cannot_consume_reserved_base_bytes() {
    let base =
        EmitterGpu::storage_bytes(32).unwrap() + EventQueue::bytes(0) + size_of::<Params>() as u64;
    let depth = 64 * 64 * 4;
    let budget = GpuByteBudget::new(base + depth);
    let _history = budget.reserve(depth).unwrap();
    assert!(!fits(&budget, base + size_of::<Params>() as u64));
    assert!(fits(&budget, base));
    let _simulation = budget.reserve(base).unwrap();
    assert!(!fits(&budget, 1));
}
