use std::{
    f32::consts::FRAC_PI_4,
    path::PathBuf,
    sync::{Arc, Mutex, mpsc},
    time::Duration,
};

use nara_app::{RealTime, RenderTime, RuntimeTimeSettings, VirtualTime};
use nara_core::{Color, Vec2, Vec3};
use nara_ecs::{Entity, World};
use nara_render_3d::{
    AmbientLight, CameraCut3d, CameraProjection, DirectionalLight, Gpu3dPass, Mesh3d,
    RenderFeature3d, RenderFeature3dPrepare, StandardMaterial, geometry,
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
use nara_scene::spatial::{GlobalTransform, InheritedVisibility, Transform, Visibility};
use nara_world_3d::{
    Heightfield3dAsset, ShallowWaterBoundary3d, ShallowWaterDomain3d, ShallowWaterFeature3d,
    ShallowWaterInitialFill3d, Terrain3d, TerrainFeature3d, Water3d, WaterFeature3d,
    WaterWakeAnchor3d, WaterWakeField3d, Waterfall3d, WaterfallCrestPoint3d, WaterfallFeature3d,
};

const WIDTH: u32 = 640;
const HEIGHT: u32 = 360;
const TIMEOUT: Duration = Duration::from_secs(15);

fn capture_dir() -> Option<PathBuf> {
    std::env::var_os("NARA_WATER_2B_CAPTURES").map(PathBuf::from)
}

struct Float4Readback {
    buffer: wgpu::Buffer,
    width: u32,
    height: u32,
    stride: u32,
}

impl Float4Readback {
    fn copy(gpu: &mut RenderFeature3dPrepare<'_, '_>, tex: &wgpu::Texture) -> Self {
        let width = tex.width();
        let height = tex.height();
        let stride = (width * 16).next_multiple_of(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT);
        let buffer = gpu.device().create_buffer(&wgpu::BufferDescriptor {
            label: Some("shallow_water_2b_readback"),
            size: u64::from(stride) * u64::from(height),
            usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
            mapped_at_creation: false,
        });
        gpu.encoder().copy_texture_to_buffer(
            tex.as_image_copy(),
            wgpu::TexelCopyBufferInfo {
                buffer: &buffer,
                layout: wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(stride),
                    rows_per_image: Some(height),
                },
            },
            wgpu::Extent3d {
                width,
                height,
                depth_or_array_layers: 1,
            },
        );
        Self {
            buffer,
            width,
            height,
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
            .flat_map(|row| row[..self.width as usize * 16].as_chunks::<16>().0.iter())
            .map(|bytes| *bytemuck::from_bytes::<[f32; 4]>(bytes))
            .collect();
        drop(mapped);
        self.buffer.unmap();
        out
    }
}

#[derive(Default)]
struct SweProbeState {
    request_entity: Option<Entity>,
    readback: Option<Float4Readback>,
}

struct SweProbe {
    inner: ShallowWaterFeature3d,
    probe: Arc<Mutex<SweProbeState>>,
}

impl RenderFeature3d for SweProbe {
    fn descriptor(&self) -> nara_render_3d::FeatureDescriptor {
        self.inner.descriptor()
    }
    fn extract(&mut self, world: &World, frames: &[&RenderFramePacket]) {
        self.inner.extract(world, frames);
    }
    fn is_active_for_view(&self, view: &ExtractedView) -> bool {
        self.inner.is_active_for_view(view)
    }
    fn prepare(
        &mut self,
        gpu: &mut RenderFeature3dPrepare<'_, '_>,
        board: &mut nara_render_3d::ViewBlackboard<'_, '_>,
    ) -> Result<(), WgpuRenderError> {
        self.inner.prepare(gpu, board)?;
        let mut guard = self.probe.lock().unwrap();
        if let Some(entity) = guard.request_entity.take() {
            let tex = self
                .inner
                .state_texture(entity)
                .expect("expected live ShallowWaterDomain3d state_a");
            guard.readback = Some(Float4Readback::copy(gpu, tex));
        }
        Ok(())
    }
    fn draw(
        &mut self,
        pass: &mut wgpu::RenderPass<'_>,
        board: &mut nara_render_3d::ViewBlackboard<'_, '_>,
    ) -> Result<(), WgpuRenderError> {
        self.inner.draw(pass, board)
    }
    fn finish_target(&mut self, frame: &RenderFramePacket, submitted: bool) {
        self.inner.finish_target(frame, submitted);
    }
    fn finish_frame_extraction(&mut self, submitted: bool) {
        self.inner.finish_frame_extraction(submitted);
    }
}

struct Harness {
    gpu: GpuContext,
    renderer: Renderer,
    image: RenderImagePacket,
    view_id: RenderViewId,
    generation: RenderFrameSourceGeneration,
    frame: u64,
    probe: Arc<Mutex<SweProbeState>>,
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
        let probe = Arc::new(Mutex::new(SweProbeState::default()));
        let mut renderer = Renderer::new(gpu.clone());
        let mut pass = Gpu3dPass::default();
        pass.register_feature(TerrainFeature3d::default());
        pass.register_feature(WaterFeature3d::default());
        pass.register_feature(SweProbe {
            inner: ShallowWaterFeature3d::default(),
            probe: Arc::clone(&probe),
        });
        pass.register_feature(WaterfallFeature3d::default());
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
            load: ViewLoadOp::Clear(Color::rgb(0.42, 0.64, 0.84)),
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
fn shallow_water_2b_dam_break_indirect_cfl_and_camera_cut_persistence() {
    let mut harness = Harness::new();
    let mut world = World::new();
    let camera = world
        .spawn((Transform::default(), GlobalTransform::IDENTITY))
        .id();
    let sun_pose = Transform::from_translation(Vec3::new(28.0, 40.0, 22.0))
        .try_looking_at(Vec3::ZERO, Vec3::Y)
        .unwrap();
    world.spawn((
        DirectionalLight {
            color: Color::WHITE,
            intensity: 3.2,
            shadows_enabled: true,
        },
        sun_pose,
        GlobalTransform::from_transform(sun_pose),
    ));
    world.spawn(AmbientLight {
        color: Color::rgb(0.65, 0.78, 0.90),
        intensity: 0.45,
    });

    let cols = 65usize;
    let rows = 65usize;
    let mut heights = vec![0.0_f32; cols * rows];
    for iz in 0..rows {
        for ix in 0..cols {
            let u = ix as f32 / (cols - 1) as f32 - 0.5;
            let v = iz as f32 / (rows - 1) as f32 - 0.5;
            let rim = (u.abs().max(v.abs()) - 0.42).max(0.0) * 18.0;
            let mound_r = (u - 0.14).hypot(v - 0.02);
            let mound = 2.6 * (-mound_r * mound_r * 90.0).exp();
            heights[iz * cols + ix] = rim + mound;
        }
    }
    let hf = Heightfield3dAsset::new(rows, cols, Vec2::splat(32.0), 1.0, heights.into()).unwrap();
    world.spawn((
        Terrain3d::new(hf),
        Transform::default(),
        GlobalTransform::IDENTITY,
        InheritedVisibility::VISIBLE,
        Visibility::Visible,
    ));

    let domain = world
        .spawn((
            ShallowWaterDomain3d {
                size: Vec2::splat(26.0),
                resolution: 128,
                manning_n: 0.018,
                boundary_mode: ShallowWaterBoundary3d::ClosedWall,
                initial_fill: ShallowWaterInitialFill3d::DamSplit {
                    split_axis_x: true,
                    split_local: -3.0,
                    low_stage_y: 0.0,
                    high_stage_y: 2.3,
                },
                ..Default::default()
            },
            Transform::default(),
            GlobalTransform::IDENTITY,
            InheritedVisibility::VISIBLE,
            Visibility::Visible,
        ))
        .id();

    let dt = 1.0_f32 / 30.0;
    let mut elapsed = 0.0_f64;
    let eye = Vec3::new(0.0, 19.0, 24.0);
    let target = Vec3::new(0.0, 0.5, 0.0);

    harness.probe.lock().unwrap().request_entity = Some(domain);
    let _ = harness.render(&mut world, camera, eye, target, elapsed, 0.0);
    let initial_cells = harness
        .probe
        .lock()
        .unwrap()
        .readback
        .take()
        .unwrap()
        .read(&harness.gpu);
    let initial_vol: f64 = initial_cells.iter().map(|c| f64::from(c[0])).sum();
    assert!(initial_vol > 1000.0);

    let mut steady_work = WgpuNativeWorkStats::default();
    let mut last_rgba = Vec::new();
    for step in 1..=55 {
        elapsed += f64::from(dt);
        if step == 30 {
            world.entity_mut(camera).insert(CameraCut3d::default());
        } else if step == 31 {
            world.entity_mut(camera).remove::<CameraCut3d>();
        }
        if step == 55 {
            harness.probe.lock().unwrap().request_entity = Some(domain);
        }
        let (rgba, work) = harness.render(&mut world, camera, eye, target, elapsed, dt);
        last_rgba = rgba;
        if step == 50 {
            steady_work = work;
        }
    }

    assert_eq!(steady_work.created_buffer_calls, 0, "{steady_work:?}");
    assert_eq!(steady_work.created_texture_calls, 0, "{steady_work:?}");

    let final_cells = harness
        .probe
        .lock()
        .unwrap()
        .readback
        .take()
        .unwrap()
        .read(&harness.gpu);
    let final_vol: f64 = final_cells.iter().map(|c| f64::from(c[0])).sum();
    let rel_err = (final_vol - initial_vol).abs() / initial_vol;
    assert!(
        rel_err < 1.0e-3,
        "GPU dam-break mass drift: initial={initial_vol} final={final_vol} rel_err={rel_err}"
    );
    let mut wet_right = 0usize;
    for iz in 0..128usize {
        for ix in 72..120usize {
            let c = final_cells[iz * 128 + ix];
            assert!(c.iter().all(|v| v.is_finite()) && c[0] >= 0.0);
            if c[0] > 0.10 {
                wet_right += 1;
            }
        }
    }
    assert!(
        wet_right > 1500,
        "dam-break surge failed to flood dry side (or reset on CameraCut): wet_right={wet_right}"
    );

    if let Some(dir) = capture_dir() {
        std::fs::create_dir_all(&dir).unwrap();
        write_rgba8_png(
            dir.join("shallow_water_dam_break.png"),
            WIDTH,
            HEIGHT,
            &last_rgba,
        )
        .unwrap();
    }
}

#[test]
#[ignore = "requires native GPU adapter"]
fn shallow_water_2b_ballistic_waterfall_plunge_coupling() {
    let mut harness = Harness::new();
    let mut world = World::new();
    let camera = world
        .spawn((Transform::default(), GlobalTransform::IDENTITY))
        .id();
    let sun_pose = Transform::from_translation(Vec3::new(-24.0, 36.0, 26.0))
        .try_looking_at(Vec3::ZERO, Vec3::Y)
        .unwrap();
    world.spawn((
        DirectionalLight {
            color: Color::WHITE,
            intensity: 3.6,
            shadows_enabled: true,
        },
        sun_pose,
        GlobalTransform::from_transform(sun_pose),
    ));
    world.spawn(AmbientLight {
        color: Color::rgb(0.60, 0.76, 0.90),
        intensity: 0.45,
    });

    let cliff_mesh = geometry::cuboid(Vec3::new(16.0, 10.0, 6.0)).unwrap();
    let cliff_mat = StandardMaterial::matte(Color::rgb(0.18, 0.21, 0.24), 0.88);
    world.spawn((
        Transform::from_xyz(0.0, 4.5, -4.5),
        GlobalTransform::from(Transform::from_xyz(0.0, 4.5, -4.5)),
        InheritedVisibility::VISIBLE,
        Visibility::Visible,
        Mesh3d::from_mesh(cliff_mesh),
        cliff_mat,
    ));
    let floor_mesh = geometry::cuboid(Vec3::new(26.0, 0.5, 22.0)).unwrap();
    world.spawn((
        Transform::from_xyz(0.0, -0.25, 4.0),
        GlobalTransform::from(Transform::from_xyz(0.0, -0.25, 4.0)),
        InheritedVisibility::VISIBLE,
        Visibility::Visible,
        Mesh3d::from_mesh(floor_mesh),
        StandardMaterial::matte(Color::rgb(0.24, 0.28, 0.25), 0.85),
    ));

    world.spawn((
        Waterfall3d {
            crest: vec![
                WaterfallCrestPoint3d {
                    position: Vec3::new(-3.2, 9.0, -1.4),
                    launch_direction: Vec3::Z,
                    launch_speed: 2.6,
                    sheet_thickness: 0.45,
                    plunge_y: 0.0,
                },
                WaterfallCrestPoint3d {
                    position: Vec3::new(0.0, 9.2, -1.2),
                    launch_direction: Vec3::Z,
                    launch_speed: 3.0,
                    sheet_thickness: 0.55,
                    plunge_y: 0.0,
                },
                WaterfallCrestPoint3d {
                    position: Vec3::new(3.2, 9.0, -1.4),
                    launch_direction: Vec3::Z,
                    launch_speed: 2.6,
                    sheet_thickness: 0.45,
                    plunge_y: 0.0,
                },
            ],
            plunge_strength: 1.5,
            ..Default::default()
        },
        InheritedVisibility::VISIBLE,
        Visibility::Visible,
    ));

    let pool = world
        .spawn((
            ShallowWaterDomain3d {
                size: Vec2::splat(20.0),
                resolution: 128,
                boundary_mode: ShallowWaterBoundary3d::ClosedWall,
                initial_fill: ShallowWaterInitialFill3d::UniformDepth { depth: 0.35 },
                ..Default::default()
            },
            Transform::from_xyz(0.0, 0.0, 4.0),
            GlobalTransform::from(Transform::from_xyz(0.0, 0.0, 4.0)),
            InheritedVisibility::VISIBLE,
            Visibility::Visible,
        ))
        .id();

    let lagoon = Water3d {
        size: Vec2::splat(40.0),
        wave_amplitude: 0.03,
        ..Default::default()
    };
    world.spawn((
        lagoon,
        WaterWakeField3d {
            domain_size_m: 32.0,
            resolution: 128,
            anchor: WaterWakeAnchor3d::Entity,
            ..Default::default()
        },
        Transform::from_xyz(0.0, -0.05, 8.0),
        GlobalTransform::from(Transform::from_xyz(0.0, -0.05, 8.0)),
        InheritedVisibility::VISIBLE,
        Visibility::Visible,
    ));

    let dt = 1.0_f32 / 30.0;
    let mut elapsed = 0.0_f64;
    let eye = Vec3::new(11.0, 8.5, 17.0);
    let target = Vec3::new(0.0, 3.8, 1.5);

    harness.probe.lock().unwrap().request_entity = Some(pool);
    let _ = harness.render(&mut world, camera, eye, target, elapsed, 0.0);
    let initial_vol: f64 = harness
        .probe
        .lock()
        .unwrap()
        .readback
        .take()
        .unwrap()
        .read(&harness.gpu)
        .iter()
        .map(|c| f64::from(c[0]))
        .sum();

    let mut steady_work = WgpuNativeWorkStats::default();
    let mut last_rgba = Vec::new();
    for step in 1..=45 {
        elapsed += f64::from(dt);
        if step == 45 {
            harness.probe.lock().unwrap().request_entity = Some(pool);
        }
        let (rgba, work) = harness.render(&mut world, camera, eye, target, elapsed, dt);
        last_rgba = rgba;
        if step == 40 {
            steady_work = work;
        }
    }

    assert_eq!(steady_work.created_buffer_calls, 0, "{steady_work:?}");
    assert_eq!(steady_work.created_texture_calls, 0, "{steady_work:?}");

    let final_cells = harness
        .probe
        .lock()
        .unwrap()
        .readback
        .take()
        .unwrap()
        .read(&harness.gpu);
    let final_vol: f64 = final_cells.iter().map(|c| f64::from(c[0])).sum();
    let max_foam = final_cells.iter().map(|c| c[3]).fold(0.0_f32, f32::max);
    assert!(
        final_vol > initial_vol + 40.0,
        "waterfall plunge failed to feed shallow-water basin: initial={initial_vol} final={final_vol}"
    );
    assert!(
        max_foam > 0.25,
        "expected plunge-pool aeration foam, got {max_foam}"
    );

    if let Some(dir) = capture_dir() {
        std::fs::create_dir_all(&dir).unwrap();
        write_rgba8_png(
            dir.join("ballistic_waterfall_plunge.png"),
            WIDTH,
            HEIGHT,
            &last_rgba,
        )
        .unwrap();
    }
}

#[test]
#[ignore = "requires native GPU adapter"]
fn shallow_water_2b_multi_view_steps_domain_once_per_frame() {
    // P1-4: identical dam-break domain rendered by 1 view vs 2 simultaneous views must produce
    // bit-identical `state_a` after 8 frames (zero double-advancement across views).
    let run = |two_views: bool| -> Vec<[f32; 4]> {
        let mut harness = Harness::new();
        let mut world = World::new();
        let cam_a = world
            .spawn((Transform::default(), GlobalTransform::IDENTITY))
            .id();
        let cam_b = world
            .spawn((Transform::default(), GlobalTransform::IDENTITY))
            .id();
        let view_b = RenderViewId::try_acquire().unwrap();
        let sun_pose = Transform::from_translation(Vec3::new(20.0, 35.0, 15.0))
            .try_looking_at(Vec3::ZERO, Vec3::Y)
            .unwrap();
        world.spawn((
            DirectionalLight {
                color: Color::WHITE,
                intensity: 3.0,
                ..Default::default()
            },
            sun_pose,
            GlobalTransform::from_transform(sun_pose),
            InheritedVisibility::VISIBLE,
            Visibility::Visible,
        ));
        let domain = world
            .spawn((
                ShallowWaterDomain3d {
                    size: Vec2::splat(16.0),
                    resolution: 64,
                    initial_fill: ShallowWaterInitialFill3d::DamSplit {
                        split_axis_x: true,
                        split_local: 0.0,
                        low_stage_y: 0.2,
                        high_stage_y: 2.0,
                    },
                    boundary_mode: ShallowWaterBoundary3d::ClosedWall,
                    ..Default::default()
                },
                Transform::default(),
                GlobalTransform::IDENTITY,
                InheritedVisibility::VISIBLE,
                Visibility::Visible,
            ))
            .id();
        let dt = 1.0_f32 / 30.0;
        let viewport = ViewportRect::from_extent(harness.image.extent()).unwrap();
        for step in 0..8u32 {
            let elapsed = f64::from(dt) * f64::from(step + 1);
            let pose_a = Transform::from_translation(Vec3::new(0.0, 16.0, 16.0))
                .try_looking_at(Vec3::ZERO, Vec3::Y)
                .unwrap();
            world
                .entity_mut(cam_a)
                .insert(GlobalTransform::from_transform(pose_a));
            let mapping_a = CameraProjection::Perspective {
                fov_y: FRAC_PI_4,
                near: 0.25,
                far: Some(200.0),
            }
            .view_mapping(pose_a.affine().into(), viewport)
            .unwrap();
            let mut views = vec![ExtractedView {
                view_layers: RenderLayerMask::DEFAULT,
                id: harness.view_id,
                camera_entity: cam_a,
                target: RenderTarget::Image(harness.image.image()),
                viewport,
                mapping: mapping_a.into(),
                order: 0,
                load: ViewLoadOp::Clear(Color::rgb(0.45, 0.68, 0.88)),
            }];
            if two_views {
                let pose_b = Transform::from_translation(Vec3::new(16.0, 16.0, 0.0))
                    .try_looking_at(Vec3::ZERO, Vec3::Y)
                    .unwrap();
                world
                    .entity_mut(cam_b)
                    .insert(GlobalTransform::from_transform(pose_b));
                let mapping_b = CameraProjection::Perspective {
                    fov_y: FRAC_PI_4,
                    near: 0.25,
                    far: Some(200.0),
                }
                .view_mapping(pose_b.affine().into(), viewport)
                .unwrap();
                views.push(ExtractedView {
                    view_layers: RenderLayerMask::DEFAULT,
                    id: view_b,
                    camera_entity: cam_b,
                    target: RenderTarget::Image(harness.image.image()),
                    viewport,
                    mapping: mapping_b.into(),
                    order: 1,
                    load: ViewLoadOp::Clear(Color::rgb(0.45, 0.68, 0.88)),
                });
            }
            if step == 7 {
                harness.probe.lock().unwrap().request_entity = Some(domain);
            }
            let time = CapturedRenderTime::new(
                RealTime::default(),
                VirtualTime {
                    elapsed: Duration::from_secs_f64(elapsed),
                    delta: Duration::from_secs_f32(dt),
                    ..Default::default()
                },
                RenderTime::default(),
                RuntimeTimeSettings::default(),
            );
            let mut extracted = ExtractedViews::default();
            extracted.replace(&mut views, None, &Default::default(), time);
            let packet = build_image_render_frame_packet(
                harness.generation,
                harness.frame,
                &extracted,
                harness.image,
            )
            .unwrap()
            .unwrap();
            harness.frame += 1;
            let (_output, report) = harness
                .renderer
                .render_to_image(&world, &RenderInput::capture(&world, packet))
                .unwrap();
            poll_gpu(&harness.gpu, report.submission.clone(), TIMEOUT).unwrap();
            harness.renderer.poll_gpu().unwrap();
            harness.renderer.check_errors().unwrap();
        }
        harness
            .probe
            .lock()
            .unwrap()
            .readback
            .take()
            .expect("state_a readback")
            .read(&harness.gpu)
    };

    let one_view = run(false);
    let two_views = run(true);
    assert_eq!(one_view.len(), two_views.len());
    let mut max_diff = 0.0_f32;
    let mut max_h = 0.0_f32;
    for (a, b) in one_view.iter().zip(&two_views) {
        max_h = max_h.max(a[0]);
        for c in 0..4 {
            max_diff = max_diff.max((a[c] - b[c]).abs());
        }
    }
    assert!(
        max_h > 0.5,
        "expected active dam-break water, got max_h={max_h}"
    );
    assert!(
        max_diff < 1.0e-5,
        "2-view rendering double-advanced shallow water domain: max_diff={max_diff}"
    );
}
