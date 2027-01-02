use std::{
    f32::consts::FRAC_PI_4,
    path::PathBuf,
    sync::{Arc, Mutex, mpsc},
    time::Duration,
};

use nara_app::{RealTime, RenderTime, RuntimeTimeSettings, VirtualTime};
use nara_core::{Color, Vec2, Vec3};
use nara_ecs::World;
use nara_render_3d::{
    AmbientLight, CameraProjection, DirectionalLight, FeatureDescriptor, FeatureFlags, FeatureHook,
    FeatureTextureRead, Gpu3dPass, RenderFeature3d, RenderFeature3dPrepare, RenderFeature3dStage,
    ViewBlackboard, WorldAccumulationFieldMetadata, WorldFieldShared,
};
use nara_render_core::{
    CapturedRenderTime, Extent2d, ExtractedView, ExtractedViews, PostProcessMode,
    RenderFrameSourceGeneration, RenderImage2d, RenderImagePacket, RenderLayerMask, RenderTarget,
    RenderViewId, ViewLoadOp, ViewportRect, build_image_render_frame_packet,
    gpu::{
        GpuContext, RenderInput, Renderer, WgpuNativeWorkStats, WgpuRenderError, poll_gpu,
        readback_rgba8,
    },
};
use nara_render_host::write_rgba8_png;
use nara_scene::spatial::{GlobalTransform, InheritedVisibility, Transform, Visibility};
use nara_world_3d::{
    Heightfield3dAsset, OceanSpectrumConfig, Terrain3d, Water3d, WaterWaveModel,
    install_world_3d_features,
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

struct AccumReadback {
    buffer: wgpu::Buffer,
    width: u32,
    height: u32,
    stride: u32,
    metadata: WorldAccumulationFieldMetadata,
}

impl AccumReadback {
    fn copy(
        gpu: &mut RenderFeature3dPrepare<'_, '_>,
        tex: &wgpu::Texture,
        metadata: WorldAccumulationFieldMetadata,
    ) -> Self {
        let width = tex.width();
        let height = tex.height();
        let stride = (width * 8).next_multiple_of(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT);
        let buffer = gpu.device().create_buffer(&wgpu::BufferDescriptor {
            label: Some("shoaling_wetness_accum_readback"),
            size: u64::from(stride) * u64::from(height),
            usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
            mapped_at_creation: false,
        });
        gpu.encoder().copy_texture_to_buffer(
            wgpu::TexelCopyTextureInfo {
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                ..tex.as_image_copy()
            },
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
            metadata,
        }
    }

    fn read(self, gpu: &GpuContext) -> (Vec<[f32; 4]>, u32, u32, WorldAccumulationFieldMetadata) {
        let slice = self.buffer.slice(..);
        let (tx, rx) = mpsc::channel();
        slice.map_async(wgpu::MapMode::Read, move |res| tx.send(res).unwrap());
        poll_gpu(gpu, None, TIMEOUT).unwrap();
        rx.recv_timeout(TIMEOUT).unwrap().unwrap();
        let mapped = slice.get_mapped_range().unwrap();
        let pixels: Vec<[f32; 4]> = mapped
            .chunks_exact(self.stride as usize)
            .take(self.height as usize)
            .flat_map(|row| row[..self.width as usize * 8].as_chunks::<8>().0.iter())
            .map(|t| {
                std::array::from_fn(|c| decode_half(u16::from_le_bytes([t[2 * c], t[2 * c + 1]])))
            })
            .collect();
        drop(mapped);
        self.buffer.unmap();
        (pixels, self.width, self.height, self.metadata)
    }
}

#[derive(Default)]
struct AccumProbeState {
    capture: bool,
    readback: Option<AccumReadback>,
}

struct AccumProbe(Arc<Mutex<AccumProbeState>>);

impl RenderFeature3d for AccumProbe {
    fn descriptor(&self) -> FeatureDescriptor {
        FeatureDescriptor {
            flags: FeatureFlags::COMPUTE_ONLY | FeatureFlags::EARLY_COMPUTE,
            shared_reads: &[FeatureTextureRead {
                key: WorldFieldShared::ACCUMULATION,
                hook: FeatureHook::Compute,
                optional: false,
            }],
            ..FeatureDescriptor::new(RenderFeature3dStage::AfterOpaque)
        }
    }

    fn compute(
        &mut self,
        gpu: &mut RenderFeature3dPrepare<'_, '_>,
        board: &mut ViewBlackboard<'_, '_>,
    ) -> Result<(), WgpuRenderError> {
        let mut guard = self.0.lock().unwrap();
        if guard.capture {
            guard.capture = false;
            let field = board
                .submission_field(WorldFieldShared::ACCUMULATION)?
                .expect("auto-activated shoreline ACCUMULATION must be published");
            let meta = *board
                .get::<WorldAccumulationFieldMetadata>()
                .expect("WorldAccumulationFieldMetadata");
            guard.readback = Some(AccumReadback::copy(
                gpu,
                field.texture.texture.expect("backing texture"),
                meta,
            ));
        }
        Ok(())
    }
}

#[test]
#[ignore = "requires native GPU adapter"]
fn water_shoaling_wetness_2b_auto_shoreline_wetness_and_beach_surf() {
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
    let probe = Arc::new(Mutex::new(AccumProbeState::default()));
    let mut renderer = Renderer::new(gpu.clone());
    let mut pass = Gpu3dPass::default();
    install_world_3d_features(&mut pass);
    pass.register_feature(AccumProbe(Arc::clone(&probe)));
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

    let mut world = World::new();
    let camera = world
        .spawn((Transform::default(), GlobalTransform::IDENTITY))
        .id();
    let sun_pose = Transform::from_translation(Vec3::new(30.0, 36.0, 20.0))
        .try_looking_at(Vec3::ZERO, Vec3::Y)
        .unwrap();
    world.spawn((
        DirectionalLight {
            color: Color::WHITE,
            intensity: 3.5,
            shadows_enabled: true,
        },
        sun_pose,
        GlobalTransform::from_transform(sun_pose),
    ));
    world.spawn(AmbientLight {
        color: Color::rgb(0.62, 0.78, 0.94),
        intensity: 0.45,
    });

    // Gently sloping sandy beach rising along +Z from y = -3.0 m seabed to y = +4.2 m dune.
    // Note: NO explicit SurfaceAccumulation3d component -> tests P0-3 auto-activated shoreline wetness!
    let cols = 65usize;
    let rows = 65usize;
    let mut heights = vec![0.0_f32; cols * rows];
    for iz in 0..rows {
        let vz = iz as f32 / (rows - 1) as f32;
        for ix in 0..cols {
            let ux = ix as f32 / (cols - 1) as f32 - 0.5;
            let cove = 0.35 * (ux * 5.0).cos();
            heights[iz * cols + ix] = -3.0 + vz * 7.2 + cove;
        }
    }
    let hf = Heightfield3dAsset::new(rows, cols, Vec2::splat(64.0), 1.0, heights.into()).unwrap();
    world.spawn((
        Terrain3d::new(hf),
        Transform::default(),
        GlobalTransform::IDENTITY,
        InheritedVisibility::VISIBLE,
        Visibility::Visible,
    ));

    // Rolling FFT ocean surf shoaling onto the beach at y = 0.0.
    let ocean = Water3d {
        size: Vec2::splat(64.0),
        subdivisions: 128,
        wave_model: WaterWaveModel::FftSpectrum(OceanSpectrumConfig {
            wind_speed: 10.5,
            wind_direction: Vec2::new(0.0, 1.0),
            amplitude_scale: 1.15,
            foam_strength: 1.25,
            ..Default::default()
        }),
        ..Default::default()
    };
    world.spawn((
        ocean,
        Transform::default(),
        GlobalTransform::IDENTITY,
        InheritedVisibility::VISIBLE,
        Visibility::Visible,
    ));

    let viewport = ViewportRect::from_extent(image.extent()).unwrap();
    let eye = Vec3::new(18.0, 11.5, 18.0);
    let target = Vec3::new(0.0, 0.2, -2.0);
    let pose = Transform::from_translation(eye)
        .try_looking_at(target, Vec3::Y)
        .unwrap();
    world
        .entity_mut(camera)
        .insert(GlobalTransform::from_transform(pose));
    let mapping = CameraProjection::Perspective {
        fov_y: FRAC_PI_4,
        near: 0.1,
        far: None,
    }
    .view_mapping(pose.affine().into(), viewport)
    .unwrap();

    let view_id = RenderViewId::try_acquire().unwrap();
    let generation = RenderFrameSourceGeneration::try_acquire().unwrap();
    let dt = 1.0_f32 / 30.0;
    let mut elapsed = 0.0_f64;
    let mut steady_work = WgpuNativeWorkStats::default();
    let mut last_rgba = Vec::new();

    for frame in 0..20u64 {
        elapsed += f64::from(dt);
        if frame == 19 {
            probe.lock().unwrap().capture = true;
        }
        let mut views = vec![ExtractedView {
            view_layers: RenderLayerMask::DEFAULT,
            id: view_id,
            camera_entity: camera,
            target: RenderTarget::Image(image.image()),
            viewport,
            mapping: mapping.into(),
            order: 0,
            load: ViewLoadOp::Clear(Color::rgb(0.45, 0.68, 0.88)),
        }];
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
        let packet = build_image_render_frame_packet(generation, frame, &extracted, image)
            .unwrap()
            .unwrap();
        let (output, report) = renderer
            .render_to_image(&world, &RenderInput::capture(&world, packet))
            .unwrap();
        last_rgba = readback_rgba8(&gpu, output.native_texture().unwrap()).unwrap();
        renderer.check_errors().unwrap();
        if frame == 16 {
            steady_work = report.work;
        }
    }

    assert_eq!(steady_work.created_buffer_calls, 0, "{steady_work:?}");
    assert_eq!(steady_work.created_texture_calls, 0, "{steady_work:?}");

    let (pixels, w, h, meta) = probe
        .lock()
        .unwrap()
        .readback
        .take()
        .expect("accumulation readback")
        .read(&gpu);
    assert_eq!(
        meta.cascade_count, 1,
        "auto shoreline must allocate 1 cascade"
    );
    let bounds = meta.cascades[0];
    let sample_at = |wx: f64, wz: f64| -> [f32; 4] {
        let u = ((wx - bounds.min_xz[0]) / f64::from(bounds.extent_xz[0])).clamp(0.0, 0.9999);
        let v = ((wz - bounds.min_xz[1]) / f64::from(bounds.extent_xz[1])).clamp(0.0, 0.9999);
        let ix = (u * f64::from(w)) as usize;
        let iz = (v * f64::from(h)) as usize;
        pixels[iz * w as usize + ix]
    };

    // At x = 0, cove = +0.35 m so terrain crosses y = 0.0 at z ~= -8.44 m; z = -5.0 m is +0.39 m
    // mid-way up the wet shoreline band. Verify waterline peak, smooth mid-band gradient, and dry dune.
    let wet_waterline = sample_at(0.0, -8.4);
    let wet_midband = sample_at(0.0, -5.0);
    let dry_dune = sample_at(0.0, 20.0);
    assert!(
        wet_waterline[1] > 0.80,
        "expected strong shoreline wetness at waterline (z=-8.4), got {wet_waterline:?}"
    );
    assert!(
        wet_midband[1] > 0.25 && wet_midband[1] < wet_waterline[1],
        "expected smooth shoreline wetness gradient at z=-5.0, got mid={wet_midband:?} vs waterline={wet_waterline:?}"
    );
    assert!(
        dry_dune[1] < 0.05,
        "expected dry upper beach dune, got {dry_dune:?}"
    );
    // P0-3 invariant: shoreline-only auto scope forces weather targets = [0; 4] so snow/litter/frost stay 0.
    for p in &pixels {
        assert_eq!(p[0], 0.0, "spurious snow in shoreline-only scope: {p:?}");
        assert_eq!(p[2], 0.0, "spurious litter in shoreline-only scope: {p:?}");
        assert_eq!(p[3], 0.0, "spurious frost in shoreline-only scope: {p:?}");
    }

    if let Some(dir) = capture_dir() {
        std::fs::create_dir_all(&dir).unwrap();
        write_rgba8_png(
            dir.join("beach_shoaling_wetness.png"),
            WIDTH,
            HEIGHT,
            &last_rgba,
        )
        .unwrap();
    }
}
