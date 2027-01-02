use std::{cell::RefCell, rc::Rc, sync::Arc, time::Duration};

use nara_animation::MeshSkin3d;
use nara_app::{App, FixedTime};
use nara_asset::{
    AssetPlugin,
    model::{
        MeshAsset, MeshAttributes, MeshMorphTarget, MorphDelta3d, SkeletonAsset, SkeletonJoint,
        VertexSkin,
    },
};
use nara_core::{Affine3A, Mat4, Quat, Vec2, Vec3, Vec4};
use nara_ecs::{Entity, World};
use nara_render_3d::{
    Camera, CameraLightingCut3d, CameraProjection, Gpu3dPass, Mesh3d, MotionVectors3d, MsaaSamples,
    MultiMesh3d, MultiMesh3dInstance, MultiMesh3dInstances, Render3dCorePlugin, Render3dShared,
    RenderFeature3d, RenderFeature3dPrepare, RenderLayers, SkinnedMesh, StandardMaterial,
    TemporalJitter3d, ViewJitter3d, ViewJitters3d, geometry, halton_2_3,
};
#[cfg(feature = "shader-reflect")]
use nara_render_3d::{Material3dOptions, MaterialLayoutTier, ShaderMaterial3d};
use nara_render_core::{
    Extent2d, ExtractedView, RenderFrameTarget, RenderImage2d, RenderImagePacket,
    RenderImageTargets, RenderPlugin, RenderTarget, RenderViewId, ViewLoadOp, ViewMapping3d,
    ViewportRect,
    gpu::{
        GpuWorkStatus, GraphPass, PooledTextureDescriptor, PostProcessPass, PostProcessStage,
        RenderFrameOutput, RenderPassContext, RenderPassRegistry, Renderer, ViewFrameContext3d,
        WgpuRenderError, begin_color_pass,
    },
    graph::PassId,
};
use nara_render_host::{
    OffscreenRunner, OffscreenRunnerBuilder, OffscreenRunnerConfig, OffscreenRunnerError,
    render_offscreen_frame, write_rgba8_png,
};
use nara_scene::spatial::{MorphWeights3d, SpatialPlugin, Transform};

#[cfg(feature = "shader-reflect")]
#[path = "material_parameters.rs"]
mod material_parameters;
#[cfg(feature = "shader-reflect")]
#[path = "multi_skin.rs"]
mod multi_skin;
#[path = "multimesh_lod.rs"]
mod multimesh_lod;
#[cfg(feature = "shader-reflect")]
#[path = "opaque_mrt.rs"]
mod opaque_mrt;
#[path = "origin_domains.rs"]
mod origin_domains;

// One binary16 spacing at the expected magnitude, including the subnormal interval.
#[track_caller]
fn assert_half(actual: f32, expected: f32) {
    let exponent = ((expected.abs().to_bits() >> 23) as i32 - 127).max(-14);
    let ulp = 2.0_f32.powi(exponent - 10);
    assert!(
        (actual - expected).abs() <= ulp,
        "{actual} vs {expected} (ULP {ulp})"
    );
}

const EXTENT: Extent2d = Extent2d {
    width: 128,
    height: 96,
};
const STEP: Duration = FixedTime::DEFAULT_TIMESTEP;
const ORTHO: CameraProjection = CameraProjection::Orthographic {
    zoom: 1.0,
    height: 4.0,
    near: 0.1,
    far: 60.0,
};
const PERSPECTIVE: CameraProjection = CameraProjection::Perspective {
    fov_y: 1.0,
    near: 0.1,
    far: Some(150.0),
};
const VELOCITY: PassId = PassId(Render3dShared::VELOCITY_LABEL);

#[derive(Clone, Copy)]
struct Observed {
    view: ExtractedView,
    metadata: ViewFrameContext3d,
    jitter: Option<ViewJitter3d>,
}

#[derive(Default)]
struct Observations {
    views: Vec<Observed>,
    reject_frame: bool,
    write_history: bool,
    history_valid: Option<bool>,
    capture_color: bool,
    capture_normals: bool,
    capture_reflectance: bool,
}

struct Probe {
    buffer: wgpu::Buffer,
    row: u32,
    observations: Rc<RefCell<Observations>>,
    jitters: ViewJitters3d,
}

impl PostProcessPass for Probe {
    fn render_domain(&self) -> Option<nara_render_core::gpu::RenderDomain> {
        Some(nara_render_core::gpu::RenderDomain::Display)
    }
    fn required_view_transients(&self) -> &[&'static str] {
        if self.observations.borrow().capture_reflectance {
            return &[
                Render3dShared::VELOCITY_LABEL,
                Render3dShared::DEPTH_LABEL,
                Render3dShared::NORMAL_LABEL,
                Render3dShared::SSR_SURFACE_LABEL,
            ];
        }
        &[
            Render3dShared::VELOCITY_LABEL,
            Render3dShared::DEPTH_LABEL,
            Render3dShared::NORMAL_LABEL,
        ]
    }

    fn record(
        &mut self,
        context: &mut RenderPassContext<'_>,
        graph: GraphPass<'_>,
    ) -> Result<(), WgpuRenderError> {
        let velocity = graph.read(1)?.texture.unwrap();
        let depth = graph.read(2)?.texture.unwrap();
        let normal = graph.read(3)?.texture.unwrap();
        assert_eq!(velocity.format(), wgpu::TextureFormat::Rgba16Float);
        assert_eq!(
            velocity.usage(),
            wgpu::TextureUsages::RENDER_ATTACHMENT
                | wgpu::TextureUsages::TEXTURE_BINDING
                | wgpu::TextureUsages::COPY_SRC
        );
        assert_eq!(velocity.sample_count(), 1);
        assert_eq!(velocity.size(), depth.size());
        assert_eq!(velocity.size(), normal.size());
        assert_eq!(
            (velocity.width(), velocity.height()),
            (EXTENT.width, EXTENT.height)
        );
        let mut observed = self.observations.borrow_mut();
        observed.views = context
            .frame
            .views()
            .iter()
            .filter_map(|view| {
                Some(Observed {
                    view: *view,
                    metadata: *context.view_frame_context_3d(view.id)?,
                    jitter: self.jitters.get(view.id),
                })
            })
            .collect();
        if std::mem::take(&mut observed.reject_frame) {
            return Err(WgpuRenderError::InvalidTarget("motion test rejected frame"));
        }
        observed.history_valid = None;
        if observed.write_history
            && let Some(view) = observed.views.first()
        {
            let descriptor =
                PooledTextureDescriptor::target(EXTENT, wgpu::TextureFormat::Rgba16Float);
            let pair = context.acquire_persistent_texture(
                view.view.id,
                "test.motion_history",
                descriptor,
                false,
            )?;
            observed.history_valid = Some(pair.history_valid);
            let current = pair.current.clone();
            drop(begin_color_pass(
                context.encoder,
                &current,
                "motion history test write",
                wgpu::LoadOp::Clear(wgpu::Color::BLACK),
            ));
        }
        for (index, texture) in [velocity, depth].into_iter().enumerate() {
            context.encoder.copy_texture_to_buffer(
                texture.as_image_copy(),
                wgpu::TexelCopyBufferInfo {
                    buffer: &self.buffer,
                    layout: wgpu::TexelCopyBufferLayout {
                        offset: 2 * u64::from(self.row) * u64::from(EXTENT.height) * index as u64,
                        bytes_per_row: Some(if index == 0 { 2 * self.row } else { self.row }),
                        rows_per_image: None,
                    },
                },
                texture.size(),
            );
        }
        if observed.capture_color {
            let color = graph.read(0)?.texture.unwrap();
            assert_eq!(color.format(), wgpu::TextureFormat::Rgba16Float);
            context.encoder.copy_texture_to_buffer(
                color.as_image_copy(),
                wgpu::TexelCopyBufferInfo {
                    buffer: &self.buffer,
                    layout: wgpu::TexelCopyBufferLayout {
                        offset: 3 * u64::from(self.row) * u64::from(EXTENT.height),
                        bytes_per_row: Some(2 * self.row),
                        rows_per_image: None,
                    },
                },
                color.size(),
            );
        }
        if observed.capture_normals {
            assert_eq!(normal.format(), wgpu::TextureFormat::Rgba16Float);
            context.encoder.copy_texture_to_buffer(
                normal.as_image_copy(),
                wgpu::TexelCopyBufferInfo {
                    buffer: &self.buffer,
                    layout: wgpu::TexelCopyBufferLayout {
                        offset: 5 * u64::from(self.row) * u64::from(EXTENT.height),
                        bytes_per_row: Some(2 * self.row),
                        rows_per_image: None,
                    },
                },
                normal.size(),
            );
        }
        if observed.capture_reflectance {
            let normal = graph.read(4)?.texture.unwrap();
            assert_eq!(normal.format(), wgpu::TextureFormat::Rgba16Float);
            context.encoder.copy_texture_to_buffer(
                normal.as_image_copy(),
                wgpu::TexelCopyBufferInfo {
                    buffer: &self.buffer,
                    layout: wgpu::TexelCopyBufferLayout {
                        offset: 7 * u64::from(self.row) * u64::from(EXTENT.height),
                        bytes_per_row: Some(2 * self.row),
                        rows_per_image: None,
                    },
                },
                normal.size(),
            );
        }
        drop(begin_color_pass(
            context.encoder,
            context.target.view,
            "motion readback",
            wgpu::LoadOp::Clear(wgpu::Color::BLACK),
        ));
        Ok(())
    }
}

struct Fixture {
    builder: OffscreenRunnerBuilder,
    image: RenderImagePacket,
    buffer: wgpu::Buffer,
    row: u32,
    observations: Rc<RefCell<Observations>>,
}

impl Fixture {
    fn new() -> Self {
        Self::with_config(OffscreenRunnerConfig::default())
    }

    fn with_config(config: OffscreenRunnerConfig) -> Self {
        Self::with_probe(config, PostProcessStage::AfterToneMapping)
    }

