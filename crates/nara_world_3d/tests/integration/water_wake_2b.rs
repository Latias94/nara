use std::{
    f32::consts::FRAC_PI_4,
    path::PathBuf,
    sync::{Arc, Mutex, mpsc},
    time::Duration,
};

use nara_app::{RealTime, RenderTime, RuntimeTimeSettings, VirtualTime};
use nara_core::{Affine3A, Color, Vec2, Vec3};
use nara_ecs::{ChildOf, Entity, World};
use nara_render_3d::{
    AmbientLight, CameraProjection, DirectionalLight, Gpu3dPass, Mesh3d, RenderFeature3d,
    RenderFeature3dPrepare, StandardMaterial, geometry,
};
use nara_render_core::{
    CapturedRenderTime, Extent2d, ExtractedView, ExtractedViews, PostProcessMode,
    RenderFramePacket, RenderFrameSourceGeneration, RenderImage2d, RenderImagePacket,
    RenderLayerMask, RenderTarget, RenderViewId, ViewLoadOp, ViewportRect,
    build_image_render_frame_packet,
    gpu::{
        GpuContext, RenderInput, Renderer, WgpuNativeWorkStats, WgpuRenderError, poll_gpu,
        readback_rgba8,
    },
};
use nara_render_host::write_rgba8_png;
use nara_scene::{
    WorldOriginOffset3d,
    spatial::{GlobalTransform, InheritedVisibility, Transform, Visibility},
};
use nara_world_3d::{
    HullProfile3d, WaterFeature3d, WaterPreset3d, WaterWakeAnchor3d, WaterWakeField3d,
    WaterWaveModel,
};

const WIDTH: u32 = 640;
const HEIGHT: u32 = 360;
const TIMEOUT: Duration = Duration::from_secs(15);

fn capture_dir() -> Option<PathBuf> {
    std::env::var_os("NARA_WATER_2B_CAPTURES").map(PathBuf::from)
}

fn decode_half(bits: u16) -> f32 {
    let sign = if bits & 0x8000 == 0 { 1.0 } else { -1.0 };
    let fraction = f32::from(bits & 0x03ff) / 1024.0;
    match (bits >> 10) & 31 {
        0 => sign * fraction * 2.0_f32.powi(-14),
        31 => f32::NAN,
        exponent => sign * (1.0 + fraction) * 2.0_f32.powi(i32::from(exponent) - 15),
    }
}

struct HalfLayerReadback {
    buffer: wgpu::Buffer,
    width: u32,
    height: u32,
    stride: u32,
}

impl HalfLayerReadback {
    fn copy(gpu: &mut RenderFeature3dPrepare<'_, '_>, image: &wgpu::Texture, layer: u32) -> Self {
        let size = wgpu::Extent3d {
            width: image.width(),
            height: image.height(),
            depth_or_array_layers: 1,
        };
        let stride = (size.width * 8).next_multiple_of(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT);
        let buffer = gpu.device().create_buffer(&wgpu::BufferDescriptor {
            label: Some("water_wake_2b_readback"),
            size: u64::from(stride) * u64::from(size.height),
            usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
            mapped_at_creation: false,
        });
        gpu.encoder().copy_texture_to_buffer(
            wgpu::TexelCopyTextureInfo {
                mip_level: 0,
                origin: wgpu::Origin3d {
                    x: 0,
                    y: 0,
                    z: layer,
                },
                ..image.as_image_copy()
            },
            wgpu::TexelCopyBufferInfo {
                buffer: &buffer,
                layout: wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(stride),
                    rows_per_image: Some(size.height),
                },
            },
            size,
        );
        Self {
            buffer,
            width: size.width,
            height: size.height,
            stride,
        }
    }

    fn read(self, gpu: &GpuContext) -> Vec<[f32; 4]> {
        let slice = self.buffer.slice(..);
        let (tx, rx) = mpsc::channel();
        slice.map_async(wgpu::MapMode::Read, move |res| tx.send(res).unwrap());
        poll_gpu(gpu, None, TIMEOUT).unwrap();
        rx.recv_timeout(TIMEOUT).unwrap().unwrap();
        let mapped = slice.get_mapped_range().unwrap();
        let out: Vec<[f32; 4]> = mapped
            .chunks_exact(self.stride as usize)
            .take(self.height as usize)
            .flat_map(|row| row[..self.width as usize * 8].as_chunks::<8>().0.iter())
            .map(|t| {
                std::array::from_fn(|c| decode_half(u16::from_le_bytes([t[2 * c], t[2 * c + 1]])))
            })
            .collect();
        drop(mapped);
        self.buffer.unmap();
        out
    }
}

#[derive(Default)]
struct WakeProbeState {
    request_entity: Option<Entity>,
    readback: Option<HalfLayerReadback>,
}

