use std::{
    path::Path,
    sync::{
        Arc, OnceLock,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    time::Duration,
};

use nara_app::VirtualTime;
use nara_asset::{
    AssetProductRef, AssetServer, Assets,
    image::{ImageAsset, ImageColorSpace, ImageExtent, ImageFormat},
};
use nara_core::{Color, Quat, Vec2, Vec3, Vec4, ViewMapping3d};
use nara_ecs::{Entity, World};
use nara_render_3d::{
    AmbientLight, Camera, CameraProjection, DirectionalLight, FeatureDescriptor, FeatureFlags,
    FeatureHook, FeatureTextureRead, Gpu3dPass, RenderFeature3d, RenderFeature3dPrepare,
    RenderFeature3dStage, ViewBlackboard, WorldAccumulationFieldMetadata, WorldFieldBounds3d,
    WorldFieldShared, WorldTerrainHeightFieldMetadata,
};
use nara_render_core::{
    Extent2d, ExtractedView, ExtractedViews, RenderFrameSourceGeneration, RenderImage2d,
    RenderImagePacket, RenderTarget, RenderViewId, ViewLoadOp, ViewPipelineId, ViewportRect,
    build_image_render_frame_packet,
    gpu::{
        GpuContext, RenderInput, Renderer, WgpuNativeWorkStats, WgpuRenderError, poll_gpu,
        readback_rgba8,
    },
};
use nara_render_host::{SteadyStateBudget, write_rgba8_png};
use nara_scene::{
    EnvironmentFrame3d, EnvironmentHistory3d, SurfaceAccumulationTargets3d, WorldOriginOffset3d,
    spatial::{GlobalTransform, OriginExempt, Transform},
};
use nara_world_3d::{
    Heightfield3dAsset, SurfaceAccumulation3d, SurfaceAccumulationShelter3d,
    SurfaceAccumulationWarmSource3d, Terrain3d, TerrainLayer3d, TerrainMaterialSet3d,
    TerrainMaterialSplat3d, TerrainSplatTexel3d, WorldInteractor3d, install_world_3d_features,
};

const SIZE: u32 = 512;
const TIMEOUT: Duration = Duration::from_secs(15);
const OPEN: Vec2 = Vec2::new(0.6, -2.2);
const SHELTERED: Vec2 = Vec2::new(-4.5, 0.2);
const HEARTH: Vec2 = Vec2::new(4.5, 0.2);
const HEIGHT_POINTS: [Vec2; 4] = [
    OPEN,
    Vec2::new(4.1, 6.1),
    Vec2::new(-10.0, -9.5),
    Vec2::new(0.25, 0.96),
];
const COVERAGE_POINTS: [Vec2; 3] = [OPEN, SHELTERED, HEARTH];

struct Capture {
    staging: wgpu::Buffer,
    reject: AtomicBool,
}

struct FieldProbe(Arc<Capture>);

impl RenderFeature3d for FieldProbe {
    fn descriptor(&self) -> FeatureDescriptor {
        FeatureDescriptor {
            flags: FeatureFlags::COMPUTE_ONLY | FeatureFlags::EARLY_COMPUTE,
            shared_reads: &[
                FeatureTextureRead {
                    key: WorldFieldShared::ACCUMULATION,
                    hook: FeatureHook::Compute,
                    optional: false,
                },
                FeatureTextureRead {
                    key: WorldFieldShared::TERRAIN_HEIGHT,
                    hook: FeatureHook::Compute,
                    optional: false,
                },
            ],
            ..FeatureDescriptor::new(RenderFeature3dStage::AfterOpaque)
        }
    }

    fn compute(
        &mut self,
        gpu: &mut RenderFeature3dPrepare<'_, '_>,
        board: &mut ViewBlackboard<'_, '_>,
    ) -> Result<(), WgpuRenderError> {
        let coverage = board
            .submission_field(WorldFieldShared::ACCUMULATION)?
            .unwrap();
        let height = board
            .submission_field(WorldFieldShared::TERRAIN_HEIGHT)?
            .unwrap();
        let cascades = *board.get::<WorldAccumulationFieldMetadata>().unwrap();
        let bounds = board
            .get::<WorldTerrainHeightFieldMetadata>()
            .unwrap()
            .bounds;
        assert_eq!(
            coverage.texture.texture.unwrap().depth_or_array_layers(),
            cascades.cascade_count
        );
        assert_eq!(coverage.dirty_tiles, &[0, 1]);
        assert_eq!(height.dirty_tiles, &[0]);
        // Static terrain initializes both slots once. Snow keeps advancing independently.
        assert_eq!(height.generation, coverage.generation.min(2));
        let offset = gpu.frame_packet().world_origin_offset();
        let offset = Vec2::new(offset[0] as f32, offset[2] as f32);
        for (i, point) in COVERAGE_POINTS.into_iter().enumerate() {
            copy_texel(
                gpu,
                &self.0.staging,
                coverage.texture.texture.unwrap(),
                cascades.cascades[0],
                point + offset,
                i,
            );
        }
        for (i, point) in HEIGHT_POINTS.into_iter().enumerate() {
            copy_texel(
                gpu,
                &self.0.staging,
                height.texture.texture.unwrap(),
                bounds,
                point + offset,
                i + COVERAGE_POINTS.len(),
            );
        }
        if self.0.reject.load(Ordering::Relaxed) {
            return Err(WgpuRenderError::Validation(
                "reject staged test fields".into(),
            ));
        }
        Ok(())
    }
}

fn texel(bounds: WorldFieldBounds3d, width: u32, height: u32, point: Vec2) -> ([u32; 2], Vec2) {
    let [x, z] = bounds.min_xz.map(|v| v as f32);
    let min = Vec2::new(x, z);
    let pitch = Vec2::from_array(bounds.extent_xz) / Vec2::new(width as f32, height as f32);
    let indices = ((point - min) / pitch).floor();
    (
        [indices.x as u32, indices.y as u32],
        min + (indices + 0.5) * pitch,
    )
}

// Keep adjacent single-texel blits in distinct aligned rows on Metal.
const TEXEL_STRIDE: usize = wgpu::COPY_BYTES_PER_ROW_ALIGNMENT as usize;

fn copy_texel(
    gpu: &mut RenderFeature3dPrepare<'_, '_>,
    buffer: &wgpu::Buffer,
    texture: &wgpu::Texture,
    bounds: WorldFieldBounds3d,
    point: Vec2,
    index: usize,
) {
    let [x, y] = texel(bounds, texture.width(), texture.height(), point).0;
    gpu.encoder().copy_texture_to_buffer(
        wgpu::TexelCopyTextureInfo {
            origin: wgpu::Origin3d { x, y, z: 0 },
            ..texture.as_image_copy()
        },
        wgpu::TexelCopyBufferInfo {
            buffer,
            layout: wgpu::TexelCopyBufferLayout {
                offset: (index * TEXEL_STRIDE) as u64,
                bytes_per_row: Some(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT),
                ..Default::default()
            },
        },
        wgpu::Extent3d {
            width: 1,
            height: 1,
            depth_or_array_layers: 1,
        },
    );
}

impl Capture {
    fn new(gpu: &GpuContext) -> Self {
        Self {
            staging: gpu.device().create_buffer(&wgpu::BufferDescriptor {
                label: Some("surface coverage and terrain height readback"),
                size: ((COVERAGE_POINTS.len() + HEIGHT_POINTS.len()) * TEXEL_STRIDE) as u64,
                usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
                mapped_at_creation: false,
            }),
            reject: AtomicBool::new(false),
        }
    }

    fn read(&self, gpu: &GpuContext) -> Vec<[f32; 4]> {
        let slice = self.staging.slice(..);
        let (send, receive) = mpsc::channel();
        slice.map_async(wgpu::MapMode::Read, move |result| {
            send.send(result).unwrap()
        });
        poll_gpu(gpu, None, TIMEOUT).unwrap();
        receive.recv_timeout(TIMEOUT).unwrap().unwrap();
        let mapped = slice.get_mapped_range().unwrap();
        let values = mapped
            .as_chunks::<TEXEL_STRIDE>()
            .0
            .iter()
            .map(|texel| {
                std::array::from_fn(|i| {
                    decode_half(u16::from_le_bytes([texel[i * 2], texel[i * 2 + 1]]))
                })
            })
            .collect();
        drop(mapped);
        self.staging.unmap();
        values
    }
}

fn decode_half(bits: u16) -> f32 {
    let sign = if bits & 0x8000 == 0 { 1.0 } else { -1.0 };
    let fraction = f32::from(bits & 1023) / 1024.0;
    match (bits >> 10) & 31 {
        0 => sign * fraction * 2.0_f32.powi(-14),
        31 => f32::NAN,
        exponent => sign * (1.0 + fraction) * 2.0_f32.powi(i32::from(exponent) - 15),
    }
}

struct Scene {
    world: World,
    gpu: GpuContext,
    renderer: Renderer,
    camera: Entity,
    image: RenderImagePacket,
    generation: RenderFrameSourceGeneration,
    view: RenderViewId,
    mapping: ViewMapping3d,
    frame: u64,
}

fn vulkan() -> GpuContext {
    static GPU: OnceLock<GpuContext> = OnceLock::new();
    GPU.get_or_init(|| {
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
        .expect("native Vulkan adapter");
        let info = gpu.adapter().get_info();
        assert_eq!(
            info.backend,
            if cfg!(target_os = "macos") {
                wgpu::Backend::Metal
            } else {
                wgpu::Backend::Vulkan
            }
        );
        eprintln!("World fields adapter: {} ({:?})", info.name, info.backend);
        gpu
    })
    .clone()
}

impl Scene {
    fn new(gpu: GpuContext, capture: Option<Arc<Capture>>) -> Self {
        let mut world = World::new();
        let pose = Transform::from_translation(Vec3::new(0.0, 23.0, 15.0))
            .with_looking_to(Vec3::new(0.0, -23.0, -15.0), Vec3::Y);
        let projection = CameraProjection::Orthographic {
            zoom: 1.0,
            height: 24.0,
            near: 0.1,
            far: 60.0,
        };
        let camera = world
            .spawn((
                Camera {
                    projection,
                    ..Camera::pbr_3d()
                },
                GlobalTransform::from_transform(pose),
            ))
            .id();
        world.spawn(AmbientLight {
            color: Color::WHITE,
            intensity: 0.36,
        });
        world.spawn((
            DirectionalLight {
                intensity: 1.7,
                ..Default::default()
            },
            GlobalTransform::from_transform(
                Transform::default().with_looking_to(Vec3::new(0.45, -1.0, -0.65), Vec3::Y),
            ),
        ));
        let mut renderer = Renderer::new(gpu.clone());
        let mut pass = Gpu3dPass::default();
        install_world_3d_features(&mut pass);
        if let Some(capture) = capture {
            pass.register_feature(FieldProbe(capture));
        }
        renderer
            .passes_mut()
            .register_view_pass(ViewPipelineId::RENDER_3D, pass)
            .unwrap();
        let extent = Extent2d::new(SIZE, SIZE).unwrap();
        let image =
            RenderImagePacket::new(RenderImage2d::allocate_handle().unwrap(), extent).unwrap();
        let mapping = projection
            .view_mapping(
                pose.affine().into(),
                ViewportRect::from_extent(extent).unwrap(),
            )
            .unwrap();
        Self {
            world,
            gpu,
            renderer,
            camera,
            image,
            generation: RenderFrameSourceGeneration::try_acquire().unwrap(),
            view: RenderViewId::try_acquire().unwrap(),
            mapping,
            frame: 0,
        }
    }

    fn render(&mut self, seconds: u64) -> Result<(Vec<u8>, WgpuNativeWorkStats), WgpuRenderError> {
        self.frame += 1;
        self.world.insert_resource(VirtualTime {
            delta: Duration::from_secs(1),
            elapsed: Duration::from_secs(seconds),
            frame: self.frame,
        });
        let mut views = ExtractedViews::default();
        views.push(ExtractedView {
            view_layers: nara_render_core::RenderLayerMask::DEFAULT,
            id: self.view,
            camera_entity: self.camera,
            target: RenderTarget::Image(self.image.image()),
            order: 0,
            viewport: ViewportRect::from_extent(self.image.extent()).unwrap(),
            mapping: self.mapping.into(),
            load: ViewLoadOp::Clear(Color::rgb(0.06, 0.08, 0.11)),
        });
        let packet =
            build_image_render_frame_packet(self.generation, self.frame, &views, self.image)
                .unwrap()
                .unwrap();
        let origin = self
            .world
            .get_resource::<WorldOriginOffset3d>()
            .copied()
            .unwrap_or_default();
        let input = RenderInput::capture(
            &self.world,
            packet.with_world_origin_offset(origin.accumulated_offset),
        );
        let (output, report) = self.renderer.render_to_image(&self.world, &input)?;
        let pixels = readback_rgba8(&self.gpu, output.native_texture().unwrap()).unwrap();
        self.renderer.check_errors()?;
        Ok((pixels, report.work))
    }

    fn pixel(&self, pixels: &[u8], point: Vec3) -> [u8; 4] {
        let ndc = self.mapping.project(point).unwrap();
        let x = ((ndc.x * 0.5 + 0.5) * SIZE as f32) as usize;
        let y = ((0.5 - ndc.y * 0.5) * SIZE as f32) as usize;
        let offset = (y * SIZE as usize + x) * 4;
        pixels[offset..offset + 4].try_into().unwrap()
    }
}

fn save(name: &str, pixels: &[u8]) {
    if let Some(directory) = std::env::var_os("NARA_WORLD_3D_TEST_CAPTURES") {
        std::fs::create_dir_all(&directory).unwrap();
        write_rgba8_png(Path::new(&directory).join(name), SIZE, SIZE, pixels).unwrap();
    }
}

fn terrain() -> Terrain3d {
    Terrain3d::new(
        Heightfield3dAsset::from_fn(65, 65, Vec2::splat(22.0), 1.0, |x, z| {
            0.07 * x + 0.10 * (z * 0.6).sin() * (x * 0.65).cos() + 0.015 * z
        })
        .unwrap(),
    )
}

fn terrain_height(terrain: &Terrain3d, point: Vec2) -> Vec3 {
    Vec3::new(
        point.x,
        terrain.sample_height(point.x, point.y).unwrap(),
        point.y,
    )
}

#[test]
#[ignore = "requires a native Vulkan adapter"]
fn surface_accumulation_shelter_hearth_reprojection_and_height_readback() {
    let gpu = vulkan();
    let capture = Arc::new(Capture::new(&gpu));
    let mut scene = Scene::new(gpu, Some(capture.clone()));
    let mut terrain = terrain();
    terrain.settings.layers[0].base_color = Color::rgb(0.115, 0.071, 0.033);
    scene
        .world
        .spawn((terrain.clone(), GlobalTransform::default()));
    let config = scene
        .world
        .spawn((
            SurfaceAccumulation3d {
                cascade_extents_m: [28.0, 56.0, 0.0],
                accumulation_seconds: Vec4::splat(1.5),
                melt_dry_seconds: Vec4::splat(25.0),
                altitude_snowline_m: -80.0,
                ..Default::default()
            },
            GlobalTransform::default(),
        ))
        .id();
    let shelter_pose = Transform {
        translation: Vec3::new(SHELTERED.x, 2.3, SHELTERED.y),
        rotation: Quat::from_rotation_y(0.28),
        ..Default::default()
    };
    scene.world.spawn((
        SurfaceAccumulationShelter3d {
            half_extents: Vec3::new(2.5, 0.18, 2.8),
            feather: 0.45,
            ..Default::default()
        },
        GlobalTransform::from_transform(shelter_pose),
    ));
    let climate = EnvironmentFrame3d {
        temperature_c: -9.0,
        moisture: 0.85,
        precipitation: 1.0,
        surface_targets: SurfaceAccumulationTargets3d {
            snow: 1.0,
            wetness: 0.42,
            ..Default::default()
        },
        ..Default::default()
    };
    scene
        .world
        .insert_resource(EnvironmentHistory3d::new(climate));
    for seconds in 1..=7 {
        scene.render(seconds).unwrap();
    }
    let before = capture.read(&scene.gpu);
    assert!(before[0][0] > 0.95 && before[2][0] > 0.95, "{before:?}");
    assert!(before[1][0] < 0.015 && before[1][1] < 0.015, "{before:?}");
    scene.world.spawn((
        SurfaceAccumulationWarmSource3d {
            radius: 3.4,
            snow_melt_rate: 22.0,
            dry_rate: 22.0,
            ..Default::default()
        },
        GlobalTransform::from_transform(Transform::from_translation(
            terrain_height(&terrain, HEARTH) + Vec3::Y * 0.2,
        )),
    ));
    let (pixels, _) = scene.render(8).unwrap();
    let after = capture.read(&scene.gpu);
    assert!(
        after[0][0] > 0.96 && after[1][0] < 0.015 && after[2][0] < 0.04,
        "{after:?}"
    );
    assert!(
        after[0][1] > 0.38 && after[1][1] < 0.015 && after[2][1] < 0.025,
        "{after:?}"
    );
    let (min_height, max_height) = terrain.heightfield.height_range();
    let origin_y = f64::midpoint(f64::from(min_height), f64::from(max_height));
    let bounds = WorldFieldBounds3d {
        min_xz: [-11.0; 2],
        extent_xz: [22.0; 2],
        height_origin_y: origin_y,
    };
    for (point, sample) in HEIGHT_POINTS
        .into_iter()
        .zip(&after[COVERAGE_POINTS.len()..])
    {
        let p = texel(bounds, 256, 256, point).1;
        let height = f64::from(sample[0]) + origin_y;
        let expected = f64::from(terrain.sample_height(p.x, p.y).unwrap());
        assert!(
            (height - expected).abs() < 0.001,
            "{p:?}: {height} vs {expected}"
        );
        let normal = terrain.heightfield.sample_normal(p.x, p.y).unwrap();
        assert!(
            (sample[1] - normal.x).abs() < 0.001 && (sample[2] - normal.z).abs() < 0.001,
            "normal at {p:?}: {sample:?} vs {normal:?}"
        );
        assert_eq!(sample[3], 1.0);
    }
    let open = scene.pixel(&pixels, terrain_height(&terrain, OPEN));
    for point in [SHELTERED, HEARTH] {
        let covered = scene.pixel(&pixels, terrain_height(&terrain, point));
        assert!(
            u16::from(open[1]) > u16::from(covered[1]) + 55,
            "{open:?} vs {covered:?}"
        );
    }
    save("accumulation_shelter_melt.png", &pixels);

    let shift_anchor = |scene: &mut Scene, x| {
        scene
            .world
            .entity_mut(config)
            .insert(GlobalTransform::from_transform(
                Transform::from_translation(Vec3::new(x, 0.0, 0.0)),
            ));
    };
    shift_anchor(&mut scene, 2.27);
    scene.render(8).unwrap(); // Zero elapsed time: compare recycled texels directly.
    assert_eq!(after, capture.read(&scene.gpu));
    capture.reject.store(true, Ordering::Relaxed);
    shift_anchor(&mut scene, 6.0);
    scene
        .world
        .insert_resource(EnvironmentHistory3d::new(EnvironmentFrame3d::default()));
    assert!(
        scene
            .render(900)
            .unwrap_err()
            .to_string()
            .contains("reject staged test fields")
    );
    capture.reject.store(false, Ordering::Relaxed);
    scene
        .world
        .insert_resource(EnvironmentHistory3d::new(climate));
    shift_anchor(&mut scene, -1.35);
    scene.render(8).unwrap();
    assert_eq!(after, capture.read(&scene.gpu));

    let camera = scene.world.get::<GlobalTransform>(scene.camera).unwrap();
    scene.mapping = CameraProjection::Orthographic {
        zoom: 1.0,
        height: 10.0,
        near: 0.1,
        far: 60.0,
    }
    .view_mapping(
        camera.affine().into(),
        ViewportRect::from_extent(scene.image.extent()).unwrap(),
    )
    .unwrap();
    assert!(
        scene
            .mapping
            .project(terrain_height(&terrain, HEIGHT_POINTS[2]))
            .unwrap()
            .x
            .abs()
            > 1.0
    );
    scene.world.spawn((
        WorldInteractor3d {
            velocity_override: Some(Vec3::X * 6.0),
            ..Default::default()
        },
        GlobalTransform::from_transform(Transform::from_translation(
            terrain_height(&terrain, OPEN) + Vec3::X * 1.2,
        )),
    ));
    scene.render(9).unwrap();
    let tracked = capture.read(&scene.gpu);
    assert!(
        tracked[0][0] < 0.06,
        "swept contact did not clear the snow: {tracked:?}"
    );
    assert_eq!(
        tracked[COVERAGE_POINTS.len()..],
        after[COVERAGE_POINTS.len()..]
    );
}

#[test]
#[ignore = "requires a native Vulkan adapter"]
fn exempt_accumulation_keeps_paused_texels_and_committed_basis_across_rebases_and_retry() {
    let gpu = vulkan();
    let capture = Arc::new(Capture::new(&gpu));
    let mut scene = Scene::new(gpu, Some(capture.clone()));
    scene.world.entity_mut(scene.camera).insert(OriginExempt);
    scene
        .world
        .spawn((terrain(), GlobalTransform::IDENTITY, OriginExempt));
    let anchor = scene
        .world
        .spawn((
            SurfaceAccumulation3d {
                cascade_extents_m: [28.0, 56.0, 0.0],
                accumulation_seconds: Vec4::splat(1.5),
                altitude_snowline_m: -80.0,
                ..Default::default()
            },
            GlobalTransform::IDENTITY,
            OriginExempt,
        ))
        .id();
    scene.world.spawn((
        SurfaceAccumulationShelter3d {
            half_extents: Vec3::new(2.5, 0.18, 2.8),
            feather: 0.45,
            ..Default::default()
        },
        GlobalTransform::from_transform(Transform::from_xyz(SHELTERED.x, 2.3, SHELTERED.y)),
        OriginExempt,
    ));
    scene
        .world
        .insert_resource(EnvironmentHistory3d::new(EnvironmentFrame3d {
            temperature_c: -9.0,
            surface_targets: SurfaceAccumulationTargets3d {
                snow: 1.0,
                ..Default::default()
            },
            ..Default::default()
        }));
    for seconds in 1..=4 {
        scene.render(seconds).unwrap();
    }
    let (pixels, _) = scene.render(4).unwrap();
    save("exempt-accumulation-before.png", &pixels);
    let before = capture.read(&scene.gpu);
    assert!(before[0][0] > 0.8 && before[1][0] < 0.015, "{before:?}");
    for (generation, offset) in [(1, [16.125, 0.0, -0.375]), (2, [21.5, 0.0, 2.125])] {
        scene.world.insert_resource(WorldOriginOffset3d {
            generation,
            accumulated_offset: offset,
            ..Default::default()
        });
        scene.render(4).unwrap();
        assert_eq!(before, capture.read(&scene.gpu));
    }
    capture.reject.store(true, Ordering::Relaxed);
    scene
        .world
        .entity_mut(anchor)
        .insert(GlobalTransform::from_transform(Transform::from_xyz(
            6.125, 0.0, 0.0,
        )));
    assert!(
        scene
            .render(900)
            .unwrap_err()
            .to_string()
            .contains("reject staged test fields")
    );
    capture.reject.store(false, Ordering::Relaxed);
    scene
        .world
        .entity_mut(anchor)
        .insert(GlobalTransform::IDENTITY);
    scene.world.insert_resource(WorldOriginOffset3d {
        generation: 3,
        accumulated_offset: [64.375, 0.0, -7.5],
        ..Default::default()
    });
    scene.render(4).unwrap();
    assert_eq!(before, capture.read(&scene.gpu));
    let (pixels, _) = scene.render(4).unwrap();
    save("exempt-accumulation-after.png", &pixels);
    assert_eq!(before, capture.read(&scene.gpu));
}

fn image(world: &mut World, id: u128, space: ImageColorSpace, rgba: [u8; 4]) -> AssetProductRef {
    let reference = AssetProductRef::primary(
        format!("0188f990-1111-7000-8000-{id:012x}")
            .parse()
            .unwrap(),
    );
    let handle = world
        .resource_mut::<AssetServer>()
        .reserve_product::<ImageAsset>(reference)
        .unwrap();
    world.resource_mut::<Assets<ImageAsset>>().insert(
        handle,
        ImageAsset::new(
            ImageExtent::new(1, 1),
            ImageFormat::Rgba8,
            space,
            rgba.to_vec(),
        )
        .unwrap(),
    );
    reference
}

#[test]
#[ignore = "requires a native Vulkan adapter"]
fn terrain_multilayer_height_blend_and_eight_allocation_free_frames() {
    let mut scene = Scene::new(vulkan(), None);
    scene.world.init_resource::<AssetServer>();
    scene.world.init_resource::<Assets<ImageAsset>>();
    let colors = [
        [73, 89, 126, 255],
        [100, 145, 52, 255],
        [194, 147, 79, 255],
        [166, 73, 56, 255],
        [82, 138, 148, 255],
        [114, 72, 150, 255],
    ];
    let layers = colors
        .into_iter()
        .enumerate()
        .map(|(i, color)| TerrainLayer3d {
            base_color: Color::WHITE,
            albedo_texture: Some(
                image(
                    &mut scene.world,
                    i as u128 + 1,
                    ImageColorSpace::Srgb,
                    color,
                )
                .into(),
            ),
            ao_roughness_height_texture: Some(
                image(
                    &mut scene.world,
                    i as u128 + 10,
                    ImageColorSpace::Linear,
                    [255, 230, if i.is_multiple_of(2) { 40 } else { 220 }, 255],
                )
                .into(),
            ),
            ..Default::default()
        })
        .collect();
    let set = TerrainMaterialSet3d {
        layers,
        height_blend_sharpness: 10.0,
        splat: Some(
            TerrainMaterialSplat3d::try_new(
                12,
                1,
                (0..12).map(|i| TerrainSplatTexel3d {
                    indices: [i / 2, 0, 0, 0],
                    weights: [255, 0, 0, 0],
                }),
            )
            .unwrap(),
        ),
    };
    let terrain = terrain().with_material_set(set);
    let entity = scene
        .world
        .spawn((terrain.clone(), GlobalTransform::default()))
        .id();
    // Enable clean accumulation as well, so the terrain draw alternates its field binding.
    scene
        .world
        .spawn((SurfaceAccumulation3d::default(), GlobalTransform::default()));
    for seconds in 1..=6 {
        scene.render(seconds).unwrap();
    }
    let budget = SteadyStateBudget {
        max_buffer_creations: 0,
        max_texture_creations: 0,
        max_bind_group_creations: 0,
        ..Default::default()
    };
    let mut captured = Vec::new();
    for frame in 7..15 {
        let (pixels, work) = scene.render(frame).unwrap();
        budget.check(frame, work).unwrap();
        captured = pixels;
    }
    let points: Vec<_> = (0..6)
        .map(|i| terrain_height(&terrain, Vec2::new(-10.0 + i as f32 * 4.0, 0.0)))
        .collect();
    let pixels: Vec<_> = points
        .iter()
        .map(|&point| scene.pixel(&captured, point))
        .collect();
    for (i, pixel) in pixels.iter().enumerate() {
        assert!(pixel[..3].iter().any(|&v| v > 45), "layer {i}: {pixel:?}");
        for previous in &pixels[..i] {
            assert!(
                pixel
                    .iter()
                    .zip(previous)
                    .map(|(a, b)| u32::from(a.abs_diff(*b)))
                    .sum::<u32>()
                    > 18,
                "six distinct layers: {pixels:?}"
            );
        }
    }
    let transition = terrain_height(&terrain, Vec2::new(8.0, 0.0));
    let sharp = scene.pixel(&captured, transition);
    scene
        .world
        .get_mut::<Terrain3d>(entity)
        .unwrap()
        .settings
        .height_blend_sharpness = 0.0;
    let (plain, _) = scene.render(15).unwrap();
    let mix = scene.pixel(&plain, transition);
    let raised = pixels[5];
    let color_error = |sample: [u8; 4]| {
        sample
            .iter()
            .zip(raised)
            .map(|(a, b)| u32::from(a.abs_diff(b)))
            .sum::<u32>()
    };
    assert!(
        color_error(sharp) + 20 < color_error(mix),
        "raised layer {sharp:?}, plain splat {mix:?}, layer five {raised:?}"
    );
    save("terrain_multilayer.png", &captured);
}

#[test]
#[ignore = "requires a native Vulkan adapter"]
fn terrain_settings_reuse_the_gpu_splat_until_texels_change() {
    let mut scene = Scene::new(vulkan(), None);
    let mut surface = terrain();
    let texel = TerrainSplatTexel3d {
        indices: [0; 4],
        weights: [255, 0, 0, 0],
    };
    surface.settings.material_splat = Some(
        TerrainMaterialSplat3d::try_new(255, 128, std::iter::repeat_n(texel, 255 * 128)).unwrap(),
    );
    let entity = scene
        .world
        .spawn((surface, GlobalTransform::default()))
        .id();
    for frame in 1..=6 {
        scene.render(frame).unwrap();
    }
    for frame in 7..15 {
        let settings = &mut scene.world.get_mut::<Terrain3d>(entity).unwrap().settings;
        settings.slope_start += 0.001;
        settings.skirt_depth += 0.1;
        settings.layers[0].base_color = Color::rgb(frame as f32 / 16., 0.5, 0.25);
        let (_, work) = scene.render(frame).unwrap();
        assert_eq!(work.created_buffer_calls, 0, "{work:?}");
    }
    // A real payload change must still replace the immutable storage buffer once.
    scene
        .world
        .get_mut::<Terrain3d>(entity)
        .unwrap()
        .settings
        .material_splat
        .as_mut()
        .unwrap()
        .texels
        .0[1] = 254;
    let changed = scene.render(15).unwrap().1;
    assert_eq!(changed.created_buffer_calls, 1);
    assert!(changed.pass_allocation_bytes >= 8);
    assert!(changed.issued_buffer_write_calls > 0);
    assert_eq!(scene.render(16).unwrap().1.created_buffer_calls, 0);
}

#[test]
#[ignore = "requires a native Vulkan adapter"]
fn terrain_and_foliage_features_reuse_far_csm_cascade_until_mutated() {
    use nara_render_data_3d::{
        FoliageSettings3d, MultiMesh3d, MultiMesh3dInstance, MultiMesh3dInstances,
    };
    use nara_world_3d::{FoliageField3d, ProceduralTree3d, TreeParams, TreeSpecies3d};

    let mut scene = Scene::new(vulkan(), None);
    for mut light in scene
        .world
        .query::<&mut DirectionalLight>()
        .iter_mut(&mut scene.world)
    {
        light.shadows_enabled = true;
    }
    let pose = Transform::from_translation(Vec3::new(0.0, 23.0, 26.0))
        .with_looking_to(Vec3::new(0.0, -23.0, -26.0), Vec3::Y);
    let projection = CameraProjection::Perspective {
        fov_y: 0.9,
        near: 0.1,
        far: Some(120.0),
    };
    scene
        .world
        .get_mut::<Camera>(scene.camera)
        .unwrap()
        .projection = projection;
    *scene
        .world
        .get_mut::<GlobalTransform>(scene.camera)
        .unwrap() = GlobalTransform::from_transform(pose);
    scene.mapping = projection
        .view_mapping(
            pose.affine().into(),
            ViewportRect::from_extent(scene.image.extent()).unwrap(),
        )
        .unwrap();
    let surface = terrain();
    let field = surface.heightfield.clone();
    let terrain_entity = scene
        .world
        .spawn((surface, GlobalTransform::default()))
        .id();
    let mut grass = FoliageField3d::new(field).with_terrain(terrain_entity);
    grass.settings = FoliageSettings3d {
        max_blades: 1024,
        shadow_max_cascade: 0,
        cast_shadows: true,
        ..Default::default()
    };
    scene.world.spawn((grass, GlobalTransform::default()));

    let tree =
        ProceduralTree3d::generate(&TreeParams::from_species(TreeSpecies3d::Sugi, 8959)).unwrap();
    let instances = MultiMesh3dInstances::new(vec![MultiMesh3dInstance::default()]).unwrap();
    let multi = MultiMesh3d::from_mesh(Arc::clone(&tree.bark()[0]), instances)
        .with_shadow_proxy(Arc::clone(tree.bark_shadow_proxy()));
    scene
        .world
        .spawn((multi, tree.bark_material(), GlobalTransform::default()));

    let stats = |scene: &mut Scene| {
        scene
            .renderer
            .passes_mut()
            .view_pass_mut::<Gpu3dPass>(ViewPipelineId::RENDER_3D)
            .unwrap()
            .cascade_stats(scene.view)
            .expect("directional cascade stats")
    };

    scene.render(1).unwrap();
    assert_eq!(stats(&mut scene).reused_cascades, [0, 0, 0]);

    for frame in 2..=6 {
        let (_, work) = scene.render(frame).unwrap();
        let current = stats(&mut scene);
        assert_eq!(
            current.reused_cascades,
            [0, 0, 1],
            "frame {frame}: {current:?}"
        );
        assert_eq!(
            current.redrawn_cascades,
            [1, 1, 0],
            "frame {frame}: {current:?}"
        );
        assert_eq!(
            current.cull_work[2],
            [0, 0, 0],
            "frame {frame}: {current:?}"
        );
        if frame >= 5 {
            assert_eq!(work.created_buffer_calls + work.created_texture_calls, 0);
        }
    }

    // Mutating terrain shadow geometry invalidates C2 once, then resumes reuse.
    scene
        .world
        .get_mut::<Terrain3d>(terrain_entity)
        .unwrap()
        .settings
        .skirt_depth += 0.5;
    scene.render(7).unwrap();
    assert_eq!(stats(&mut scene).reused_cascades, [0, 0, 0]);
    scene.render(8).unwrap();
    assert_eq!(stats(&mut scene).reused_cascades, [0, 0, 1]);

    // A snow-free field does not change shadow depth, even as its allocations alternate.
    let accumulation = scene
        .world
        .spawn((SurfaceAccumulation3d::default(), GlobalTransform::default()))
        .id();
    scene.render(9).unwrap();
    assert_eq!(stats(&mut scene).reused_cascades, [0, 0, 1]);
    scene.render(10).unwrap();
    assert_eq!(stats(&mut scene).reused_cascades, [0, 0, 1]);

    scene
        .world
        .insert_resource(EnvironmentHistory3d::new(EnvironmentFrame3d {
            temperature_c: -9.0,
            surface_targets: SurfaceAccumulationTargets3d {
                snow: 1.0,
                ..Default::default()
            },
            ..Default::default()
        }));
    scene.render(11).unwrap();
    assert_eq!(stats(&mut scene).reused_cascades, [0, 0, 0]);
    // Advancing snow invalidates again. Holding virtual time copies the last field.
    scene.render(12).unwrap();
    assert_eq!(stats(&mut scene).reused_cascades, [0, 0, 0]);
    scene.render(12).unwrap();
    assert_eq!(stats(&mut scene).reused_cascades, [0, 0, 1]);

    // Saturated instant snow remains stable with an advancing clock, too.
    {
        let mut settings = scene
            .world
            .get_mut::<SurfaceAccumulation3d>(accumulation)
            .unwrap();
        settings.accumulation_seconds.x = 0.0;
        settings.slope_falloff = 0.0;
        settings.altitude_snowline_m = -80.0;
    }
    scene.render(13).unwrap();
    assert_eq!(stats(&mut scene).reused_cascades, [0, 0, 0]);
    scene.render(14).unwrap();
    assert_eq!(stats(&mut scene).reused_cascades, [0, 0, 1]);

    scene
        .world
        .get_mut::<SurfaceAccumulation3d>(accumulation)
        .unwrap()
        .enabled = false;
    scene.render(15).unwrap();
    assert_eq!(stats(&mut scene).reused_cascades, [0, 0, 0]);
    scene.render(16).unwrap();
    assert_eq!(stats(&mut scene).reused_cascades, [0, 0, 1]);
}

#[test]
#[ignore = "requires a native GPU adapter"]
fn vista_cutout_reveals_foreground_through_depth_and_color() {
    let mut scene = Scene::new(vulkan(), None);
    let anchor = [16384.1234567, 0., -4096.1234567];
    scene.world.insert_resource(WorldOriginOffset3d {
        accumulated_offset: anchor,
        ..Default::default()
    });
    let mut vista = terrain();
    vista.settings.is_vista = true;
    vista.settings.layers[0].base_color = Color::rgb(0.8, 0.02, 0.01);
    vista.settings.vista_cutout_rect = Some(nara_render_data_3d::WorldRectXz3d {
        min_x: anchor[0] - 4.,
        max_x: anchor[0] + 4.,
        min_z: anchor[2] - 4.,
        max_z: anchor[2] + 4.,
    });
    let entity = scene.world.spawn((vista, GlobalTransform::IDENTITY)).id();
    let mut foreground =
        Terrain3d::new(Heightfield3dAsset::flat(5, 5, Vec2::splat(12.), -1.0).unwrap());
    foreground.settings.layers[0].base_color = Color::rgb(0.01, 0.8, 0.01);
    scene.world.spawn((foreground, GlobalTransform::IDENTITY));
    let cut = scene.render(1).unwrap().0;
    save("vista-cutout.png", &cut);
    let center = scene.pixel(&cut, Vec3::ZERO);
    assert!(center[1] > center[0], "{center:?}");
    let rim = scene.pixel(&cut, Vec3::X * 5.);
    assert!(rim[0] > rim[1], "{rim:?}");
    scene
        .world
        .get_mut::<Terrain3d>(entity)
        .unwrap()
        .settings
        .vista_cutout_rect = None;
    let solid = scene.render(2).unwrap().0;
    let center = scene.pixel(&solid, Vec3::ZERO);
    assert!(center[0] > center[1], "{center:?}");
}

#[test]
#[ignore = "requires a native GPU adapter"]
fn shared_border_survives_mixed_ring_resolutions_without_skirts() {
    let mut scene = Scene::new(vulkan(), None);
    for (x, resolution) in [(-5., 16), (5., 64)] {
        let field = Heightfield3dAsset::from_fn(65, 33, Vec2::new(10., 20.), 1., |u, z| {
            (0.5 * z).sin() + 0.2 * (0.8 * (x + u)).sin()
        })
        .unwrap();
        let mut tile = Terrain3d::new(field);
        tile.settings.skirt_depth = 0.;
        tile.settings.ring_grid_resolution = resolution;
        tile.settings.layers[0].base_color = Color::rgb(0.12, 0.72, 0.025);
        tile.settings.layers[0].uv_scale = 0.29;
        tile.settings.far_shadow_steps = 16;
        tile.settings.far_shadow_max_distance = 8.;
        scene.world.spawn((
            tile,
            GlobalTransform::from_transform(Transform::from_xyz(x, 0., 0.)),
        ));
    }
    let pixels = scene.render(1).unwrap().0;
    save("shared-border.png", &pixels);
    for y in 128..384 {
        for x in 254..258 {
            let offset = 4 * (y * SIZE + x) as usize;
            let pixel = &pixels[offset..offset + 3];
            assert!(pixel[1] > pixel[2], "crack at ({x}, {y}) {pixel:?}");
        }
    }
    assert_eq!(scene.render(2).unwrap().1.created_buffer_calls, 0);
}

mod gpu_native {
    use super::*;
    use nara_render_3d::ShadowConfig3d;

    #[test]
    #[ignore = "requires a native WGPU adapter"]
    fn terrain_debug_selects_cascades_by_depth_and_rings_by_instance() {
        use nara_render_3d::RenderDebugView3d;
        use nara_render_core::gpu::post_process::HdrSettings;
        let mut scene = Scene::new(vulkan(), None);
        sun(&mut scene, 27.);
        let pose = Transform::from_translation(Vec3::new(0., 12., 12.))
            .with_looking_to(Vec3::new(0., -1., -1.), Vec3::Y);
        scene.world.entity_mut(scene.camera).insert((
            GlobalTransform::from_transform(pose),
            HdrSettings::linear(),
            RenderDebugView3d::ShadowCascades,
        ));
        scene.mapping = scene
            .world
            .get::<Camera>(scene.camera)
            .unwrap()
            .projection
            .view_mapping(
                pose.affine().into(),
                ViewportRect::from_extent(scene.image.extent()).unwrap(),
            )
            .unwrap();
        let mut terrain =
            Terrain3d::new(Heightfield3dAsset::flat(193, 193, Vec2::splat(48.), 0.).unwrap());
        terrain.settings.ring_grid_resolution = 16;
        terrain.settings.cast_shadows = true;
        terrain.settings.layers = vec![TerrainLayer3d {
            base_color: Color::rgb(0.8, 0.15, 0.03),
            ..Default::default()
        }];
        scene.world.spawn((terrain, GlobalTransform::IDENTITY));
        // Orthographic splits at 9, 18 and 27 units from the near plane.
        let (pixels, _) = scene.render(0).unwrap();
        let [green, amber, sky, far] =
            [14., 4., -8., -15.5].map(|z| scene.pixel(&pixels, Vec3::Z * z));
        assert!(
            green[1] > 190 && green[0] < 100 && green[2] < 140,
            "{green:?}"
        );
        assert!(
            amber[0] > amber[1] && amber[1] > 160 && amber[2] < 95,
            "{amber:?}"
        );
        assert!(sky[2] > 200 && sky[1] > 135 && sky[0] < 100, "{sky:?}");
        assert!(
            far[2] > far[0] && far[0] > far[1] && far[2] < 150,
            "{far:?}"
        );
        scene
            .world
            .entity_mut(scene.camera)
            .insert(RenderDebugView3d::LodLevel);
        let (pixels, _) = scene.render(1).unwrap();
        // The camera anchor is at z=12. Ring radii are 2, 4 and 8 world units.
        let [inner, middle, outer] = [12., 9., 6.].map(|z| scene.pixel(&pixels, Vec3::Z * z));
        assert!(
            inner[1] > 190 && inner[0] < 100 && inner[2] < 130,
            "{inner:?}"
        );
        assert!(
            middle[0] > 190 && middle[1] > 190 && middle[2] < 100,
            "{middle:?}"
        );
        assert!(
            outer[0] > 190 && (100..180).contains(&outer[1]) && outer[2] < 90,
            "{outer:?}"
        );
        // Removing the diagnostic must restore the ordinary camera shader immediately.
        scene
            .world
            .entity_mut(scene.camera)
            .remove::<RenderDebugView3d>();
        for (frame, shading, expected) in [
            (2, nara_render_3d::CameraShading3d::Unlit, [231u8, 108, 48]),
            (3, nara_render_3d::CameraShading3d::Normals, [188, 255, 188]),
        ] {
            scene
                .world
                .get_mut::<Camera>(scene.camera)
                .unwrap()
                .pbr_mut()
                .unwrap()
                .shading = shading;
            let (pixels, _) = scene.render(frame).unwrap();
            let actual = scene.pixel(&pixels, Vec3::ZERO);
            assert!(
                actual[..3]
                    .iter()
                    .zip(expected)
                    .all(|(&a, b)| a.abs_diff(b) <= 16),
                "{shading:?}: {actual:?}"
            );
        }
    }

    fn sun(scene: &mut Scene, distance: f32) {
        scene.world.insert_resource(ShadowConfig3d {
            cascade_resolution: 1024,
            shadow_distance: distance,
            ..Default::default()
        });
        let mut lights = scene
            .world
            .query::<(&mut DirectionalLight, &mut GlobalTransform)>();
        for (mut light, mut pose) in lights.iter_mut(&mut scene.world) {
            light.shadows_enabled = true;
            light.intensity = 4.;
            *pose = GlobalTransform::from_transform(
                Transform::default().with_looking_to(Vec3::new(1., -0.5, 0.), Vec3::Y),
            );
        }
    }

    #[test]
    #[ignore = "requires a native WGPU adapter"]
    fn moving_a_distant_caster_updates_the_shadow_without_reallocating_terrain() {
        let mut scene = Scene::new(vulkan(), None);
        sun(&mut scene, 4.);
        let mut receiver =
            Terrain3d::new(Heightfield3dAsset::flat(33, 33, Vec2::splat(6.), 0.).unwrap());
        receiver.settings.far_shadow_steps = 64;
        receiver.settings.far_shadow_max_distance = 12.;
        scene.world.spawn((receiver, GlobalTransform::IDENTITY));
        let mut ridge =
            Terrain3d::new(Heightfield3dAsset::flat(17, 17, Vec2::splat(3.), 5.).unwrap());
        ridge.settings.skirt_depth = 0.;
        let pose = |z| GlobalTransform::from_transform(Transform::from_xyz(-7., 0., z));
        // Keep the receiver closest to the camera at (0, 23, 15) in XZ. At z=+4
        // the ridge would take over TERRAIN_HEIGHT export and rebind its source
        // buffer independently of the far-shadow field being measured here.
        const CLEAR_Z: f32 = -4.;
        let caster = scene.world.spawn((ridge, pose(CLEAR_Z))).id();
        for frame in 1..=6 {
            scene.render(frame).unwrap();
        }
        let budget = SteadyStateBudget {
            max_buffer_creations: 0,
            max_texture_creations: 0,
            max_bind_group_creations: 0,
            ..Default::default()
        };
        let (before, steady) = scene.render(7).unwrap();
        budget.check(7, steady).unwrap();
        let lit = scene.pixel(&before, Vec3::ZERO)[1];
        for (frame, z, moved) in [
            (8, 0., true),
            (9, 0., false),
            (10, CLEAR_Z, true),
            (11, CLEAR_Z, false),
        ] {
            if moved {
                scene.world.entity_mut(caster).insert(pose(z));
            }
            let (pixels, work) = scene.render(frame).unwrap();
            budget.check(frame, work).unwrap();
            assert_eq!(
                work.issued_texture_write_calls,
                steady.issued_texture_write_calls + u64::from(moved),
                "{work:?}"
            );
            let green = scene.pixel(&pixels, Vec3::ZERO)[1];
            if z == 0. {
                assert!(green.saturating_add(12) < lit, "shadow={green} lit={lit}");
            } else {
                assert!(green.abs_diff(lit) < 5, "restored={green} lit={lit}");
            }
        }
    }

    #[test]
    #[ignore = "requires a native WGPU adapter"]
    fn detail_ridge_casts_a_far_shadow_onto_the_vista_ring() {
        let mut scene = Scene::new(vulkan(), None);
        sun(&mut scene, 4.);
        let mut vista =
            Terrain3d::new(Heightfield3dAsset::flat(65, 65, Vec2::splat(24.), 0.).unwrap());
        vista.settings.is_vista = true;
        vista.settings.far_shadow_steps = 64;
        vista.settings.far_shadow_max_distance = 12.;
        vista.settings.vista_cutout_rect = Some(nara_render_data_3d::WorldRectXz3d {
            min_x: -5.,
            max_x: -1.,
            min_z: -2.,
            max_z: 2.,
        });
        scene.world.spawn((vista, GlobalTransform::IDENTITY));
        let mut detail = Terrain3d::new(
            Heightfield3dAsset::from_fn(33, 33, Vec2::splat(4.), 1., |x, z| {
                if x.abs() < 0.6 && z.abs() < 1. {
                    5.
                } else {
                    0.
                }
            })
            .unwrap(),
        );
        detail.settings.skirt_depth = 0.;
        let ridge = scene
            .world
            .spawn((
                detail,
                GlobalTransform::from_transform(Transform::from_xyz(-3., 0., 0.)),
            ))
            .id();
        let shadow = scene.render(1).unwrap().0;
        scene
            .world
            .get_mut::<Terrain3d>(ridge)
            .unwrap()
            .settings
            .cast_shadows = false;
        let lit = scene.render(2).unwrap().0;
        for x in [0., 1., 2.] {
            for z in [0., 0.75, 1.25] {
                let p = Vec3::new(x, 0., z);
                let a = scene.pixel(&shadow, p)[1];
                let b = scene.pixel(&lit, p)[1];
                if z < 1. {
                    assert!(a.saturating_add(12) < b, "{p:?}: {a} vs {b}");
                } else {
                    assert!(a.abs_diff(b) < 5, "outside ridge at {p:?}: {a} vs {b}");
                }
            }
        }
    }

    #[test]
    #[ignore = "requires a native WGPU adapter"]
    fn ridge_beyond_csm_occludes_both_sides_of_the_tile_seam() {
        let mut scene = Scene::new(vulkan(), None);
        sun(&mut scene, 4.);
        let mut tiles = Vec::new();
        for x in [-5., 5.] {
            let field = Heightfield3dAsset::from_fn(33, 33, Vec2::splat(10.), 1., |u, _| {
                if (x + u + 3.).abs() < 1. { 5. } else { 0. }
            })
            .unwrap();
            let mut tile = Terrain3d::new(field);
            tile.settings.skirt_depth = 0.;
            tile.settings.far_shadow_steps = 48;
            tile.settings.far_shadow_max_distance = 12.;
            tiles.push(
                scene
                    .world
                    .spawn((
                        tile,
                        GlobalTransform::from_transform(Transform::from_xyz(x, 0., 0.)),
                    ))
                    .id(),
            );
        }
        let shadow = scene.render(1).unwrap().0;
        for &e in &tiles {
            scene
                .world
                .get_mut::<Terrain3d>(e)
                .unwrap()
                .settings
                .far_shadow_steps = 0;
        }
        let lit = scene.render(2).unwrap().0;
        for x in [-0.6, -0.15, 0.07, 0.2, 0.5, 1.5, 3.] {
            let p = Vec3::X * x;
            let a = scene.pixel(&shadow, p);
            let b = scene.pixel(&lit, p);
            assert!(
                a[1].saturating_add(12) < b[1],
                "x={x} shadow={a:?} reference={b:?}"
            );
        }
    }

    #[test]
    #[ignore = "requires a native WGPU adapter"]
    fn carved_ceiling_reveals_background_and_transmits_cascade_light() {
        let mut scene = Scene::new(vulkan(), None);
        sun(&mut scene, 50.);
        let ceiling = Vec3::Y * 3.;
        let empty = scene.render(1).unwrap().0;
        let mut roof = Terrain3d::new(Heightfield3dAsset::flat(5, 5, Vec2::splat(8.), 3.).unwrap());
        roof.settings.skirt_depth = 0.;
        let e = scene.world.spawn((roof, GlobalTransform::IDENTITY)).id();
        let solid = scene.render(2).unwrap().0;
        let mask = vec![0x60, 0x06];
        scene.world.get_mut::<Terrain3d>(e).unwrap().settings.holes = mask.clone();
        let open = scene.render(3).unwrap().0;
        assert_eq!(scene.pixel(&open, ceiling), scene.pixel(&empty, ceiling));
        assert_ne!(scene.pixel(&solid, ceiling), scene.pixel(&open, ceiling));
        let rim = ceiling + Vec3::X * 3.;
        assert_eq!(scene.pixel(&open, rim), scene.pixel(&solid, rim));
        let floor = Terrain3d::new(Heightfield3dAsset::flat(17, 17, Vec2::splat(20.), 0.).unwrap());
        scene.world.spawn((floor, GlobalTransform::IDENTITY));
        let through = scene.render(4).unwrap().0;
        // The view ray hits the center of the opening at y=3. The light ray
        // hits that same opening from the exposed receiver six metres east.
        let below = scene.pixel(&through, ceiling);
        assert_ne!(below, scene.pixel(&empty, ceiling));
        scene
            .world
            .get_mut::<Terrain3d>(e)
            .unwrap()
            .settings
            .holes
            .clear();
        let blocked = scene.render(5).unwrap().0;
        let receiver = Vec3::X * 6.;
        let lit = scene.pixel(&through, receiver);
        let dark = scene.pixel(&blocked, receiver);
        assert!(
            lit[1] > dark[1].saturating_add(12),
            "open={lit:?} closed={dark:?}"
        );
    }
}