    fn with_probe(config: OffscreenRunnerConfig, stage: PostProcessStage) -> Self {
        let gpu = crate::offscreen_gpu();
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
            "Motion vector tests on {} ({:?})",
            adapter.name, adapter.backend
        );
        let row = (EXTENT.width * 4).next_multiple_of(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT);
        let buffer = gpu.device().create_buffer(&wgpu::BufferDescriptor {
            label: Some("test motion readback"),
            size: 9 * u64::from(row) * u64::from(EXTENT.height),
            usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
            mapped_at_creation: false,
        });
        let mut app = App::new();
        app.add_plugins((
            AssetPlugin,
            SpatialPlugin,
            RenderPlugin::default(),
            Render3dCorePlugin,
            nara_vfx_3d::Vfx3dSimulationPlugin,
            nara_vfx_3d::Vfx3dRenderPlugin,
            nara_post_process_3d::PostProcess3dPlugin,
        ))
        .unwrap();
        let mut builder = OffscreenRunner::builder(gpu, app, EXTENT, config).unwrap();
        let image = builder.primary_image();
        let observations = Rc::new(RefCell::new(Observations::default()));
        let world = builder.app_mut().world_mut().unwrap();
        let jitters = world.resource::<ViewJitters3d>().clone();
        world
            .non_send_mut::<RenderPassRegistry>()
            .register_post_process(
                PassId("test.motion_readback"),
                stage,
                Probe {
                    buffer: buffer.clone(),
                    row,
                    observations: Rc::clone(&observations),
                    jitters,
                },
            )
            .unwrap();
        Self {
            builder,
            image,
            buffer,
            row,
            observations,
        }
    }

    fn world(&mut self) -> &mut World {
        self.builder.app_mut().world_mut().unwrap()
    }

    fn start(self) -> Harness {
        Harness {
            runner: self.builder.start().unwrap(),
            image: self.image,
            buffer: self.buffer,
            row: self.row,
            observations: self.observations,
        }
    }

    fn camera(
        &mut self,
        samples: MsaaSamples,
        projection: CameraProjection,
        pose: Transform,
    ) -> Entity {
        let camera = Camera {
            pipeline: nara_render_data::CameraPipeline::Pbr3d(
                nara_render_data::Pbr3dCameraConfig {
                    msaa: samples,
                    ..Default::default()
                },
            ),

            projection,
            target: RenderTarget::Image(self.image.image()),
            ..Camera::pbr_3d()
        };
        self.world()
            .spawn((camera, pose, MotionVectors3d { enabled: true }))
            .id()
    }
}

struct Harness {
    runner: OffscreenRunner,
    image: RenderImagePacket,
    buffer: wgpu::Buffer,
    row: u32,
    observations: Rc<RefCell<Observations>>,
}

impl Harness {
    fn change(&mut self, operation: impl FnOnce(&mut World)) {
        let outcome = self
            .runner
            .runtime_mut()
            .with_driver_scope(|scope| scope.with_world_mut(operation))
            .unwrap();
        assert!(outcome.post_operation_fault.is_none());
    }

    fn frame(&mut self) -> RenderFrameOutput {
        self.runner.step(STEP).unwrap()
    }

    fn observe(&self, camera: Entity) -> Observed {
        *self
            .observations
            .borrow()
            .views
            .iter()
            .find(|sample| sample.view.camera_entity == camera)
            .unwrap()
    }

    fn target(&self) -> RenderFrameTarget {
        RenderFrameTarget::Image(self.image)
    }

    fn jitter(&self, view: RenderViewId) -> Option<ViewJitter3d> {
        self.runner
            .runtime()
            .world()
            .resource::<ViewJitters3d>()
            .get(view)
    }

    fn readback(&self) -> Pixels {
        let slice = self.buffer.slice(..);
        let (ready, mapped) = std::sync::mpsc::channel();
        slice.map_async(wgpu::MapMode::Read, move |result| {
            ready.send(result).unwrap()
        });
        self.runner
            .renderer()
            .context()
            .device()
            .poll(wgpu::PollType::wait_indefinitely())
            .unwrap();
        mapped
            .recv_timeout(Duration::from_secs(10))
            .unwrap()
            .unwrap();
        let data = slice.get_mapped_range().unwrap();
        let (velocity, tail) = data.split_at((2 * self.row * EXTENT.height) as usize);
        let (depth, tail) = tail.split_at(velocity.len() / 2);
        let (color, tail) = tail.split_at(velocity.len());
        let (normal, reflectance) = tail.split_at(velocity.len());
        let texels = |plane: &[u8]| -> Vec<[u8; 4]> {
            plane
                .chunks_exact(self.row as usize)
                .flat_map(|row| {
                    row[..EXTENT.width as usize * 4]
                        .as_chunks::<4>()
                        .0
                        .iter()
                        .copied()
                })
                .collect()
        };

        let depth = texels(depth).into_iter().map(f32::from_le_bytes).collect();
        let rgba = |plane: &[u8]| -> Vec<[f32; 4]> {
            plane
                .chunks_exact(2 * self.row as usize)
                .flat_map(|row| row[..EXTENT.width as usize * 8].as_chunks::<8>().0)
                .map(|&[r0, r1, g0, g1, b0, b1, a0, a1]| {
                    [
                        half([r0, r1]),
                        half([g0, g1]),
                        half([b0, b1]),
                        half([a0, a1]),
                    ]
                })
                .collect()
        };
        let observed = self.observations.borrow();
        let motion = rgba(velocity);
        let velocity = motion
            .iter()
            .copied()
            .map(|[x, y, _, _]| Vec2::new(x, y))
            .collect();
        let color = observed.capture_color.then(|| rgba(color));
        let reflectance = observed.capture_reflectance.then(|| rgba(reflectance));
        let normal = observed.capture_normals.then(|| rgba(normal));
        drop(data);
        self.buffer.unmap();
        Pixels {
            reflectance,
            motion,
            velocity,
            depth,
            color,
            normal,
        }
    }
}

fn half(bytes: [u8; 2]) -> f32 {
    let value = u16::from_le_bytes(bytes);
    let sign = if value & 0x8000 == 0 { 1.0 } else { -1.0 };
    let fraction = f32::from(value & 0x03ff);
    let exponent = i32::from((value >> 10) & 0x1f);
    sign * match exponent {
        0 => fraction * 2.0_f32.powi(-24),
        31 if fraction == 0.0 => f32::INFINITY,
        31 => f32::NAN,
        _ => (1.0 + fraction / 1024.0) * 2.0_f32.powi(exponent - 15),
    }
}

struct Pixels {
    reflectance: Option<Vec<[f32; 4]>>,
    motion: Vec<[f32; 4]>,
    velocity: Vec<Vec2>,
    depth: Vec<f32>,
    color: Option<Vec<[f32; 4]>>,
    normal: Option<Vec<[f32; 4]>>,
}

impl Pixels {
    fn at(&self, x: u32, y: u32) -> (Vec2, f32) {
        let index = (y * EXTENT.width + x) as usize;
        (self.velocity[index], self.depth[index])
    }

    fn assert_all_zero(&self) {
        assert!(self.velocity.iter().all(|&value| value == Vec2::ZERO));
    }

    fn capture(&self, name: &str, samples: MsaaSamples) {
        let Some(directory) = std::env::var_os("NARA_TEST_READBACK_DIR") else {
            return;
        };
        // Red and green encode signed UV motion magnified 4×. Blue marks opaque coverage.
        let rgba: Vec<_> = self
            .velocity
            .iter()
            .zip(&self.depth)
            .flat_map(|(value, &depth)| {
                let byte = |value: f32| ((0.5 + 4.0 * value).clamp(0.0, 1.0) * 255.0).round() as u8;
                [
                    byte(value.x),
                    byte(value.y),
                    if depth > 0.0 { 192 } else { 32 },
                    255,
                ]
            })
            .collect();
        let path = std::path::PathBuf::from(directory).join(format!("{name}-{samples:?}.png"));
        write_rgba8_png(path, EXTENT.width, EXTENT.height, &rgba).unwrap();
    }
}

fn pixel_ndc(viewport: ViewportRect, x: u32, y: u32) -> Vec2 {
    Vec2::new(
        (x as f32 + 0.5 - viewport.physical_x as f32) / viewport.physical_width as f32 * 2.0 - 1.0,
        1.0 - (y as f32 + 0.5 - viewport.physical_y as f32) / viewport.physical_height as f32 * 2.0,
    )
}

fn uv(clip: Vec4) -> Vec2 {
    (clip.truncate() / clip.w).truncate() * Vec2::new(0.5, -0.5) + 0.5
}

fn projected(mapping: ViewMapping3d, world: Vec3) -> Vec2 {
    uv(mapping.world_to_clip_matrix() * world.extend(1.0))
}

fn assert_velocity(actual: Vec2, expected: Vec2, viewport: ViewportRect) {
    let pixel_error = (actual - expected).abs()
        * Vec2::new(
            viewport.physical_width as f32,
            viewport.physical_height as f32,
        );
    assert!(
        pixel_error.max_element() <= 0.5,
        "got {actual:?}, expected {expected:?} ({pixel_error:?} pixel error)"
    );
}

fn spawn_mesh(world: &mut World, mesh: Arc<MeshAsset>, position: Vec3) -> Entity {
    world
        .spawn((
            Mesh3d::from_mesh(mesh),
            Transform::from_translation(position),
            StandardMaterial::default(),
        ))
        .id()
}