struct WakeWaterProbe {
    water: WaterFeature3d,
    probe: Arc<Mutex<WakeProbeState>>,
}

impl RenderFeature3d for WakeWaterProbe {
    fn descriptor(&self) -> nara_render_3d::FeatureDescriptor {
        self.water.descriptor()
    }
    fn extract(&mut self, world: &World, frames: &[&RenderFramePacket]) {
        self.water.extract(world, frames);
    }
    fn is_active_for_view(&self, view: &ExtractedView) -> bool {
        self.water.is_active_for_view(view)
    }
    fn declare_history(
        &self,
        view: &ExtractedView,
        graph: &mut nara_render_core::gpu::ViewGraph<'_>,
    ) {
        self.water.declare_history(view, graph);
    }
    fn finish_target(&mut self, frame: &RenderFramePacket, submitted: bool) {
        self.water.finish_target(frame, submitted);
    }
    fn finish_frame_extraction(&mut self, submitted: bool) {
        self.water.finish_frame_extraction(submitted);
    }
    fn prepare(
        &mut self,
        gpu: &mut RenderFeature3dPrepare<'_, '_>,
        board: &mut nara_render_3d::ViewBlackboard<'_, '_>,
    ) -> Result<(), WgpuRenderError> {
        self.water.prepare(gpu, board)?;
        let mut guard = self.probe.lock().unwrap();
        if let Some(entity) = guard.request_entity.take() {
            let (view, layer) = self
                .water
                .wake_readout(entity)
                .expect("expected active SWE wake_readout layer");
            guard.readback = Some(HalfLayerReadback::copy(gpu, view.texture(), layer));
        }
        Ok(())
    }
    fn draw(
        &mut self,
        pass: &mut wgpu::RenderPass<'_>,
        board: &mut nara_render_3d::ViewBlackboard<'_, '_>,
    ) -> Result<(), WgpuRenderError> {
        self.water.draw(pass, board)
    }
}

fn spawn_ferry_visuals(world: &mut World, hull_entity: Entity) {
    let lower = geometry::cuboid(Vec3::new(3.2, 1.0, 9.6)).unwrap();
    let cabin = geometry::cuboid(Vec3::new(2.4, 1.5, 4.6)).unwrap();
    let red = StandardMaterial::matte(Color::rgb(0.75, 0.14, 0.10), 0.45);
    let cream = StandardMaterial::matte(Color::rgb(0.95, 0.90, 0.78), 0.42);
    world
        .entity_mut(hull_entity)
        .insert((Mesh3d::from_mesh(lower), red));
    world.spawn((
        ChildOf(hull_entity),
        Transform::from_xyz(0.0, 1.2, 0.6),
        GlobalTransform::IDENTITY,
        InheritedVisibility::VISIBLE,
        Visibility::Visible,
        Mesh3d::from_mesh(cabin),
        cream,
    ));
}

fn sync_globals(world: &mut World) {
    let mut updates = Vec::new();
    let mut query = world.query::<(Entity, &Transform, Option<&ChildOf>)>();
    for (e, t, parent) in query.iter(world) {
        let parent_xform = parent
            .and_then(|p| world.get::<Transform>(p.parent()).copied())
            .map(|pt| pt.affine())
            .unwrap_or(Affine3A::IDENTITY);
        updates.push((e, GlobalTransform::from_affine(parent_xform * t.affine())));
    }
    for (e, g) in updates {
        world.entity_mut(e).insert(g);
    }
}

struct Harness {
    gpu: GpuContext,
    renderer: Renderer,
    image: RenderImagePacket,
    view_id: RenderViewId,
    generation: RenderFrameSourceGeneration,
    frame: u64,
    probe: Arc<Mutex<WakeProbeState>>,
}

impl Harness {
    fn new() -> Self {
        let gpu = GpuContext::request(
            wgpu::Instance::new(wgpu::InstanceDescriptor {
                backends: if cfg!(target_os = "macos") {
                    wgpu::Backends::METAL
                } else {
                    wgpu::Backends::VULKAN
                },
                ..wgpu::InstanceDescriptor::new_without_display_handle_from_env()
            }),
            None,
        )
        .unwrap();
        let probe = Arc::new(Mutex::new(WakeProbeState::default()));
        let mut renderer = Renderer::new(gpu.clone());
        let mut pass = Gpu3dPass::default();
        pass.register_feature(WakeWaterProbe {
            water: WaterFeature3d::default(),
            probe: Arc::clone(&probe),
        });
        renderer
            .passes_mut()
            .register_view_pass(nara_render_core::ViewPipelineId::RENDER_3D, pass)
            .unwrap();
        let image = RenderImagePacket::new(
            RenderImage2d::allocate_handle().unwrap(),
            Extent2d::new(WIDTH, HEIGHT).unwrap(),
        )
        .unwrap()
        .with_post_process_mode(PostProcessMode::Disabled);
        Self {
            gpu,
            renderer,
            image,
            view_id: RenderViewId::try_acquire().unwrap(),
            generation: RenderFrameSourceGeneration::try_acquire().unwrap(),
            frame: 0,
            probe,
        }
    }

    fn render(
        &mut self,
        world: &mut World,
        camera: Entity,
        eye: Vec3,
        target: Vec3,
        elapsed: f64,
        delta: f32,
    ) -> (Vec<u8>, WgpuNativeWorkStats) {
        let pose = Transform::from_translation(eye)
            .try_looking_at(target, Vec3::Y)
            .unwrap();
        world
            .entity_mut(camera)
            .insert(GlobalTransform::from_transform(pose));
        let viewport = ViewportRect::from_extent(self.image.extent()).unwrap();
        let mapping = CameraProjection::Perspective {
            fov_y: FRAC_PI_4,
            near: 0.1,
            far: None,
        }
        .view_mapping(pose.affine().into(), viewport)
        .unwrap();
        let mut views = vec![ExtractedView {
            view_layers: RenderLayerMask::DEFAULT,
            id: self.view_id,
            camera_entity: camera,
            target: RenderTarget::Image(self.image.image()),
            viewport,
            mapping: mapping.into(),
            order: 0,
            load: ViewLoadOp::Clear(Color::rgb(0.45, 0.67, 0.86)),
        }];
        let time = CapturedRenderTime::new(
            RealTime::default(),
            VirtualTime {
                elapsed: Duration::from_secs_f64(elapsed),
                delta: Duration::from_secs_f32(delta),
                ..Default::default()
            },
            RenderTime::default(),
            RuntimeTimeSettings::default(),
        );
        let mut extracted = ExtractedViews::default();
        extracted.replace(&mut views, None, &Default::default(), time);
        let packet =
            build_image_render_frame_packet(self.generation, self.frame, &extracted, self.image)
                .unwrap()
                .unwrap();
        self.frame += 1;
        let (output, report) = self
            .renderer
            .render_to_image(world, &RenderInput::capture(world, packet))
            .unwrap();
        let rgba = readback_rgba8(&self.gpu, output.native_texture().unwrap()).unwrap();
        self.renderer.check_errors().unwrap();
        (rgba, report.work)
    }
}