#[test]
#[ignore = "requires native Vulkan"]
fn e19_floating_origin_keeps_motion_taa_lit_color_and_live_gpu_particles() {
    use nara_core::Color;
    use nara_render_3d::{AmbientLight, DirectionalLight, TaaSettings};
    use nara_scene::{FloatingOrigin3d, FloatingOriginSettings3d, WorldOriginOffset3d};
    use nara_vfx_3d::GpuParticleEmitter3d;

    let base = Vec3::X * 50_000.0;
    let render = |rebase: bool| {
        let mut fixture = Fixture::new();
        fixture.observations.borrow_mut().capture_color = true;
        let camera = fixture.camera(MsaaSamples::Off, ORTHO, Transform::from_translation(base));
        let world = fixture.world();
        world.resource_mut::<FloatingOriginSettings3d>().enabled = false;
        world
            .entity_mut(camera)
            .insert((FloatingOrigin3d, TaaSettings::default()));
        world.spawn(AmbientLight {
            color: Color::WHITE,
            intensity: 0.4,
        });
        world.spawn((
            DirectionalLight {
                intensity: 2.0,
                ..Default::default()
            },
            Transform::IDENTITY,
        ));
        let cube = geometry::cuboid(Vec3::ONE).unwrap();
        let wall = spawn_mesh(world, Arc::clone(&cube), base + Vec3::NEG_Z * 4.0);
        world
            .entity_mut(wall)
            .insert(StandardMaterial::matte(Color::rgb(0.1, 0.4, 0.9), 0.65));
        let mesh = nara_asset::allocate_anonymous_handle().unwrap();
        world
            .get_resource_or_init::<nara_asset::Assets<MeshAsset>>()
            .insert(mesh, (*cube).clone());
        world.spawn((
            MultiMesh3d::new(
                mesh,
                MultiMesh3dInstances::new(vec![MultiMesh3dInstance {
                    transform: Affine3A::from_translation(Vec3::new(-1.5, 0.0, -4.0)),
                    ..Default::default()
                }])
                .unwrap(),
            ),
            Transform::from_translation(base),
        ));
        let red = Color::rgb(1.0, 0.03, 0.01);
        world.spawn((
            GpuParticleEmitter3d {
                max_particles: 16,
                spawn_rate: 0.0,
                initial_burst: 1,
                lifetime_range: Vec2::splat(10.0),
                initial_velocity: Vec3::ZERO,
                velocity_spread: Vec3::ZERO,
                gravity: Vec3::ZERO,
                start_size: 0.7,
                end_size: 0.7,
                start_color: red,
                end_color: red,
                ..Default::default()
            },
            Transform::from_translation(base + Vec3::new(1.5, 0.0, -3.0)),
        ));
        let mut harness = fixture.start();
        for _ in 0..10 {
            harness.frame();
        }
        let previous = harness.observe(camera);
        let before = harness.readback();
        harness.change(|world| world.resource_mut::<FloatingOriginSettings3d>().enabled = rebase);
        let frame = harness.frame();
        let current = harness.observe(camera);
        let temporal = current.metadata.temporal;
        assert!(!temporal.reset_geometry);
        assert_eq!(
            temporal.frame_index,
            previous.metadata.temporal.frame_index + 1
        );
        assert_eq!(
            current.jitter.unwrap().previous_pixels,
            previous.jitter.unwrap().current_pixels
        );
        assert_eq!(temporal.prev_origin, if rebase { Vec3::ZERO } else { base });
        assert_eq!(
            temporal.prev_world_to_clip,
            current.view.mapping_3d().unwrap().world_to_clip_matrix()
        );
        assert_eq!(
            harness
                .runner
                .runtime()
                .world()
                .resource::<WorldOriginOffset3d>()
                .generation,
            u64::from(rebase)
        );
        assert!(
            frame
                .report
                .pass_ids(harness.target())
                .contains(&PassId("nara.reconstruct"))
        );
        let work = frame.report.work;
        assert_eq!(work.created_buffer_calls, 0, "{work:?}");
        assert_eq!(work.created_texture_calls, 0, "{work:?}");
        assert_eq!(work.created_geometry_bind_group_calls, 0, "{work:?}");
        assert_eq!(work.created_post_process_bind_group_calls, 0, "{work:?}");
        (before, harness.readback())
    };

    let (_, control) = render(false);
    let (before, after) = render(true);
    for x in [28, 64] {
        assert!(after.at(x, 48).1 > 0.0, "opaque mesh at x={x}");
        let i = (48 * EXTENT.width + x) as usize;
        let motion = after.motion[i];
        assert_eq!(motion[3], 1., "{motion:?}");
        assert_half(motion[2], 3.5_f32.log2());
        assert_eq!(motion, control.motion[i]);
    }
    let max_motion = after
        .velocity
        .iter()
        .map(|v| v.abs().max_element())
        .fold(0.0, f32::max);
    assert!(after.velocity.iter().all(|v| v.is_finite()));
    assert!(max_motion < 1e-6, "maximum UV velocity {max_motion}");

    let rgb = |pixels: &Pixels, x: usize, y: usize| {
        pixels.color.as_ref().unwrap()[y * EXTENT.width as usize + x]
    };
    let lit = rgb(&after, 64, 48);
    assert!(lit[2] > 0.15 && lit[2] > lit[0] * 2.0, "lit cube: {lit:?}");
    let particle = rgb(&after, 100, 48);
    assert!(
        particle[0] > 0.25 && particle[0] > particle[2] * 4.0,
        "live particle: {particle:?}"
    );
    let max_color = control
        .color
        .as_ref()
        .unwrap()
        .iter()
        .zip(after.color.as_ref().unwrap())
        .flat_map(|(a, b)| (0..3).map(|ch| (a[ch] - b[ch]).abs()))
        .fold(0.0, f32::max);
    eprintln!(
        "50 km rebase: max UV motion {max_motion:.8}, max linear RGB difference {max_color:.8}"
    );
    assert!(max_color < 0.002);

    if let Some(directory) = std::env::var_os("NARA_TEST_READBACK_DIR") {
        for (label, pixels) in [
            ("before", &before),
            ("after", &after),
            ("control", &control),
        ] {
            let rgba: Vec<_> = pixels
                .color
                .as_ref()
                .unwrap()
                .iter()
                .flat_map(|pixel| {
                    [0, 1, 2]
                        .map(|ch| (255.0 * pixel[ch].clamp(0.0, 1.0).powf(1.0 / 2.2)).round() as u8)
                        .into_iter()
                        .chain([255])
                })
                .collect();
            let path =
                std::path::PathBuf::from(&directory).join(format!("origin-50km-{label}.png"));
            write_rgba8_png(path, EXTENT.width, EXTENT.height, &rgba).unwrap();
        }
    }
    after.capture("origin-50km-motion", MsaaSamples::Off);
}

#[test]
#[ignore = "requires native Vulkan WGPU"]
#[cfg(feature = "shader-reflect")]
fn multi_mesh_replays_submitted_tint_and_custom_without_pose_uploads() {
    let mut fixture = Fixture::new();
    let camera = fixture.camera(MsaaSamples::Off, ORTHO, Transform::IDENTITY);
    let shader = ShaderMaterial3d::from_wgsl(
        r"
        fn vertex_displace(input: VertexDisplaceInput) -> VertexDisplacement {
            return VertexDisplacement(vec3f(input.instance_color.x, input.instance_custom.y, 0.0),
                input.world_normal, input.world_tangent);
        }",
    )
    .unwrap();
    let center = Vec3::NEG_Z * 4.0;
    let records = [-Vec3::X, Vec3::X].map(|offset| MultiMesh3dInstance {
        transform: Affine3A::from_translation(center + offset),
        color: Vec4::W,
        ..Default::default()
    });
    let entity = fixture
        .world()
        .spawn((
            MultiMesh3d::from_mesh(
                geometry::quad(Vec2::splat(0.9)).unwrap(),
                MultiMesh3dInstances::new(records.to_vec()).unwrap(),
            )
            .with_displacement_margin(0.5),
            shader,
        ))
        .id();
    let mut harness = fixture.start();
    harness.frame();
    harness.frame();
    let mut prior = Vec3::ZERO;
    for offset in [Vec3::X * 0.2, Vec3::Y * 0.3, Vec3::ZERO] {
        harness.change(|world| {
            let mut batch = world.get_mut::<MultiMesh3d>(entity).unwrap();
            batch
                .instances
                .set_colors(1, &[Vec4::W + Vec4::X * offset.x])
                .unwrap();
            batch
                .instances
                .set_custom_ranges(&[(1, &[(Vec4::Y * offset.y).to_array().map(f32::to_bits)])])
                .unwrap();
        });
        harness.frame();
        let metrics = harness
            .runner
            .renderer_mut()
            .passes_mut()
            .view_pass_mut::<Gpu3dPass>(nara_render_core::ViewPipelineId::RENDER_3D)
            .unwrap()
            .multi_mesh_update_metrics();
        assert_eq!(metrics.appearance_upload_bytes, 32);
        assert_eq!(metrics.draw_upload_bytes, 0);
        assert_eq!(metrics.motion_upload_bytes, 0);
        let view = harness.observe(camera).view;
        let mapping = view.mapping_3d().unwrap();
        let point = center + Vec3::X;
        let screen = view.world_to_viewport_3d(point + offset).unwrap();
        let (motion, depth) = harness.readback().at(screen.x as u32, screen.y as u32);
        assert!(depth > 0.0);
        assert_velocity(
            motion,
            projected(mapping, point + offset) - projected(mapping, point + prior),
            view.viewport,
        );
        prior = offset;
    }
}

#[test]
#[ignore = "requires native Vulkan"]
fn multi_mesh_tracks_separate_poses_and_resets_on_count_change_or_teleport() {
    let mut fixture = Fixture::new();
    let camera = fixture.camera(MsaaSamples::Off, ORTHO, Transform::IDENTITY);
    let world = fixture.world();
    world.insert_resource(nara_render_3d::GpuDrivenConfig::new(
        nara_render_3d::GpuDrivenMode::Indirect,
    ));
    let mesh = nara_asset::allocate_anonymous_handle().unwrap();
    world
        .get_resource_or_init::<nara_asset::Assets<MeshAsset>>()
        .insert(mesh, (*geometry::quad(Vec2::splat(0.8)).unwrap()).clone());
    let positions = [Vec3::new(-1.0, 0.0, -3.0), Vec3::new(1.0, 0.0, -4.0)];
    let record = |position| MultiMesh3dInstance {
        transform: Affine3A::from_translation(position),
        ..Default::default()
    };
    let entity = world
        .spawn(MultiMesh3d::new(
            mesh,
            MultiMesh3dInstances::new(positions.map(record).to_vec()).unwrap(),
        ))
        .id();
    let mut harness = fixture.start();
    harness.frame();
    harness.readback().assert_all_zero();
    let moved = [positions[0] + 0.20 * Vec3::X, positions[1] + 0.35 * Vec3::Y];
    harness.change(|world| {
        world
            .get_mut::<MultiMesh3d>(entity)
            .unwrap()
            .instances
            .set_range(0, &moved.map(record))
            .unwrap()
    });
    harness.frame();
    let view = harness.observe(camera).view;
    let mapping = view.mapping_3d().unwrap();
    let at = |pixels: &Pixels, position| {
        let screen = view.world_to_viewport_3d(position).unwrap();
        let (motion, depth) = pixels.at(screen.x as u32, screen.y as u32);
        assert!(depth > 0.0, "instance must write prepass depth");
        motion
    };
    let pixels = harness.readback();
    for (previous, current) in positions.into_iter().zip(moved) {
        assert_velocity(
            at(&pixels, current),
            projected(mapping, current) - projected(mapping, previous),
            view.viewport,
        );
    }
    harness.change(|world| {
        let mut mesh = world.get_mut::<MultiMesh3d>(entity).unwrap();
        mesh.visible_count = Some(1);
        mesh.instances
            .set_range(0, &[record(positions[0])])
            .unwrap();
    });
    harness.frame();
    assert_eq!(at(&harness.readback(), positions[0]), Vec2::ZERO);
    harness.change(|world| {
        let mut mesh = world.get_mut::<MultiMesh3d>(entity).unwrap();
        mesh.instances.set_range(0, &[record(moved[0])]).unwrap();
        mesh.reset_motion_history();
    });
    harness.frame();
    assert_eq!(at(&harness.readback(), moved[0]), Vec2::ZERO);
}

#[derive(Default)]
struct DepthSurface {
    color: Option<wgpu::RenderPipeline>,
    prepass: Option<wgpu::RenderPipeline>,
    detail: bool,
}

impl DepthSurface {
    fn prepare_pipeline(
        slot: &mut Option<wgpu::RenderPipeline>,
        depth_only: bool,
        gpu: &mut RenderFeature3dPrepare<'_, '_>,
        board: &mut nara_render_3d::ViewBlackboard<'_, '_>,
    ) -> Result<(), WgpuRenderError> {
        let view = board.attachments();
        slot.get_or_insert_with(|| {
            let device = gpu.device();
            let module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
                label: Some("motion test depth surface"),
                // A patch on a static, frontoparallel plane under lateral camera motion.
                source: wgpu::ShaderSource::Wgsl(
                    r"
                    @vertex fn vs(@builtin(vertex_index) i: u32) -> @builtin(position) vec4f {
                        let corners = array(vec2f(-0.5, -0.5), vec2f(0.5, -0.5), vec2f(-0.5, 0.5),
                                            vec2f(-0.5, 0.5), vec2f(0.5, -0.5), vec2f(0.5, 0.5));
                        return vec4f(corners[i], 0.125, 1.0);
                    }
                    @fragment fn fs() -> @location(0) vec4f { return vec4f(1.0); }
                    "
                    .into(),
                ),
            });
            device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
                label: Some("motion test depth surface"),
                layout: None,
                vertex: wgpu::VertexState {
                    module: &module,
                    entry_point: Some("vs"),
                    compilation_options: Default::default(),
                    buffers: &[],
                },
                primitive: Default::default(),
                depth_stencil: Some(wgpu::DepthStencilState {
                    format: view.depth_format,
                    depth_write_enabled: Some(true),
                    depth_compare: Some(wgpu::CompareFunction::GreaterEqual),
                    stencil: Default::default(),
                    bias: Default::default(),
                }),
                multisample: wgpu::MultisampleState {
                    count: view.sample_count,
                    ..Default::default()
                },
                fragment: (!depth_only).then_some(wgpu::FragmentState {
                    module: &module,
                    entry_point: Some("fs"),
                    compilation_options: Default::default(),
                    targets: &[Some(view.color_format.into())],
                }),
                multiview_mask: None,
                cache: None,
            })
        });
        Ok(())
    }
}

impl RenderFeature3d for DepthSurface {
    fn descriptor(&self) -> nara_render_3d::FeatureDescriptor {
        let mut descriptor = nara_render_3d::FeatureDescriptor::new(
            nara_render_3d::RenderFeature3dStage::AfterOpaque,
        );
        if self.detail {
            descriptor.flags |= nara_render_3d::FeatureFlags::DEPTH_PREPASS;
        }
        descriptor
    }

    fn prepare_depth_prepass(
        &mut self,
        gpu: &mut RenderFeature3dPrepare<'_, '_>,
        board: &mut nara_render_3d::ViewBlackboard<'_, '_>,
    ) -> Result<(), WgpuRenderError> {
        Self::prepare_pipeline(&mut self.prepass, true, gpu, board)
    }

    fn depth_prepass(
        &mut self,
        pass: &mut wgpu::RenderPass<'_>,
        _: &mut nara_render_3d::ViewBlackboard<'_, '_>,
    ) -> Result<(), WgpuRenderError> {
        // The coarse patch leaves the middle of the moving mesh visible.
        pass.set_pipeline(self.prepass.as_ref().unwrap());
        pass.set_scissor_rect(40, 32, 8, 32);
        pass.draw(0..6, 0..1);
        Ok(())
    }

    fn prepare(
        &mut self,
        gpu: &mut RenderFeature3dPrepare<'_, '_>,
        board: &mut nara_render_3d::ViewBlackboard<'_, '_>,
    ) -> Result<(), WgpuRenderError> {
        Self::prepare_pipeline(&mut self.color, false, gpu, board)
    }

    fn draw(
        &mut self,
        pass: &mut wgpu::RenderPass<'_>,
        _board: &mut nara_render_3d::ViewBlackboard<'_, '_>,
    ) -> Result<(), WgpuRenderError> {
        pass.set_pipeline(self.color.as_ref().unwrap());
        if self.detail {
            pass.set_scissor_rect(40, 32, 8, 32);
            pass.draw(0..6, 0..1);
            pass.set_scissor_rect(64, 32, 1, 32);
        }
        pass.draw(0..6, 0..1);
        Ok(())
    }
}

#[test]
#[ignore = "requires native Vulkan"]
fn camera_translation_reprojects_depth_written_by_a_render_feature() {
    for samples in [MsaaSamples::Off, MsaaSamples::X4] {
        let mut fixture = Fixture::new();
        let camera = fixture.camera(samples, PERSPECTIVE, Transform::default());
        // A moving mesh behind the depth-only patch must not leak its MRT velocity.
        let mesh = spawn_mesh(
            fixture.world(),
            geometry::quad(Vec2::splat(2.5)).unwrap(),
            Vec3::NEG_Z * 4.0,
        );
        fixture
            .world()
            .non_send_mut::<RenderPassRegistry>()
            .view_pass_mut::<Gpu3dPass>(nara_render_core::ViewPipelineId::RENDER_3D)
            .unwrap()
            .register_feature(DepthSurface::default());
        let mut harness = fixture.start();
        harness.frame();
        let previous = harness.observe(camera).view.mapping_3d().unwrap();
        harness.change(|world| {
            world.get_mut::<Transform>(camera).unwrap().translation.x = 0.25;
            world.get_mut::<Transform>(mesh).unwrap().translation.x = -0.5;
        });
        harness.frame();
        let current = harness.observe(camera).view;
        let mapping = current.mapping_3d().unwrap();
        let pixels = harness.readback();
        let (x, y) = (64, 48);
        let (actual, depth) = pixels.at(x, y);
        assert_eq!(depth, 0.125);
        let point = mapping
            .clip_to_world_matrix()
            .project_point3(pixel_ndc(current.viewport, x, y).extend(depth));
        let expected = projected(mapping, point) - projected(previous, point);
        assert!(expected.x < -0.05);
        assert_velocity(actual, expected, current.viewport);
        let motion = pixels.motion[(y * EXTENT.width + x) as usize];
        assert_eq!(motion[3], 1.0, "{samples:?} {motion:?}");
        assert!((motion[2] - (-point.z).log2()).abs() < 0.001);
        assert_eq!(pixels.motion[(y * EXTENT.width + 8) as usize][3], 2.0);
        assert_eq!(pixels.at(8, y), (Vec2::ZERO, 0.0));
        pixels.capture("feature-camera-translation", samples);
    }
}

#[test]
#[ignore = "requires native Vulkan"]
fn camera_translation_rotation_and_sky_match_unjittered_reprojection() {
    for samples in [MsaaSamples::Off, MsaaSamples::X4] {
        let mut fixture = Fixture::new();
        let camera = fixture.camera(samples, PERSPECTIVE, Transform::default());
        fixture
            .world()
            .entity_mut(camera)
            .insert(TemporalJitter3d::default());
        let quad = geometry::quad(Vec2::splat(2.4)).unwrap();
        spawn_mesh(fixture.world(), quad, Vec3::NEG_Z * 4.0);
        let mut harness = fixture.start();
        harness.frame();
        let previous = harness.observe(camera).view.mapping_3d().unwrap();
        harness.readback().assert_all_zero();
        harness.change(|world| {
            let mut pose = world.get_mut::<Transform>(camera).unwrap();
            pose.translation = Vec3::new(0.28, -0.12, 0.16);
            pose.rotation = Quat::from_rotation_y(0.14) * Quat::from_rotation_x(0.05);
        });
        let frame = harness.frame();
        assert!(
            frame
                .report
                .shared_outputs(harness.target())
                .contains(&Render3dShared::VELOCITY_LABEL)
        );
        let current = harness.observe(camera);
        assert!(!current.metadata.temporal.reset_geometry);
        let mapping = current.view.mapping_3d().unwrap();
        let jitter = current.jitter.unwrap();
        let ndc = |x, y| pixel_ndc(current.view.viewport, x, y) - jitter.current_ndc;
        let readback = harness.readback();
        for (x, y) in [(62, 47), (67, 42), (72, 53), (76, 47)] {
            let (velocity, depth) = readback.at(x, y);
            assert!(depth > 0.0, "static wall at {x}, {y}");
            let ray = mapping.ray(ndc(x, y)).unwrap();
            let point =
                ray.origin() + ray.direction() * ((-4.0 - ray.origin().z) / ray.direction().z);
            let expected = projected(mapping, point) - projected(previous, point);
            assert_velocity(velocity, expected, current.view.viewport);
        }
        for (x, y) in [(5, 9), (118, 8), (106, 83), (16, 77)] {
            let (velocity, depth) = readback.at(x, y);
            assert_eq!(depth, 0.0);
            let ray = mapping.ray(ndc(x, y)).unwrap();
            let to_uv =
                |clip: ViewMapping3d| uv(clip.world_to_clip_matrix() * ray.direction().extend(0.0));
            let expected = to_uv(mapping) - to_uv(previous);
            assert!(expected.length() > 0.03);
            if samples == MsaaSamples::Off {
                assert_half(velocity.x, expected.x);
                assert_half(velocity.y, expected.y);
            }
            assert_velocity(velocity, expected, current.view.viewport);
        }
        readback.capture("camera-reprojection", samples);
    }
}

#[test]
#[ignore = "requires native Vulkan"]
fn empty_view_sky_ignores_camera_translation_and_tracks_rotation() {
    let mut fixture = Fixture::new();
    let camera = fixture.camera(
        MsaaSamples::X4,
        CameraProjection::default(),
        Transform::default(),
    );
    let mut harness = fixture.start();
    harness.frame();
    harness.readback().assert_all_zero();
    harness.change(|world| {
        world.get_mut::<Transform>(camera).unwrap().translation = Vec3::new(0.5, -0.4, 1.0);
    });
    let translated = harness.frame();
    assert!(
        translated
            .report
            .pass_ids(harness.target())
            .contains(&VELOCITY)
    );
    assert!(
        !translated
            .report
            .pass_ids(harness.target())
            .contains(&PassId("3d.velocity_samples"))
    );
    harness.readback().assert_all_zero();
    let previous = harness.observe(camera).view.mapping_3d().unwrap();
    harness.change(|world| {
        world.get_mut::<Transform>(camera).unwrap().rotation = Quat::from_rotation_y(-0.25);
    });
    harness.frame();
    let current = harness.observe(camera).view;
    let mapping = current.mapping_3d().unwrap();
    let pixels = harness.readback();
    for (x, y) in [(0, 0), (64, 48), (126, 94)] {
        let ray = mapping.ray(pixel_ndc(current.viewport, x, y)).unwrap();
        let to_uv =
            |view: ViewMapping3d| uv(view.world_to_clip_matrix() * ray.direction().extend(0.0));
        let expected = to_uv(mapping) - to_uv(previous);
        let (actual, depth) = pixels.at(x, y);
        assert_eq!(depth, 0.0);
        assert!(expected.length() > 0.05);
        assert_velocity(actual, expected, current.viewport);
    }
}

fn verify_msaa_history_isolation() {
    let mut fixture = Fixture::new();
    let changing = fixture.camera(MsaaSamples::Off, ORTHO, Transform::IDENTITY);
    let stable = fixture.camera(MsaaSamples::Off, ORTHO, Transform::IDENTITY);
    for (entity, x) in [(changing, 0), (stable, EXTENT.width / 2)] {
        fixture.world().get_mut::<Camera>(entity).unwrap().viewport =
            ViewportRect::new(x, 0, EXTENT.width / 2, EXTENT.height);
    }
    let mut harness = fixture.start();
    harness.frame();
    for (samples, reset) in [
        (MsaaSamples::Off, false),
        (MsaaSamples::X4, true),
        (MsaaSamples::X4, false),
        (MsaaSamples::Off, true),
    ] {
        harness.change(|world| {
            world
                .get_mut::<Camera>(changing)
                .unwrap()
                .pbr_mut()
                .unwrap()
                .msaa = samples
        });
        harness.frame();
        assert_eq!(
            harness.observe(changing).metadata.temporal.reset_geometry,
            reset
        );
        assert!(!harness.observe(stable).metadata.temporal.reset_geometry);
    }
}