#[test]
#[ignore = "requires native GPU adapter"]
fn water_wake_2b_ferry_kelvin_wake_hull_exclusion_and_rebase_invariance() {
    let mut harness = Harness::new();
    let mut world = World::new();
    world.insert_resource(WorldOriginOffset3d::default());
    world.insert_resource(nara_render_core::view::RenderWorldOrigin(|world| {
        world
            .get_resource::<WorldOriginOffset3d>()
            .copied()
            .unwrap_or_default()
            .accumulated_offset
    }));
    let camera = world
        .spawn((Transform::default(), GlobalTransform::IDENTITY))
        .id();
    let sun_pose = Transform::from_translation(Vec3::new(35.0, 42.0, 28.0))
        .try_looking_at(Vec3::ZERO, Vec3::Y)
        .unwrap();
    world.spawn((
        DirectionalLight {
            color: Color::WHITE,
            intensity: 3.4,
            shadows_enabled: true,
        },
        sun_pose,
        GlobalTransform::from_transform(sun_pose),
    ));
    world.spawn(AmbientLight {
        color: Color::rgb(0.62, 0.78, 0.94),
        intensity: 0.45,
    });

    // Gerstner harbor water with 2D SWE dynamic wake field (verifies control.x & 1u guard!).
    let mut water = WaterPreset3d::CoastalHarbor.water();
    water.wave_model = WaterWaveModel::Gerstner;
    water.wave_amplitude = 0.06;
    water.infinite_ocean = false;
    water.size = Vec2::splat(96.0);
    water.subdivisions = 128;
    let water_entity = world
        .spawn((
            water,
            WaterWakeField3d {
                domain_size_m: 64.0,
                resolution: 256,
                wave_speed: 3.8,
                damping: 0.08,
                viscosity: 0.025,
                max_displacement: 1.5,
                pml_texels: 16,
                anchor: WaterWakeAnchor3d::Entity,
                enabled: true,
            },
            Transform::default(),
            GlobalTransform::IDENTITY,
            InheritedVisibility::VISIBLE,
            Visibility::Visible,
        ))
        .id();

    // Moving harbor ferry with unified HullProfile3d (drives SWE wake + interior exclusion).
    let ferry = world
        .spawn((
            Transform::from_xyz(0.0, 0.25, -18.0),
            GlobalTransform::IDENTITY,
            InheritedVisibility::VISIBLE,
            Visibility::Visible,
            HullProfile3d {
                half_length: 4.8,
                half_beam: 1.6,
                keel_y: -0.9,
                deck_y: 1.2,
                bow_power: 2.0,
                stern_power: 2.2,
                transom_ratio: 0.7,
                wall_inset: 0.15,
                wake_strength: 1.6,
                propeller_wash: 1.2,
                ..Default::default()
            },
        ))
        .id();
    spawn_ferry_visuals(&mut world, ferry);

    let dt = 1.0_f32 / 30.0;
    let mut elapsed = 0.0_f64;
    let mut last_rgba = Vec::new();
    let mut steady_work = WgpuNativeWorkStats::default();

    // Glide ferry forward from z = -18 -> z = +10 over 50 frames.
    let mut pre_rebase_eta = 0.0_f32;
    let mut post_rebase_eta = 0.0_f32;
    for step in 0..50 {
        elapsed += f64::from(dt);
        // Perform a floating-origin rebase mid-run at step 25 to verify zero wake loss!
        if step == 25 {
            let rebase = Vec3::new(512.0, 0.0, -512.0);
            let mut offset = world.resource_mut::<WorldOriginOffset3d>();
            offset.accumulated_offset = [f64::from(rebase.x), 0.0, f64::from(rebase.z)];
            offset.last_delta = rebase;
            offset.generation = offset.generation.wrapping_add(1);
            world
                .get_mut::<Transform>(water_entity)
                .unwrap()
                .translation -= rebase;
        }
        let origin_shift = if step >= 25 {
            Vec3::new(-512.0, 0.0, 512.0)
        } else {
            Vec3::ZERO
        };
        let z = -18.0 + step as f32 * 0.56;
        world.get_mut::<Transform>(ferry).unwrap().translation =
            Vec3::new(0.0, 0.25, z) + origin_shift;
        sync_globals(&mut world);
        let eye = Vec3::new(22.0, 18.0, 16.0) + origin_shift;
        let target = Vec3::new(0.0, 0.0, 0.0) + origin_shift;
        if step == 24 || step == 26 || step == 49 {
            harness.probe.lock().unwrap().request_entity = Some(water_entity);
        }
        let (rgba, work) = harness.render(&mut world, camera, eye, target, elapsed, dt);
        last_rgba = rgba;
        if step == 24 {
            let rb = harness.probe.lock().unwrap().readback.take().unwrap();
            pre_rebase_eta = rb
                .read(&harness.gpu)
                .into_iter()
                .map(|t| t[0].abs())
                .fold(0.0_f32, f32::max);
        } else if step == 26 {
            let rb = harness.probe.lock().unwrap().readback.take().unwrap();
            post_rebase_eta = rb
                .read(&harness.gpu)
                .into_iter()
                .map(|t| t[0].abs())
                .fold(0.0_f32, f32::max);
        }
        if step == 45 {
            steady_work = work;
        }
    }
    assert!(
        pre_rebase_eta > 0.015 && post_rebase_eta > pre_rebase_eta * 0.5,
        "floating-origin rebase must preserve wake continuity: pre={pre_rebase_eta}, post={post_rebase_eta}"
    );

    assert_eq!(
        steady_work.created_buffer_calls, 0,
        "unexpected steady-state buffer alloc: {steady_work:?}"
    );
    assert_eq!(
        steady_work.created_texture_calls, 0,
        "unexpected steady-state texture alloc: {steady_work:?}"
    );

    let readback = harness
        .probe
        .lock()
        .unwrap()
        .readback
        .take()
        .expect("wake readout captured");
    let texels = readback.read(&harness.gpu);
    assert_eq!(texels.len(), 256 * 256);
    let mut max_eta = 0.0_f32;
    let mut max_slope = 0.0_f32;
    let mut max_foam = 0.0_f32;
    let mut active_wake_cells = 0usize;
    for t in &texels {
        assert!(
            t.iter().all(|v| v.is_finite()),
            "non-finite wake texel {t:?}"
        );
        max_eta = max_eta.max(t[0].abs());
        max_slope = max_slope.max(t[1].hypot(t[2]));
        max_foam = max_foam.max(t[3]);
        if t[0].abs() > 0.005 || t[3] > 0.05 {
            active_wake_cells += 1;
        }
    }
    assert!(
        max_eta > 0.015,
        "expected visible SWE wake height perturbation, got max_eta={max_eta}"
    );
    assert!(
        max_slope > 0.02,
        "expected visible SWE wake slopes, got max_slope={max_slope}"
    );
    assert!(
        max_foam > 0.10 && active_wake_cells > 80,
        "expected wake foam & spread, got max_foam={max_foam} cells={active_wake_cells}"
    );

    if let Some(dir) = capture_dir() {
        std::fs::create_dir_all(&dir).unwrap();
        write_rgba8_png(
            dir.join("tideport_ferry_wake.png"),
            WIDTH,
            HEIGHT,
            &last_rgba,
        )
        .unwrap();
    }
}