#[test]
#[ignore = "requires native Vulkan"]
fn moving_cube_leaves_static_floor_stationary_including_msaa_edges() {
    verify_msaa_history_isolation();
    for samples in [MsaaSamples::Off, MsaaSamples::X4] {
        let mut fixture = Fixture::new();
        let camera = fixture.camera(
            samples,
            ORTHO,
            Transform {
                translation: Vec3::Y * 1.1,
                rotation: Quat::from_rotation_x(-0.2),
                ..Default::default()
            },
        );
        let start = Vec3::new(-0.45, 0.1, -4.0);
        let cube = spawn_mesh(
            fixture.world(),
            geometry::cuboid(Vec3::splat(0.95)).unwrap(),
            start,
        );
        spawn_mesh(
            fixture.world(),
            geometry::plane(Vec2::splat(16.0)).unwrap(),
            Vec3::new(0.0, -0.55, -5.0),
        );
        let mut harness = fixture.start();
        harness.frame();
        let end = start + Vec3::new(0.57, 0.09, 0.0);
        harness.change(|world| world.get_mut::<Transform>(cube).unwrap().translation = end);
        harness.frame();
        let readback = harness.readback();
        let current = harness.observe(camera).view;
        let mapping = current.mapping_3d().unwrap();
        let expected = projected(mapping, end) - projected(mapping, start);
        for x in 60..75 {
            let (velocity, depth) = readback.at(x, 51);
            assert!(depth > 0.0);
            assert_velocity(velocity, expected, current.viewport);
        }
        for (x, y) in [(16, 72), (89, 83), (106, 70)] {
            let (velocity, depth) = readback.at(x, y);
            assert!(depth > 0.0, "static floor at {x}, {y}");
            assert_eq!(velocity, Vec2::ZERO);
        }
        // A partially covered left edge under 4× MSAA still carries the full object motion.
        let edge = (((end.x - 0.475) / (4.0 * EXTENT.width as f32 / EXTENT.height as f32) + 0.5)
            * EXTENT.width as f32)
            .floor() as u32;
        if samples == MsaaSamples::X4 {
            assert_velocity(readback.at(edge, 51).0, expected, current.viewport);
        }
        readback.capture("rigid-motion", samples);
    }
}

#[test]
#[ignore = "requires native Vulkan"]
fn rotating_bones_use_the_previous_palette_for_both_skin_components() {
    for samples in [MsaaSamples::Off, MsaaSamples::X4] {
        let mut fixture = Fixture::new();
        let camera = fixture.camera(samples, ORTHO, Transform::default());
        let mesh = Arc::new(
            MeshAsset::new(
                vec![
                    Vec3::new(-0.45, -0.22, 0.0),
                    Vec3::new(0.65, -0.22, 0.0),
                    Vec3::new(0.65, 0.22, 0.0),
                    Vec3::new(-0.45, 0.22, 0.0),
                ],
                vec![0, 1, 2, 0, 2, 3],
                MeshAttributes {
                    skin: Some(vec![
                        VertexSkin {
                            joints: [0; 4],
                            weights: [1.0, 0.0, 0.0, 0.0]
                        };
                        4
                    ]),
                    ..Default::default()
                },
            )
            .unwrap(),
        );
        let pivots = [Vec3::new(-1.05, 0.0, -4.0), Vec3::new(0.95, 0.0, -4.0)];
        let direct = spawn_mesh(fixture.world(), Arc::clone(&mesh), pivots[0]);
        fixture
            .world()
            .entity_mut(direct)
            .insert(SkinnedMesh::new(vec![Mat4::IDENTITY]).unwrap());
        let bound = spawn_mesh(fixture.world(), mesh, pivots[1]);
        let joint = fixture
            .world()
            .spawn(Transform::from_translation(pivots[1]))
            .id();
        let skeleton = Arc::new(
            SkeletonAsset::new(vec![SkeletonJoint {
                name: "limb".to_owned(),
                parent: None,
                local_transform: Affine3A::IDENTITY,
                inverse_bind: Affine3A::IDENTITY,
            }])
            .unwrap(),
        );
        fixture
            .world()
            .entity_mut(bound)
            .insert(MeshSkin3d::new(skeleton, vec![joint]).unwrap());
        let mut harness = fixture.start();
        harness.frame();
        let rotations = [Quat::from_rotation_z(0.51), Quat::from_rotation_z(-0.74)];
        harness.change(|world| {
            world
                .get_mut::<SkinnedMesh>(direct)
                .unwrap()
                .set_joint_matrices(vec![Mat4::from_quat(rotations[0])])
                .unwrap();
            world.get_mut::<Transform>(joint).unwrap().rotation = rotations[1];
        });
        harness.frame();
        let readback = harness.readback();
        let current = harness.observe(camera).view;
        let mapping = current.mapping_3d().unwrap();
        for (pivot, rotation) in pivots.into_iter().zip(rotations) {
            for tip in [0.34, 0.47, 0.57] {
                let screen = projected(mapping, pivot + rotation * (Vec3::X * tip));
                let (x, y) = (
                    (screen.x * EXTENT.width as f32) as u32,
                    (screen.y * EXTENT.height as f32) as u32,
                );
                let (actual, depth) = readback.at(x, y);
                assert!(depth > 0.0, "rotated limb at {x}, {y}");
                let ray = mapping.ray(pixel_ndc(current.viewport, x, y)).unwrap();
                let point = ray.origin().with_z(pivot.z);
                let previous = pivot + rotation.inverse() * (point - pivot);
                let expected = projected(mapping, point) - projected(mapping, previous);
                assert!(expected.length() > 0.03);
                assert_velocity(actual, expected, current.viewport);
            }
        }
        readback.capture("skinned-motion", samples);
        let motion_bytes = |harness: &mut Harness| {
            harness
                .runner
                .renderer_mut()
                .passes_mut()
                .view_pass_mut::<Gpu3dPass>(nara_render_core::ViewPipelineId::RENDER_3D)
                .unwrap()
                .multi_mesh_update_metrics()
                .motion_upload_bytes
        };
        const DRAW_DATA_BYTES: usize = 240;
        assert_eq!(motion_bytes(&mut harness), 2 * (DRAW_DATA_BYTES + 64));
        #[cfg(feature = "shader-reflect")]
        {
            // After switching to displacement, the history capture writes the palettes.
            // Replaying that buffer does not upload them a second time.
            harness.change(|world| {
                world.entity_mut(direct).insert(ShaderMaterial3d::from_wgsl(
                    "fn vertex_displace(input: VertexDisplaceInput) -> VertexDisplacement {
                        return VertexDisplacement(input.instance_color.xyz * 0.01, input.world_normal, input.world_tangent);
                    }",
                ).unwrap());
            });
            for _ in 0..3 {
                harness.frame();
            }
            assert_eq!(motion_bytes(&mut harness), 2 * 64);
        }
    }
}

#[test]
#[ignore = "requires native Vulkan"]
#[cfg(feature = "shader-reflect")]
fn displacement_uses_the_previous_submitted_time() {
    const SHADER: &str = r"
fn nara_motion_authored_offset(seconds: f32) -> vec3f {
    return vec3f(12.0 * seconds, 0.0, 0.0);
}

fn vertex_displace(input: VertexDisplaceInput) -> VertexDisplacement {
    return VertexDisplacement(nara_motion_authored_offset(input.time_seconds), input.world_normal, input.world_tangent);
}
";
    for tier in [
        MaterialLayoutTier::FullPbr,
        MaterialLayoutTier::LeanPbr,
        MaterialLayoutTier::UnlitCustom,
    ] {
        let mut fixture = Fixture::new();
        let camera = fixture.camera(MsaaSamples::X4, ORTHO, Transform::default());
        let wall = spawn_mesh(
            fixture.world(),
            geometry::quad(Vec2::splat(1.6)).unwrap(),
            Vec3::NEG_Z * 4.0,
        );
        let material = ShaderMaterial3d::from_wgsl_with_options(
            SHADER,
            Material3dOptions {
                tier,
                vertex_bounds_padding: 2.0,
                ..Default::default()
            },
        )
        .unwrap();
        fixture.world().entity_mut(wall).insert(material);
        let mut harness = fixture.start();
        harness.frame();
        harness.frame();
        let current = harness.observe(camera);
        let (velocity, depth) = harness.readback().at(72, 48);
        assert!(depth > 0.0);
        let mapping = current.view.mapping_3d().unwrap();
        let delta = Vec3::X * (12.0 * current.metadata.temporal.delta_seconds);
        let expected = projected(mapping, delta) - projected(mapping, Vec3::ZERO);
        assert!(expected.x > 0.03);
        assert_velocity(velocity, expected, current.view.viewport);
    }
}

#[test]
#[ignore = "requires native Vulkan"]
#[cfg(feature = "shader-reflect")]
fn displacement_replays_previous_draw_index_and_rejects_changed_bindings() {
    const SHADER: &str = r"
struct MotionParameters { offset: vec4f }
@group(3) @binding(0) var<uniform> material_parameters: MotionParameters;
@group(3) @binding(1) var<storage, read> material_storage: array<vec4f>;
fn vertex_displace(input: VertexDisplaceInput) -> VertexDisplacement {
    let x = material_parameters.offset.x + material_storage[min(input.instance_index, 1u)].x;
    return VertexDisplacement(vec3f(x, 0.0, 0.0), input.world_normal, input.world_tangent);
}
";
    let mut fixture = Fixture::new();
    let camera = fixture.camera(MsaaSamples::X4, ORTHO, Transform::default());
    let mut material = ShaderMaterial3d::from_wgsl_with_options(
        SHADER,
        Material3dOptions {
            vertex_bounds_padding: 1.0,
            ..Default::default()
        },
    )
    .unwrap();
    material.set_uniform_bytes(vec![0; 16]).unwrap();
    let storage_bytes = |first: f32| {
        bytemuck::cast_slice(&[[first, 0.0, 0.0, 0.0], [0.375, 0.0, 0.0, 0.0]]).to_vec()
    };
    material.set_storage_bytes(storage_bytes(0.0)).unwrap();
    let mesh = geometry::quad(Vec2::splat(2.0)).unwrap();
    let world = fixture.world();
    let dummy = spawn_mesh(world, mesh.clone(), Vec3::new(50.0, 0.0, -4.0));
    world.entity_mut(dummy).insert(material.clone());
    let wall = spawn_mesh(world, mesh, Vec3::NEG_Z * 4.0);
    world.entity_mut(wall).insert(material);
    let mut harness = fixture.start();
    harness.frame();
    harness.change(|world| {
        assert!(world.despawn(dummy));
    });
    harness.frame();
    let view = harness.observe(camera).view;
    let mapping = view.mapping_3d().unwrap();
    let pixels = harness.readback();
    let (actual, depth) = pixels.at(64, 48);
    assert!(depth > 0.0);
    let expected = projected(mapping, Vec3::ZERO) - projected(mapping, Vec3::X * 0.375);
    assert_velocity(actual, expected, view.viewport);
    pixels.capture("displacement-previous-draw-index", MsaaSamples::X4);

    for change in ["storage", "unchanged", "uniform"] {
        harness.change(|world| {
            world.get_mut::<Transform>(camera).unwrap().translation.x += 0.25;
            let mut material = world.get_mut::<ShaderMaterial3d>(wall).unwrap();
            match change {
                "storage" => material.set_storage_bytes(storage_bytes(0.25)).unwrap(),
                "uniform" => material
                    .set_uniform_bytes(bytemuck::bytes_of(&[0.25_f32, 0.0, 0.0, 0.0]))
                    .unwrap(),
                _ => {}
            }
        });
        harness.frame();
        assert!(!harness.observe(camera).metadata.temporal.reset_geometry);
        let pixels = harness.readback();
        let (actual, depth) = pixels.at(64, 48);
        assert!(depth > 0.0, "{change}");
        if change == "unchanged" {
            let camera_motion = projected(mapping, Vec3::ZERO) - projected(mapping, Vec3::X * 0.25);
            assert_velocity(actual, camera_motion, view.viewport);
        } else {
            assert_eq!(actual, Vec2::ZERO, "{change}");
        }
        pixels.capture(change, MsaaSamples::X4);
    }
}

#[test]
#[ignore = "requires native Vulkan"]
fn geometry_cuts_zero_velocity_but_lighting_cuts_preserve_it() {
    let mut fixture = Fixture::new();
    let camera = fixture.camera(MsaaSamples::X4, PERSPECTIVE, Transform::default());
    fixture
        .world()
        .entity_mut(camera)
        .insert(TemporalJitter3d::default());
    let wall = spawn_mesh(
        fixture.world(),
        geometry::quad(Vec2::splat(2.0)).unwrap(),
        Vec3::NEG_Z * 4.0,
    );
    let mut harness = fixture.start();
    harness.frame();
    harness.readback().assert_all_zero();
    harness.change(|world| {
        world.get_mut::<Transform>(camera).unwrap().translation.x = 64.0;
        world.get_mut::<Transform>(wall).unwrap().translation.x = 64.0;
    });
    harness.frame();
    let cut = harness.observe(camera);
    assert!(cut.metadata.temporal.reset_geometry);
    assert!(cut.metadata.temporal.reset_lighting);
    assert_eq!(
        cut.jitter.unwrap().current_ndc,
        cut.jitter.unwrap().previous_ndc
    );
    let pixels = harness.readback();
    assert!(pixels.at(63, 47).1 > 0.0);
    pixels.assert_all_zero();
    harness.change(|world| {
        world.get_mut::<Transform>(camera).unwrap().translation.x += 0.24;
        world
            .entity_mut(camera)
            .insert(CameraLightingCut3d::default());
    });
    harness.frame();
    let next = harness.observe(camera);
    assert!(!next.metadata.temporal.reset_geometry);
    assert!(next.metadata.temporal.reset_lighting);
    assert_eq!(
        next.jitter.unwrap().previous_ndc,
        cut.jitter.unwrap().current_ndc
    );
    let point = Vec3::new(64.0, 0.0, -4.0);
    let expected = projected(next.view.mapping_3d().unwrap(), point)
        - projected(cut.view.mapping_3d().unwrap(), point);
    assert!(expected.x < -0.03);
    assert_velocity(
        harness.readback().at(63, 47).0,
        expected,
        next.view.viewport,
    );
    harness.frame();
    assert!(!harness.observe(camera).metadata.temporal.reset_lighting);
    harness.change(|world| world.get_mut::<Camera>(camera).unwrap().projection = ORTHO);
    harness.frame();
    assert!(harness.observe(camera).metadata.temporal.reset_geometry);
    harness.readback().assert_all_zero();

    harness.change(|world| {
        world.get_mut::<Camera>(camera).unwrap().viewport = ViewportRect::new(16, 12, 96, 72);
    });
    harness.frame();
    let resized = harness.observe(camera);
    assert!(resized.metadata.temporal.reset_geometry);
    assert_eq!(resized.view.viewport.physical_width, 96);
    harness.readback().assert_all_zero();
}

#[test]
#[ignore = "requires native Vulkan"]
fn jitter_changes_raster_projection_without_resetting_history_or_allocating() {
    for samples in [MsaaSamples::Off, MsaaSamples::X4] {
        let mut fixture = Fixture::new();
        let camera = fixture.camera(samples, PERSPECTIVE, Transform::default());
        fixture.world().entity_mut(camera).insert(TemporalJitter3d {
            sample_count: 3,
            ..Default::default()
        });
        spawn_mesh(
            fixture.world(),
            geometry::cuboid(Vec3::splat(1.7)).unwrap(),
            Vec3::NEG_Z * 4.0,
        );
        let mut harness = fixture.start();
        let mut previous = None::<ViewJitter3d>;
        let mut coverage = Vec::new();
        for index in 0..11 {
            let frame = harness.frame();
            let observed = harness.observe(camera);
            assert_eq!(observed.metadata.temporal.reset_geometry, index == 0);
            assert_eq!(observed.metadata.temporal.frame_index, index);
            let mapping = observed.view.mapping_3d().unwrap();
            assert_eq!(
                observed.metadata.temporal.prev_world_to_clip,
                mapping.world_to_clip_matrix()
            );
            assert_eq!(
                observed.metadata.temporal.prev_relative_world_to_clip,
                mapping.relative_world_to_clip_matrix().unwrap()
            );
            let jitter = observed.jitter.unwrap();
            assert_eq!(jitter.sample_index, index % 3);
            assert_eq!(jitter.current_pixels, halton_2_3(index, 3));
            let ndc_per_pixel = Vec2::new(2.0 / EXTENT.width as f32, -2.0 / EXTENT.height as f32);
            assert_eq!(jitter.current_ndc, jitter.current_pixels * ndc_per_pixel);
            assert_eq!(
                jitter.previous_pixels,
                previous.unwrap_or(jitter).current_pixels
            );
            assert_eq!(jitter.previous_ndc, previous.unwrap_or(jitter).current_ndc);
            assert_eq!(harness.jitter(observed.view.id), Some(jitter));
            let expected = Mat4::from_translation(jitter.current_ndc.extend(0.0))
                * mapping.world_to_clip_matrix();
            assert_eq!(observed.metadata.view_proj, expected);
            assert!(
                observed
                    .metadata
                    .inv_view_proj
                    .abs_diff_eq(expected.inverse(), 1e-5)
            );
            let pixels = harness.readback();
            assert!(
                pixels
                    .velocity
                    .iter()
                    .all(|v| v.abs().max_element() <= 1e-6)
            );
            if index < 3 {
                coverage.push(pixels.depth.iter().filter(|&&depth| depth > 0.0).count());
            }
            if index >= 3 {
                assert_eq!(frame.report.work.created_buffer_calls, 0, "frame {index}");
                assert_eq!(frame.report.work.created_texture_calls, 0, "frame {index}");
            }
            previous = Some(jitter);
        }
        assert!(
            coverage.iter().any(|&covered| covered != coverage[0]),
            "raster coverage must change across jitter samples: {coverage:?}"
        );
    }
}

#[test]
#[ignore = "requires native Vulkan"]
fn split_screen_only_writes_velocity_for_enabled_views() {
    let mut fixture = Fixture::new();
    let a = fixture.camera(MsaaSamples::X4, ORTHO, Transform::default());
    let b = fixture.camera(MsaaSamples::Off, ORTHO, Transform::default());
    let width = EXTENT.width / 2;
    let [left, right] = [0, width].map(|x| ViewportRect::new(x, 0, width, EXTENT.height).unwrap());
    let world = fixture.world();
    world.get_mut::<Camera>(a).unwrap().viewport = Some(left);
    let mut camera_b = world.get_mut::<Camera>(b).unwrap();
    camera_b.viewport = Some(right);
    camera_b.order = 1;
    world.entity_mut(a).insert(TemporalJitter3d::default());
    world.entity_mut(b).remove::<MotionVectors3d>();
    let cube = spawn_mesh(
        world,
        geometry::cuboid(Vec3::ONE).unwrap(),
        Vec3::NEG_Z * 4.0,
    );
    let mut harness = fixture.start();
    harness.frame();
    let previous_a = harness.observe(a);
    let previous_b = harness.observe(b);
    assert!(previous_b.jitter.is_none());
    harness.change(|world| world.get_mut::<Transform>(cube).unwrap().translation.x = 0.25);
    let frame = harness.frame();
    assert_eq!(
        frame
            .report
            .pass_ids(harness.target())
            .iter()
            .filter(|&&id| id == VELOCITY)
            .count(),
        1
    );
    let readback = harness.readback();
    let (moving, depth) = readback.at(36, 48);
    let mapping = previous_a.view.mapping_3d().unwrap();
    let expected = projected(mapping, Vec3::X * 0.25) - projected(mapping, Vec3::ZERO);
    assert!(depth > 0.0);
    assert_velocity(moving, expected, left);
    assert!(readback.at(100, 48).1 > 0.0);
    assert!(
        (0..EXTENT.height)
            .all(|y| (width..EXTENT.width).all(|x| readback.at(x, y).0 == Vec2::ZERO))
    );
    assert!(harness.jitter(previous_b.view.id).is_none());
    readback.capture("split-screen", MsaaSamples::X4);

    harness.change(|world| {
        world.entity_mut(a).remove::<MotionVectors3d>();
        world
            .entity_mut(b)
            .insert(MotionVectors3d { enabled: false });
    });
    let jitter_only = harness.frame();
    let last_jitter = harness.jitter(previous_a.view.id).unwrap();
    assert_ne!(last_jitter.current_ndc, Vec2::ZERO);
    harness.change(|world| {
        world.entity_mut(a).remove::<TemporalJitter3d>();
    });
    let off = harness.frame();
    assert_eq!(
        jitter_only.report.pass_ids(harness.target()),
        off.report.pass_ids(harness.target())
    );
    assert!(
        !off.report
            .shared_outputs(harness.target())
            .contains(&Render3dShared::VELOCITY_LABEL)
    );
    assert!(
        !off.report
            .pass_ids(harness.target())
            .iter()
            .any(|id| id.0.starts_with("3d.velocity"))
    );
    let stopped_jitter = harness.jitter(previous_a.view.id).unwrap();
    assert_eq!(stopped_jitter.current_ndc, Vec2::ZERO);
    assert_eq!(stopped_jitter.previous_ndc, last_jitter.current_ndc);
    harness.frame();
    assert!(harness.jitter(previous_a.view.id).is_none());
}

#[test]
#[ignore = "requires native Vulkan"]
fn empty_load_overlay_preserves_underlying_velocity() {
    let mut fixture = Fixture::new();
    let camera = fixture.camera(MsaaSamples::X4, ORTHO, Transform::default());
    let overlay = fixture.camera(MsaaSamples::Off, ORTHO, Transform::default());
    let world = fixture.world();
    world.get_mut::<Camera>(overlay).unwrap().order = 1;
    world.get_mut::<Camera>(overlay).unwrap().render_layers = RenderLayers::layer(1);
    let wall = spawn_mesh(
        world,
        geometry::quad(Vec2::splat(2.0)).unwrap(),
        Vec3::NEG_Z * 4.0,
    );
    let mut harness = fixture.start();
    harness.frame();
    harness.change(|world| world.get_mut::<Transform>(wall).unwrap().translation.x = 0.25);
    let frame = harness.frame();
    let packet = frame.report.presented_packet(harness.target()).unwrap();
    assert!(
        packet
            .views()
            .iter()
            .any(|view| view.camera_entity == overlay && view.load == ViewLoadOp::Load)
    );
    let view = harness.observe(camera).view;
    let mapping = view.mapping_3d().unwrap();
    let pixels = harness.readback();
    let expected = projected(mapping, Vec3::X * 0.25) - projected(mapping, Vec3::ZERO);
    assert_velocity(pixels.at(64, 48).0, expected, view.viewport);
}

#[test]
#[ignore = "requires native Vulkan"]
fn temporal_slot_gaps_preserve_motion_and_jitter_continuity() {
    let mut fixture = Fixture::new();
    let primary = RenderTarget::Image(fixture.image.image());
    let image = RenderImagePacket::new(RenderImage2d::allocate_handle().unwrap(), EXTENT).unwrap();
    let secondary = RenderTarget::Image(image.image());
    let camera = fixture.camera(MsaaSamples::X4, ORTHO, Transform::default());
    let world = fixture.world();
    world.resource_mut::<RenderImageTargets>().insert(image);
    world.entity_mut(camera).insert(TemporalJitter3d::default());
    let wall = spawn_mesh(
        world,
        geometry::quad(Vec2::splat(2.0)).unwrap(),
        Vec3::NEG_Z * 4.0,
    );
    let mut harness = fixture.start();
    let scenarios = [
        (primary, true, true, true),
        (primary, true, true, false),
        (secondary, true, true, true),
        (primary, true, true, true),
        (primary, false, false, false),
        (primary, true, true, true),
        (primary, true, false, false),
        (primary, true, true, false),
        (primary, true, true, false),
    ];
    let mut previous_x = 0.0;
    let mut wrote_history = false;
    for (index, (target, enabled, write, reset)) in scenarios.into_iter().enumerate() {
        let x = if index.is_multiple_of(2) { 0.0 } else { 0.25 };
        harness.observations.borrow_mut().write_history = write;
        harness.change(|world| {
            let mut camera = world.get_mut::<Camera>(camera).unwrap();
            camera.target = target;
            camera.enabled = enabled;
            world.get_mut::<Transform>(wall).unwrap().translation.x = x;
        });
        harness.frame();
        if enabled {
            let current = harness.observe(camera);
            let temporal = current.metadata.temporal;
            assert_eq!(temporal.target, target);
            assert_eq!(temporal.reset_geometry, reset, "frame {index}");
            assert_eq!(
                harness.observations.borrow().history_valid,
                write.then_some(!reset && wrote_history)
            );
            let jitter = current.jitter.unwrap();
            assert_eq!(jitter.current_ndc == jitter.previous_ndc, reset);
            let pixels = harness.readback();
            if reset {
                pixels.assert_all_zero();
            } else {
                let mapping = current.view.mapping_3d().unwrap();
                let expected =
                    projected(mapping, Vec3::X * x) - projected(mapping, Vec3::X * previous_x);
                assert!(pixels.at(64, 48).1 > 0.0);
                assert_velocity(pixels.at(64, 48).0, expected, current.view.viewport);
            }
        }
        previous_x = x;
        wrote_history = enabled && write;
    }
}

#[test]
#[ignore = "requires native Vulkan"]
fn rejected_frame_preserves_last_submission_and_new_entities_reject_untrusted_motion() {
    let mut fixture = Fixture::new();
    let camera = fixture.camera(MsaaSamples::Off, ORTHO, Transform::default());
    fixture
        .world()
        .entity_mut(camera)
        .insert(TemporalJitter3d::default());
    let cube = spawn_mesh(
        fixture.world(),
        geometry::cuboid(Vec3::ONE).unwrap(),
        Vec3::NEG_Z * 5.0,
    );
    let mut harness = fixture.start();
    harness.frame();
    let baseline = harness.observe(camera);
    harness.change(|world| world.get_mut::<Transform>(cube).unwrap().translation.x = 1.0);
    harness.observations.borrow_mut().reject_frame = true;
    assert!(matches!(
        harness.runner.step(STEP),
        Err(OffscreenRunnerError::Gpu(WgpuRenderError::InvalidTarget(
            "motion test rejected frame"
        )))
    ));
    assert_eq!(harness.jitter(baseline.view.id), baseline.jitter);
    harness.change(|world| {
        world.get_mut::<Transform>(cube).unwrap().translation.x = 0.42;
        world.get_mut::<Transform>(camera).unwrap().translation.x = 0.13;
        spawn_mesh(
            world,
            geometry::cuboid(Vec3::splat(0.65)).unwrap(),
            Vec3::new(-1.15, 0.0, -4.0),
        );
    });
    harness.frame();
    let current = harness.observe(camera);
    assert_eq!(current.metadata.temporal.frame_index, 1);
    let mapping = current.view.mapping_3d().unwrap();
    let previous = baseline.view.mapping_3d().unwrap();
    let readback = harness.readback();
    for (current_x, previous_x) in [(0.42, 0.0), (-1.15, -1.15)] {
        let point = Vec3::new(current_x, 0.0, -4.0);
        let screen = projected(mapping, point);
        let (velocity, depth) = readback.at((screen.x * EXTENT.width as f32) as u32, 48);
        assert!(depth > 0.0);
        let x = (screen.x * EXTENT.width as f32) as usize;
        let motion = readback.motion[48 * EXTENT.width as usize + x];
        if current_x < 0.0 {
            assert_eq!(motion, [0.; 4]);
            continue;
        }
        assert_eq!(motion[3], 1.0);
        let expected = screen - projected(previous, point.with_x(previous_x));
        assert_velocity(velocity, expected, current.view.viewport);
    }
    harness.change(|world| {
        assert!(world.despawn(camera));
    });
    let frame = harness.frame();
    assert!(
        !frame
            .report
            .shared_outputs(harness.target())
            .contains(&Render3dShared::VELOCITY_LABEL)
    );
    assert!(harness.jitter(baseline.view.id).is_none());
}

#[test]
#[ignore = "requires native Vulkan"]
fn consecutive_submissions_use_the_immediately_previous_morph_pose() {
    let mut fixture = Fixture::new();
    let camera = fixture.camera(MsaaSamples::Off, ORTHO, Transform::default());
    fixture
        .world()
        .entity_mut(camera)
        .insert(TemporalJitter3d::default());
    let positions = vec![
        Vec3::new(-0.8, -0.7, 0.0),
        Vec3::new(0.8, -0.7, 0.0),
        Vec3::new(0.8, 0.7, 0.0),
        Vec3::new(-0.8, 0.7, 0.0),
    ];
    let mesh = MeshAsset::new(positions, vec![0, 1, 2, 0, 2, 3], MeshAttributes::default())
        .unwrap()
        .with_morph_targets(
            vec![MeshMorphTarget {
                positions: Some(MorphDelta3d::Dense(vec![Vec3::X; 4])),
                ..Default::default()
            }],
            vec![0.0],
        )
        .unwrap();
    let wall = spawn_mesh(fixture.world(), Arc::new(mesh), Vec3::NEG_Z * 4.0);
    fixture
        .world()
        .entity_mut(wall)
        .insert(MorphWeights3d { weights: vec![0.9] });
    let mut harness = fixture.start();
    harness.frame();
    let gpu = harness.runner.renderer().context().clone();
    // Drive the same OffscreenRunner extraction and renderer without its implicit wait.
    let mut renderer = std::mem::replace(harness.runner.renderer_mut(), Renderer::new(gpu));
    let mut submit = |index, weight| {
        harness.change(|world| world.get_mut::<MorphWeights3d>(wall).unwrap().weights[0] = weight);
        harness.runner.runtime_mut().drive(STEP).unwrap();
        let runtime = harness.runner.runtime();
        let output = render_offscreen_frame(
            &mut renderer,
            runtime.world(),
            index,
            runtime.generation().into(),
        )
        .unwrap();
        let work = renderer
            .passes_mut()
            .view_pass_mut::<Gpu3dPass>(nara_render_core::ViewPipelineId::RENDER_3D)
            .unwrap()
            .multi_mesh_update_metrics();
        // The first replay populates the pose. The next repacks its weight offset as
        // the current weight becomes zero. Each also uploads one historical weight.
        const DRAW_DATA_BYTES: usize = 240;
        assert_eq!(work.motion_upload_bytes, DRAW_DATA_BYTES + 4);
        output
    };
    let second = submit(2, 0.36);
    assert_eq!(second.report.ticket.status(), GpuWorkStatus::Pending);
    let third = submit(3, 0.0);
    assert!(third.report.ticket.ticket().serial > second.report.ticket.ticket().serial);
    *harness.runner.renderer_mut() = renderer;

    let third_view = harness.observe(camera);
    assert_eq!(third_view.metadata.temporal.frame_index, 2);
    assert!(!third_view.metadata.temporal.reset_geometry);
    assert_eq!(third_view.jitter.unwrap().previous_pixels, halton_2_3(1, 8));
    let (actual, depth) = harness.readback().at(64, 48);
    assert!(depth > 0.0);
    let mapping = third_view.view.mapping_3d().unwrap();
    let expected = projected(mapping, Vec3::ZERO) - projected(mapping, Vec3::X * 0.36);
    assert!(expected.x < -0.05);
    assert_velocity(actual, expected, third_view.view.viewport);
}

#[test]
#[ignore = "requires native Vulkan WGPU"]
fn occlusion_dither_intersects_lod_per_view_without_changing_velocity() {
    use nara_render_3d::{LodGroup3d, LodLevel3d, LodSettings3d, ViewOcclusionFades3d};
    let mut fixture = Fixture::new();
    fixture.observations.borrow_mut().capture_color = true;
    let a = fixture.camera(MsaaSamples::Off, ORTHO, Transform::IDENTITY);
    let b = fixture.camera(MsaaSamples::Off, ORTHO, Transform::from_xyz(0.0, 0.0, -2.0));
    let world = fixture.world();
    let left = ViewportRect::new(0, 0, 64, 96).unwrap();
    for camera in [a, b] {
        world
            .entity_mut(camera)
            .insert(nara_render_core::gpu::post_process::HdrSettings::linear());
        world.get_mut::<Camera>(camera).unwrap().clear_color =
            (camera == a).then_some(nara_core::Color::BLACK);
    }
    world.get_mut::<Camera>(a).unwrap().viewport = Some(left);
    let mut camera = world.get_mut::<Camera>(b).unwrap();
    camera.viewport = ViewportRect::new(64, 0, 64, 96);
    camera.order = 1;
    let wall = world
        .spawn((
            Transform::from_xyz(0.0, 0.0, -5.0),
            StandardMaterial::unlit(nara_core::Color::WHITE),
            LodGroup3d {
                levels: vec![LodLevel3d {
                    mesh: nara_asset::AssetSlot::inline(geometry::quad(Vec2::splat(2.4)).unwrap()),
                    max_distance: Some(5.0),
                    material: None,
                }],
                hysteresis: 0.0,
            },
            LodSettings3d {
                transition_width: 2.0,
                ..Default::default()
            },
        ))
        .id();
    let mut harness = fixture.start();
    harness.frame();
    let view = harness.observe(a).view;
    let lod = harness.readback();
    harness.change(|world| {
        world
            .get_resource_or_init::<ViewOcclusionFades3d>()
            .set_view_fade(view.id, wall, 0.25);
        world.get_mut::<Transform>(wall).unwrap().translation.x = 0.125;
    });
    harness.frame();
    let both = harness.readback();
    let color: Vec<u8> = both
        .color
        .as_ref()
        .unwrap()
        .iter()
        .flat_map(|rgba| rgba.map(|c| (255.0 * c).round() as u8))
        .collect();
    if let Some(dir) = std::env::var_os("NARA_VISUAL_OUT_DIR") {
        std::fs::create_dir_all(&dir).unwrap();
        write_rgba8_png(
            std::path::PathBuf::from(dir).join("occlusion_dither_compare.png"),
            EXTENT.width,
            EXTENT.height,
            &color,
        )
        .unwrap();
    }
    harness.change(|world| world.get_mut::<Transform>(wall).unwrap().translation.z = -3.5);
    harness.frame();
    let fade = harness.readback();
    let mapping = view.mapping_3d().unwrap();
    let expected = projected(mapping, Vec3::X * 0.125) - projected(mapping, Vec3::ZERO);
    let mut counts = [0; 3];
    for y in 28..68 {
        for x in 12..52 {
            let (velocity, depth) = both.at(x, y);
            let covered = depth > 0.0;
            assert_eq!(covered, color[((y * EXTENT.width + x) * 4) as usize] > 100);
            assert!(both.at(x + 64, y).1 > 0.0);
            let masks = [lod.at(x, y).1 > 0.0, fade.at(x, y).1 > 0.0, covered];
            for i in 0..3 {
                counts[i] += usize::from(masks[i]);
            }
            if covered {
                assert!(masks[0] && masks[1]);
                assert_velocity(velocity, expected, left);
            } else {
                assert_eq!(velocity, Vec2::ZERO);
            }
        }
    }
    let [lod, fade, both] = counts;
    assert!(
        (700..900).contains(&lod) && (320..480).contains(&fade) && (140..260).contains(&both),
        "coverage {counts:?}"
    );
}

#[path = "gpu_consumers.rs"]
mod gpu_consumers;

#[test]
#[ignore = "requires a native WGPU adapter"]
#[cfg(feature = "shader-reflect")]
fn hook_v2_replays_the_previous_origin_and_direction_basis() {
    let mut fixture = Fixture::new();
    let camera = fixture.camera(MsaaSamples::Off, ORTHO, Transform::default());
    let wall = spawn_mesh(
        fixture.world(),
        geometry::quad(Vec2::splat(2.0)).unwrap(),
        Vec3::NEG_Z * 4.0,
    );
    let shader = ShaderMaterial3d::from_wgsl_with_options(
        r"
        fn vertex_displace(input: VertexDisplaceInput) -> VertexDisplacement {
            let x = input.instance_center_camera_relative.x + 0.25 * input.world_from_local_z.z
                + select(0.0, 0.125, input.is_previous_frame);
            return VertexDisplacement(vec3f(x, 0.0, 0.0), input.world_normal, input.world_tangent);
        }
    ",
        Material3dOptions {
            vertex_bounds_padding: 1.0,
            ..Default::default()
        },
    )
    .unwrap();
    fixture.world().entity_mut(wall).insert(shader);
    let mut harness = fixture.start();
    harness.frame();
    harness.change(|world| {
        let mut transform = world.get_mut::<Transform>(wall).unwrap();
        transform.translation.x = 0.25;
        transform.scale.z = 2.0;
    });
    harness.frame();
    let view = harness.observe(camera).view;
    let mapping = view.mapping_3d().unwrap();
    let (velocity, depth) = harness.readback().at(64, 48);
    assert!(depth > 0.0);
    // Current X = 0.25 + 0.25 + 0.5. Previous X = 0 + 0 + 0.25 + 0.125.
    assert_velocity(
        velocity,
        projected(mapping, Vec3::X) - projected(mapping, Vec3::X * 0.375),
        view.viewport,
    );
}

#[test]
#[ignore = "requires native Vulkan"]
fn e13_depth_writing_transparent_translates_under_a_fixed_camera() {
    use nara_asset::{
        BlendMode,
        model::{AlphaMode, MToonDescriptor, ShadingModel3d},
    };
    for samples in [MsaaSamples::Off, MsaaSamples::X4] {
        let mut fixture = Fixture::new();
        fixture.camera(samples, ORTHO, Transform::IDENTITY);
        let material = nara_render_3d::Material3dAsset::new(nara_render_3d::Material3dDescriptor {
            shading_model: ShadingModel3d::MToon,
            alpha_mode: AlphaMode::Blend(BlendMode::Straight),
            mtoon: Some(Box::new(MToonDescriptor {
                transparent_with_z_write: true,
                ..Default::default()
            })),
            ..Default::default()
        })
        .unwrap();
        let id = fixture
            .world()
            .spawn((
                Mesh3d::from_mesh(geometry::cuboid(Vec3::ONE).unwrap()),
                Transform::from_xyz(0., 0., -4.),
                StandardMaterial::from_asset(Arc::new(material)),
            ))
            .id();
        let mut harness = fixture.start();
        harness.frame();
        harness.change(|world| world.get_mut::<Transform>(id).unwrap().translation.x = 0.25);
        harness.frame();
        let pixels = harness.readback();
        let center = ((EXTENT.height / 2) * EXTENT.width + EXTENT.width / 2) as usize;
        let motion = pixels.motion[center];
        assert!(pixels.depth[center] > 0.0);
        assert_eq!(motion[3], 1.0, "{samples:?} {motion:?}");
        assert!(motion[0] > 0.04 && motion[1].abs() < 0.001, "{motion:?}");
    }
}

#[test]
#[ignore = "requires native Vulkan"]
fn e13_equal_depth_transmission_owns_motion_and_normals_after_z_write() {
    for samples in [MsaaSamples::Off, MsaaSamples::X4] {
        check_transmission_surfaces(samples, false);
    }
}

#[test]
#[ignore = "requires native Vulkan"]
fn e15_foundry_x4_froxel_ssr_and_glass_publish_final_surfaces() {
    check_transmission_surfaces(MsaaSamples::X4, true);
}

fn check_transmission_surfaces(samples: MsaaSamples, foundry: bool) {
    use nara_asset::{
        BlendMode,
        model::{
            AlphaMode, MToonDescriptor, Material3dAsset, Material3dDescriptor, ShadingModel3d,
        },
    };
    let mut fixture = Fixture::new();
    fixture.observations.borrow_mut().capture_normals = true;
    let camera = fixture.camera(samples, ORTHO, Transform::IDENTITY);
    if foundry {
        let world = fixture.world();
        nara_world_3d::install_world_3d_features(
            world
                .non_send_mut::<RenderPassRegistry>()
                .view_pass_mut::<nara_render_3d::Gpu3dPass>(
                    nara_render_core::ViewPipelineId::RENDER_3D,
                )
                .unwrap(),
        );
        world.insert_resource(nara_render_3d::GpuDrivenConfig::new(
            nara_render_3d::GpuDrivenMode::Indirect,
        ));
        world.spawn(nara_world_3d::VolumetricFog3d::default());
        world.entity_mut(camera).insert((
            nara_render_3d::SsrSettings::default(),
            nara_render_3d::TaaSettings::default(),
        ));
        spawn_mesh(
            world,
            geometry::quad(Vec2::splat(4.)).unwrap(),
            Vec3::NEG_Z * 6.,
        );
    }
    let mesh = geometry::quad(Vec2::splat(2.)).unwrap();
    let tilted = MeshAsset::from_streams(
        mesh.positions().to_vec(),
        mesh.indices().clone(),
        MeshAttributes {
            normals: Some(vec![Vec3::new(0.6, 0., 0.8); 4]),
            ..mesh.attributes().clone()
        },
        mesh.topology(),
        Vec::new(),
    )
    .unwrap();
    let world = fixture.world();
    let layer = spawn_mesh(world, mesh, Vec3::NEG_Z * 4.);
    let glass = spawn_mesh(world, Arc::new(tilted), Vec3::NEG_Z * 4.);
    let material = |descriptor| {
        StandardMaterial::from_asset(Arc::new(Material3dAsset::new(descriptor).unwrap()))
    };
    world
        .entity_mut(layer)
        .insert(material(Material3dDescriptor {
            shading_model: ShadingModel3d::MToon,
            alpha_mode: AlphaMode::Blend(BlendMode::Straight),
            mtoon: Some(Box::new(MToonDescriptor {
                transparent_with_z_write: true,
                ..Default::default()
            })),
            ..Default::default()
        }));
    world
        .entity_mut(glass)
        .insert(material(Material3dDescriptor {
            transmission_factor: 1.,
            ..Default::default()
        }));
    let mut harness = fixture.start();
    harness.frame();
    harness.change(|world| {
        world.get_mut::<Transform>(layer).unwrap().translation.x = -0.25;
        world.get_mut::<Transform>(glass).unwrap().translation.x = 0.25;
    });
    let frame = harness.frame();
    let passes = frame.report.pass_ids(harness.target());
    let at = |name| passes.iter().position(|id| *id == PassId(name)).unwrap();
    assert!(at("3d.transparent_z_write") < at("3d.scene_color_mips"));
    if foundry {
        assert!(at("3d.cull_main") < at("nara.3d.ssr"));
        assert!(at("nara.3d.ssr") < at("3d.opaque_composite"));
        assert!(at("3d.opaque_composite") < at("3d.scene_color_mips"));
        assert!(at("3d.scene_color_mips") < at("nara.reconstruct"));
    }
    let pixels = harness.readback();
    let index = (48 * EXTENT.width + 64) as usize;
    let motion = pixels.motion[index];
    let normal = pixels.normal.unwrap()[index];
    assert_eq!(motion[3], 1.);
    assert_half(motion[0], 6. / 128.);
    assert_half(motion[2], 2.);
    assert!((normal[0] - 0.6).abs() < 0.005, "{samples:?} {normal:?}");
}
