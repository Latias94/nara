use std::{path::Path, sync::Arc};

use nara_asset::{
    AssetProductRef, AssetServer, Assets, Handle, RuntimeAssetSource, SegmentBudgetConfig,
    SegmentError, SegmentGet, SegmentMemory, SegmentSink, SegmentTransport, SegmentedAssetBackend,
    cooked::{AssetBuildManifest, AssetSegmentDescriptor, encode_npak},
    image::{ImageAsset, ImageColorSpace, ImageExtent, ImageFormat},
    set_runtime_asset_source,
    source::content_digest,
};
use nara_core::{Color, Vec2, Vec3, ViewMapping3d};
use nara_ecs::{Entity, World};
use nara_render_3d::{AmbientLight, Camera, CameraProjection, DirectionalLight, Gpu3dPass};
use nara_render_core::{
    Extent2d, ExtractedView, ExtractedViews, RenderFrameSourceGeneration, RenderImage2d,
    RenderImagePacket, RenderTarget, RenderViewId, ViewLoadOp, ViewportRect,
    build_image_render_frame_packet,
    gpu::{GpuContext, RenderInput, Renderer, WgpuNativeWorkStats, readback_rgba8},
};
use nara_render_host::write_rgba8_png;
use nara_scene::spatial::{GlobalTransform, Transform};
use nara_world_3d::{Heightfield3dAsset, Terrain3d, TerrainLayer3d, install_world_3d_features};

const SIZE: usize = 96;
const SAMPLES: usize = 33;
const PROJECTION: CameraProjection = CameraProjection::Orthographic {
    zoom: 1.0,
    height: 7.0,
    near: 0.1,
    far: 40.0,
};

struct Probe {
    gpu: GpuContext,
    renderer: Renderer,
    image: RenderImagePacket,
    generation: RenderFrameSourceGeneration,
    view_id: RenderViewId,
    mapping: ViewMapping3d,
    camera: Entity,
    frame: u64,
}

impl Probe {
    fn new(camera: Entity, pose: Transform) -> Self {
        let gpu = GpuContext::request(
            wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle_from_env()),
            None,
        )
        .expect("native WGPU adapter");
        let info = gpu.adapter().get_info();
        eprintln!("Terrain probe adapter: {} ({:?})", info.name, info.backend);
        let mut renderer = Renderer::new(gpu.clone());
        let mut pass = Gpu3dPass::default();
        install_world_3d_features(&mut pass);
        renderer
            .passes_mut()
            .register_view_pass(nara_render_core::ViewPipelineId::RENDER_3D, pass)
            .unwrap();
        let extent = Extent2d::new(SIZE as u32, SIZE as u32).unwrap();
        let mapping = PROJECTION
            .view_mapping(
                pose.affine().into(),
                ViewportRect::from_extent(extent).unwrap(),
            )
            .unwrap();
        Self {
            gpu,
            renderer,
            image: RenderImagePacket::new(RenderImage2d::allocate_handle().unwrap(), extent)
                .unwrap(),
            generation: RenderFrameSourceGeneration::try_acquire().unwrap(),
            view_id: RenderViewId::try_acquire().unwrap(),
            mapping,
            camera,
            frame: 0,
        }
    }

    fn render(&mut self, world: &World) -> (Vec<u8>, WgpuNativeWorkStats) {
        let mut views = ExtractedViews::default();
        views.push(ExtractedView {
            view_layers: nara_render_core::RenderLayerMask::DEFAULT,
            id: self.view_id,
            camera_entity: self.camera,
            target: RenderTarget::Image(self.image.image()),
            order: 0,
            viewport: ViewportRect::from_extent(self.image.extent()).unwrap(),
            mapping: self.mapping.into(),
            load: ViewLoadOp::Clear(Color::BLACK),
        });
        let packet =
            build_image_render_frame_packet(self.generation, self.frame, &views, self.image)
                .unwrap()
                .unwrap();
        self.frame += 1;
        let input = RenderInput::capture(world, packet);
        let (output, report) = self.renderer.render_to_image(world, &input).unwrap();
        let pixels = readback_rgba8(&self.gpu, output.native_texture().unwrap()).unwrap();
        self.renderer.check_errors().unwrap();
        (pixels, report.work)
    }

    fn pixel(&self, pixels: &[u8], height: f32, z: f32) -> [u8; 4] {
        let ndc = self
            .mapping
            .project(Vec3::new(height / 6.0, height, z))
            .unwrap();
        let x = ((ndc.x * 0.5 + 0.5) * SIZE as f32) as usize;
        let y = ((0.5 - ndc.y * 0.5) * SIZE as f32) as usize;
        let i = (y * SIZE + x) * 4;
        pixels[i..i + 4].try_into().unwrap()
    }

    fn capture(&self, name: &str, pixels: &[u8]) {
        if let Some(directory) = std::env::var_os("NARA_WORLD_3D_TEST_CAPTURES") {
            let path = Path::new(&directory).join(format!("{name}.png"));
            let extent = self.image.extent();
            write_rgba8_png(path, extent.width, extent.height, pixels).unwrap();
        }
    }
}

fn install_image(world: &mut World, id: u8) -> (AssetProductRef, Handle<ImageAsset>) {
    let reference = AssetProductRef::primary(
        format!("0193f990-1111-7000-8000-0000000000{id:02}")
            .parse()
            .unwrap(),
    );
    let handle = world
        .resource_mut::<AssetServer>()
        .reserve_product(reference)
        .unwrap();
    (reference, handle)
}

fn set_texel(world: &mut World, handle: Handle<ImageAsset>, rgba: [u8; 4]) {
    world.resource_mut::<Assets<ImageAsset>>().insert(
        handle,
        ImageAsset::new(
            ImageExtent::new(1, 1),
            ImageFormat::Rgba8,
            ImageColorSpace::Linear,
            rgba.to_vec(),
        )
        .unwrap(),
    );
}

fn cliff() -> Terrain3d {
    let splats: Vec<_> = (0..SAMPLES)
        .flat_map(|row| {
            let weights = if row < SAMPLES / 2 {
                [255, 0, 0, 0]
            } else {
                [0, 0, 0, 255]
            };
            std::iter::repeat_n(weights, SAMPLES)
        })
        .collect();
    let field =
        Heightfield3dAsset::from_fn(SAMPLES, SAMPLES, Vec2::new(2.0, 8.0), 1.0, |x, _| 6.0 * x)
            .unwrap()
            .with_splat_weights(splats)
            .unwrap();
    let mut terrain = Terrain3d::new(field);
    terrain.settings.skirt_depth = 0.0;
    terrain.settings.layers[0] = TerrainLayer3d {
        base_color: Color::rgb(0.2, 0.3, 0.15),
        uv_scale: 0.0,
        ..Default::default()
    };
    terrain.settings.layers[3].base_color = Color::WHITE;
    terrain.settings.layers[3].uv_scale = 0.25;
    terrain
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn steep_terrain_uses_triplanar_albedo_normal_and_ao_roughness_height_arrays() {
    let mut world = World::new();
    world.init_resource::<AssetServer>();
    world.init_resource::<Assets<ImageAsset>>();
    let camera = world
        .spawn(Camera::pbr_3d().try_with_projection(PROJECTION).unwrap())
        .id();
    let ambient = world
        .spawn(AmbientLight {
            color: Color::WHITE,
            intensity: 0.6,
        })
        .id();
    let (albedo, albedo_handle) = install_image(&mut world, 1);
    let (normal, normal_handle) = install_image(&mut world, 2);
    let (ao_roughness_height, ao_roughness_height_handle) = install_image(&mut world, 3);
    let mut terrain = cliff();
    terrain.settings.layers[3].albedo_texture = Some(albedo.into());
    terrain.settings.layers[3].normal_texture = Some(normal.into());
    terrain.settings.layers[3].ao_roughness_height_texture = Some(ao_roughness_height.into());
    let terrain = world
        .spawn((terrain, Transform::IDENTITY, GlobalTransform::IDENTITY))
        .id();
    let pose = Transform::from_translation(Vec3::NEG_X * 16.0)
        .try_looking_at(Vec3::ZERO, Vec3::Y)
        .unwrap();
    let mut probe = Probe::new(camera, pose);
    let (fallback, _) = probe.render(&world);
    let fallback_pixel = probe.pixel(&fallback, 1.0, 1.0);
    assert!(
        fallback_pixel[0] > 120,
        "missing albedo should retain the white layer tint: {fallback_pixel:?}"
    );

    for (handle, format, color_space, mode) in [
        (albedo_handle, ImageFormat::Bc7, ImageColorSpace::Srgb, 0x40),
        (normal_handle, ImageFormat::Bc5, ImageColorSpace::Linear, 0),
        (
            ao_roughness_height_handle,
            ImageFormat::Bc7,
            ImageColorSpace::Linear,
            0x40,
        ),
    ] {
        let mut block = vec![0; format.bytes_per_block() as usize];
        block[0] = mode;
        let cooked = ImageAsset::new(ImageExtent::new(4, 4), format, color_space, block)
            .unwrap()
            .encode_cooked()
            .unwrap();
        world
            .resource_mut::<Assets<ImageAsset>>()
            .insert(handle, ImageAsset::from_cooked(&cooked).unwrap());
    }
    let (compressed, _) = probe.render(&world);
    assert_eq!(
        probe.pixel(&compressed, 1.0, 1.0),
        fallback_pixel,
        "BC5 and BC7 products use the neutral terrain slots"
    );

    let pixels = (0..16).flat_map(|row| {
        if row < 8 {
            [220, 40, 24, 255]
        } else {
            [25, 46, 225, 255]
        }
    });
    world.resource_mut::<Assets<ImageAsset>>().insert(
        albedo_handle,
        ImageAsset::new(
            ImageExtent::new(1, 16),
            ImageFormat::Rgba8,
            ImageColorSpace::Srgb,
            pixels.collect(),
        )
        .unwrap(),
    );
    let (triplanar, _) = probe.render(&world);
    let upper = probe.pixel(&triplanar, 1.0, 1.0);
    let lower = probe.pixel(&triplanar, -1.0, 1.0);
    world.get_mut::<Terrain3d>(terrain).unwrap().settings.layers[3].triplanar_slope_threshold = 1.0;
    let (top_down, _) = probe.render(&world);
    let top_upper = probe.pixel(&top_down, 1.0, 1.0);
    let top_lower = probe.pixel(&top_down, -1.0, 1.0);
    assert!(
        upper[0] > upper[2].saturating_add(70),
        "upper cliff: {upper:?}"
    );
    assert!(
        lower[2] > lower[0].saturating_add(70),
        "lower cliff: {lower:?}"
    );
    assert!(
        top_upper
            .into_iter()
            .zip(top_lower)
            .all(|(a, b)| a.abs_diff(b) <= 2),
        "XZ coordinates must give the same stripe on both rows"
    );
    assert!(
        top_upper[2] > top_upper[0].saturating_add(70),
        "top-down control: {top_upper:?}"
    );
    assert_eq!(
        probe.pixel(&fallback, 1.0, -1.0),
        probe.pixel(&triplanar, 1.0, -1.0),
        "untextured splat slice should retain its tint"
    );
    {
        let settings = &mut world.get_mut::<Terrain3d>(terrain).unwrap().settings;
        settings.steep_triplanar_start = 0.2;
        settings.steep_triplanar_end = 0.4;
        settings.layers[3].uv_scale = 64.0;
        settings.macro_uv_scale = 0.25;
        settings.macro_blend_strength = 1.0;
    }
    let (distant, _) = probe.render(&world);
    probe.capture("terrain-macro-cliff", &distant);
    assert_eq!(probe.pixel(&distant, 1.0, 1.0), upper);
    assert_eq!(probe.pixel(&distant, -1.0, 1.0), lower);
    {
        let settings = &mut world.get_mut::<Terrain3d>(terrain).unwrap().settings;
        settings.steep_triplanar_start = 1.0;
        settings.steep_triplanar_end = 1.0;
        settings.layers[3].uv_scale = 0.25;
        settings.macro_blend_strength = 0.0;
        settings.layers[3].triplanar_slope_threshold = 0.35;
    }

    set_texel(&mut world, ao_roughness_height_handle, [38, 255, 255, 255]);
    let (occluded, _) = probe.render(&world);
    let ao = probe.pixel(&occluded, 1.0, 1.0);
    assert!(
        upper[0] > ao[0].saturating_add(45),
        "AO must attenuate ambient: {upper:?} to {ao:?}"
    );
    set_texel(&mut world, ao_roughness_height_handle, [255; 4]);
    world.get_mut::<AmbientLight>(ambient).unwrap().intensity = 0.0;

    let light_pose = Transform::from_translation(Vec3::Y)
        .try_looking_at(Vec3::ZERO, Vec3::NEG_Z)
        .unwrap();
    let light = world
        .spawn((
            DirectionalLight {
                color: Color::WHITE,
                intensity: 1.7,
                shadows_enabled: false,
            },
            GlobalTransform::from_transform(light_pose),
        ))
        .id();
    let (flat_normal, _) = probe.render(&world);
    let geometric = probe.pixel(&flat_normal, 1.0, 1.0);
    set_texel(&mut world, normal_handle, [128, 128, 255, 255]);
    let (neutral_normal, _) = probe.render(&world);
    assert_eq!(probe.pixel(&neutral_normal, 1.0, 1.0), geometric);
    set_texel(&mut world, normal_handle, [128, 218, 218, 255]);
    let (tilted_normal, _) = probe.render(&world);
    let tilted = probe.pixel(&tilted_normal, 1.0, 1.0);
    assert!(
        tilted[0] > geometric[0].saturating_add(35),
        "cliff normal should tilt toward the light: {geometric:?} to {tilted:?}"
    );

    world
        .resource_mut::<Assets<ImageAsset>>()
        .remove(normal_handle);
    world.get_mut::<Terrain3d>(terrain).unwrap().settings.layers[3].metallic = 1.0;
    let n = Vec3::new(-6.0, 1.0, 0.0).normalize();
    let light_position = 2.0 * n.dot(Vec3::NEG_X) * n - Vec3::NEG_X;
    let specular_pose = Transform::from_translation(light_position)
        .try_looking_at(Vec3::ZERO, Vec3::Y)
        .unwrap();
    *world.get_mut::<GlobalTransform>(light).unwrap() =
        GlobalTransform::from_transform(specular_pose);
    world.get_mut::<DirectionalLight>(light).unwrap().intensity = 0.75;
    let (rough, _) = probe.render(&world);
    let rough = probe.pixel(&rough, 1.0, 1.0);
    set_texel(&mut world, ao_roughness_height_handle, [255, 89, 255, 255]);
    let (smooth, revision_work) = probe.render(&world);
    let smooth_pixel = probe.pixel(&smooth, 1.0, 1.0);
    assert!(
        smooth_pixel[0] > rough[0].saturating_add(35),
        "roughness revision should sharpen the reflection: {rough:?} to {smooth_pixel:?}"
    );
    assert_eq!(
        revision_work.created_texture_calls, 1,
        "only the changed AO/roughness/height array should upload: {revision_work:?}"
    );
    for _ in 0..3 {
        let (steady_pixels, steady) = probe.render(&world);
        assert_eq!(probe.pixel(&steady_pixels, 1.0, 1.0), smooth_pixel);
        assert_eq!(steady.created_buffer_calls, 0, "{steady:?}");
        assert_eq!(steady.created_texture_calls, 0, "{steady:?}");
        assert_eq!(steady.created_geometry_bind_group_calls, 0, "{steady:?}");
    }
    eprintln!(
        "Terrain triplanar above/below {upper:?}/{lower:?}, XZ {top_upper:?}/{top_lower:?}, AO {ao:?}, normal {geometric:?} => {tilted:?}, roughness {rough:?} => {smooth_pixel:?}. One revised texture and three allocation-free frames."
    );
}

struct NoSegmentTransfers;

impl SegmentTransport for NoSegmentTransfers {
    fn get(&self, _: SegmentGet, _: SegmentSink) -> Result<Box<dyn Send + Sync>, SegmentError> {
        panic!("terrain staging must not start segment transfers");
    }
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn terrain_array_retries_under_the_segmented_staging_budget() {
    const BUDGET: usize = 128 * 1024;
    const EDGE: u32 = 512;
    let boot = encode_npak(&[]).unwrap();
    let manifest = AssetBuildManifest::new(
        AssetSegmentDescriptor {
            byte_len: boot.len() as u64,
            digest: content_digest(&boot).into(),
            product_count: 0,
            dependencies: Vec::new(),
        },
        Vec::new(),
        Default::default(),
    )
    .unwrap();
    let backend = SegmentedAssetBackend::new(
        manifest,
        NoSegmentTransfers,
        SegmentBudgetConfig {
            gpu_staging_bytes: BUDGET,
            ..Default::default()
        },
    );
    let mut world = World::new();
    world.init_resource::<AssetServer>();
    world.init_resource::<Assets<ImageAsset>>();
    set_runtime_asset_source(&mut world, RuntimeAssetSource::new(backend.clone())).unwrap();
    let camera = world
        .spawn(Camera::pbr_3d().try_with_projection(PROJECTION).unwrap())
        .id();
    world.spawn(AmbientLight {
        color: Color::WHITE,
        intensity: 0.6,
    });
    let (albedo, handle) = install_image(&mut world, 4);
    let mut terrain = cliff();
    terrain.settings.layers[3].albedo_texture = Some(albedo.into());
    world.spawn((terrain, Transform::IDENTITY, GlobalTransform::IDENTITY));
    let pose = Transform::from_translation(Vec3::NEG_X * 16.0)
        .try_looking_at(Vec3::ZERO, Vec3::Y)
        .unwrap();
    let mut probe = Probe::new(camera, pose);
    probe.gpu.callbacks().set_wake_hook(Some(Arc::new(|| {})));
    let (untextured, _) = probe.render(&world);
    let neutral = probe.pixel(&untextured, 1.0, 1.0);
    assert!(
        neutral[0] > 100,
        "neutral terrain should be visible: {neutral:?}"
    );
    probe.gpu.callbacks().take_redraw_request();

    let occupied = backend.reserve_gpu_staging(BUDGET).unwrap();
    world.resource_mut::<Assets<ImageAsset>>().insert(
        handle,
        ImageAsset::new(
            ImageExtent::new(EDGE, EDGE),
            ImageFormat::Rgba8,
            ImageColorSpace::Srgb,
            [225, 35, 22, 255].repeat((EDGE * EDGE) as usize),
        )
        .unwrap(),
    );
    for _ in 0..2 {
        let (pending, work) = probe.render(&world);
        assert_eq!(probe.pixel(&pending, 1.0, 1.0), neutral);
        assert_eq!(work.issued_texture_write_calls, 0, "{work:?}");
        assert_eq!(backend.budget_used(SegmentMemory::GpuStaging), BUDGET);
        assert!(probe.gpu.callbacks().take_redraw_request());
    }
    drop(occupied);

    let (resident, work) = probe.render(&world);
    probe.capture("terrain-budget-array", &resident);
    let red = probe.pixel(&resident, 1.0, 1.0);
    assert!(
        red[0] > red[2].saturating_add(70),
        "stitched terrain array: {red:?}"
    );
    // Per layer, the 512² and 256² levels use eight and two writes. The other eight
    // levels fit in a single write each. The backend enforces the limit on each lease.
    assert_eq!(work.issued_texture_write_calls, 4 * (8 + 2 + 8), "{work:?}");
    assert_eq!(backend.budget_used(SegmentMemory::GpuStaging), 0);
    let (steady, work) = probe.render(&world);
    assert_eq!(probe.pixel(&steady, 1.0, 1.0), red);
    assert_eq!(work.issued_texture_write_calls, 0, "{work:?}");
    assert_eq!(work.created_texture_calls, 0, "{work:?}");
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn terrain_normal_detail_keeps_its_slope_under_non_uniform_and_mirrored_scale() {
    let mut world = World::new();
    world.init_resource::<AssetServer>();
    world.init_resource::<Assets<ImageAsset>>();
    let camera = world
        .spawn(Camera::pbr_3d().try_with_projection(PROJECTION).unwrap())
        .id();
    world.spawn(AmbientLight {
        color: Color::BLACK,
        intensity: 0.0,
    });
    let sun_pose = |sign| {
        let toward_sun = Vec3::new(0.9 * sign, 0.25, -0.45);
        Transform::from_translation(toward_sun)
            .try_looking_at(Vec3::ZERO, Vec3::Y)
            .unwrap()
    };
    let light = world
        .spawn((
            DirectionalLight {
                color: Color::WHITE,
                intensity: 1.7,
                shadows_enabled: false,
            },
            GlobalTransform::from_transform(sun_pose(1.0)),
        ))
        .id();
    let (normal, handle) = install_image(&mut world, 5);
    let mut terrain =
        Terrain3d::new(Heightfield3dAsset::flat(SAMPLES, SAMPLES, Vec2::splat(8.0), 0.0).unwrap());
    terrain.settings.layers[0] = TerrainLayer3d {
        base_color: Color::rgb(0.55, 0.55, 0.55),
        normal_texture: Some(normal.into()),
        uv_scale: 0.0,
        ..Default::default()
    };
    let entity = world
        .spawn((terrain, Transform::IDENTITY, GlobalTransform::IDENTITY))
        .id();
    let pose = Transform::from_translation(Vec3::new(0.0, 8.0, 12.0))
        .try_looking_at(Vec3::ZERO, Vec3::Y)
        .unwrap();
    let mut probe = Probe::new(camera, pose);
    let (flat, _) = probe.render(&world);
    let geometric = probe.pixel(&flat, 0.0, 0.0);

    // Tilt about 45 degrees from +Y, toward both U and V of the ground projection.
    set_texel(&mut world, handle, [208, 170, 218, 255]);
    let (unscaled, _) = probe.render(&world);
    probe.capture("terrain-normal-unscaled", &unscaled);
    let reference = probe.pixel(&unscaled, 0.0, 0.0);
    assert!(
        reference[0] > geometric[0].saturating_add(25),
        "{geometric:?} to {reference:?}"
    );

    for scale in [4.0_f32, -4.0] {
        let pose = Transform::from_scale(Vec3::new(scale, 1.0, 1.0));
        *world.get_mut::<GlobalTransform>(entity).unwrap() = GlobalTransform::from_transform(pose);
        *world.get_mut::<GlobalTransform>(light).unwrap() =
            GlobalTransform::from_transform(sun_pose(scale.signum()));
        let (scaled, _) = probe.render(&world);
        probe.capture(&format!("terrain-normal-scale-{scale}"), &scaled);
        let pixel = probe.pixel(&scaled, 0.0, 0.0);
        assert!(
            pixel
                .iter()
                .zip(reference)
                .all(|(actual, expected)| actual.abs_diff(expected) <= 2),
            "X scale {scale} changed the normal detail lighting: {reference:?} to {pixel:?}"
        );
    }
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn terrain_streamable_d2_array_mip_stepping_and_gl_guard() {
    use nara_asset::image::{
        ImageContentHash, ImageFlags, ImageMipLoadError, ImageMipProvider,
        StreamableImageDescriptor,
    };
    use nara_render_core::gpu::{
        MipStreamingConfig, RenderMemoryBudget, gl_safe_d2_array_layers,
        is_gl_cube_ambiguous_d2_array,
    };
    use std::sync::atomic::{AtomicUsize, Ordering};

    // Verify OpenGL 6-layer cube-ambiguity guard invariants.
    assert!(is_gl_cube_ambiguous_d2_array(64, 64, 1));
    assert!(is_gl_cube_ambiguous_d2_array(64, 64, 6));
    assert!(!is_gl_cube_ambiguous_d2_array(64, 64, 4));
    assert_eq!(gl_safe_d2_array_layers(wgpu::Backend::Gl, 64, 64, 6), 7);
    assert_eq!(gl_safe_d2_array_layers(wgpu::Backend::Vulkan, 64, 64, 6), 6);

    struct TerrainColorProvider {
        levels: Vec<Vec<u8>>,
        mip0_decodes: Arc<AtomicUsize>,
    }
    impl ImageMipProvider for TerrainColorProvider {
        fn load_mip(&self, level: u32) -> Result<Vec<u8>, ImageMipLoadError> {
            if level == 0 {
                self.mip0_decodes.fetch_add(1, Ordering::Relaxed);
            }
            self.levels
                .get(level as usize)
                .cloned()
                .ok_or(ImageMipLoadError::OutOfRange {
                    level,
                    count: self.levels.len() as u32,
                })
        }
    }

    // Build a 256x256 9-mip streamable terrain layer: mip 0 = Red, tail (mip 2 = 64x64) = Blue.
    let extent = ImageExtent::new(256, 256);
    let mip_count = extent.mip_level_count();
    let tail_base = 2;
    let mut levels = Vec::with_capacity(mip_count as usize);
    for level in 0..mip_count {
        let ext = extent.mip_extent(level).unwrap();
        let rgba = if level == 0 {
            [225, 32, 24, 255]
        } else {
            [24, 40, 225, 255]
        };
        levels.push(rgba.repeat(ext.pixel_count() as usize));
    }
    let mut tail_pixels = Vec::new();
    for bytes in &levels[tail_base as usize..] {
        tail_pixels.extend_from_slice(bytes);
    }
    let mip0_decodes = Arc::new(AtomicUsize::new(0));
    let stable_id = ImageContentHash::for_streamable(
        extent,
        ImageFormat::Rgba8,
        ImageColorSpace::Srgb,
        ImageFlags::empty(),
        mip_count,
        content_digest(b"terrain-streamable-layer3"),
        b"terrain-streamable-layer3",
    );
    let streamable_layer = ImageAsset::from_streamable(
        StreamableImageDescriptor::new(
            extent,
            ImageFormat::Rgba8,
            ImageColorSpace::Srgb,
            ImageFlags::empty(),
            mip_count,
            tail_base,
            stable_id,
            tail_pixels,
            Arc::new(TerrainColorProvider {
                levels,
                mip0_decodes: Arc::clone(&mip0_decodes),
            }),
        )
        .unwrap(),
    );
    let layer_hash = streamable_layer.content_hash();

    let mut world = World::new();
    world.init_resource::<AssetServer>();
    world.init_resource::<Assets<ImageAsset>>();
    world.insert_resource(RenderMemoryBudget {
        mip_streaming: MipStreamingConfig::minimal_test(),
        ..RenderMemoryBudget::desktop()
    });
    let camera = world
        .spawn(Camera::pbr_3d().try_with_projection(PROJECTION).unwrap())
        .id();
    world.spawn(AmbientLight {
        color: Color::WHITE,
        intensity: 0.85,
    });
    let (albedo_ref, albedo_handle) = install_image(&mut world, 77);
    world
        .resource_mut::<Assets<ImageAsset>>()
        .insert(albedo_handle, streamable_layer);

    let mut terrain = cliff();
    terrain.settings.layers[3].albedo_texture = Some(albedo_ref.into());
    // Choose uv_scale = 0.03 so a 256x256 texture has < 1 texel/pixel on the 96x96 viewport
    // (hardware LOD <= 0) and distinctly distinguishes mip 0 (Red) from tail mip 2 (Blue).
    terrain.settings.layers[3].uv_scale = 0.03;
    world.spawn((terrain, Transform::IDENTITY, GlobalTransform::IDENTITY));
    let pose = Transform::from_translation(Vec3::NEG_X * 16.0)
        .try_looking_at(Vec3::ZERO, Vec3::Y)
        .unwrap();
    let mut probe = Probe::new(camera, pose);

    // Frame 0: cold load mounts ONLY the 64x64 tail (Blue, 0 mip-0 CPU decodes, 0 blank frames!).
    // During Frame 0 prepare, TerrainFeature3d automatically submits mip-0 array demand!
    let (cold_px, _) = probe.render(&world);
    let cold_sample = probe.pixel(&cold_px, 1.0, 1.0);
    assert!(
        cold_sample[2] > cold_sample[0].saturating_add(50),
        "cold terrain array must sample Blue tail, got {cold_sample:?}"
    );
    assert_eq!(mip0_decodes.load(Ordering::Relaxed), 0);

    // Frame 1: automatic TerrainFeature3d array demand promotes coherent D2Array to mip 0!
    let _ = probe.render(&world);
    assert_eq!(mip0_decodes.load(Ordering::Relaxed), 1);
    assert_eq!(probe.renderer.mip_residency_stats().promotions, 1);

    // Frame 2: TerrainTextureCache re-queries residency, invalidates cached D2Array view &
    // TerrainGpu bind group, rendering mip-0 Red!
    let (promoted_px, work_promoted) = probe.render(&world);
    let promoted_sample = probe.pixel(&promoted_px, 1.0, 1.0);
    assert!(
        promoted_sample[0] > promoted_sample[2].saturating_add(50),
        "promoted terrain array must sample Red mip 0 after revision invalidation, got {promoted_sample:?}"
    );
    assert_eq!(work_promoted.created_texture_calls, 0);

    // Frame 3 -> 5: zoom out (height = 56.0 -> texels_per_px ~4.5 -> automatic desired_mip = 2)
    // so TerrainFeature3d automatically demotes back to tail mip 2 with 0 extra CPU decodes,
    // then switch back to close-up to verify readback samples Blue tail again!
    let far_projection = CameraProjection::Orthographic {
        zoom: 1.0,
        height: 56.0,
        near: 0.1,
        far: 40.0,
    };
    let close_mapping = probe.mapping;
    probe.mapping = far_projection
        .view_mapping(
            pose.affine().into(),
            ViewportRect::from_extent(probe.image.extent()).unwrap(),
        )
        .unwrap();
    // Frame 3 (far): prepares automatic desired_mip = 2 for Frame 4.
    let _ = probe.render(&world);
    // Frames 4..=6 (far): D2Array honors MipStreamingConfig::minimal_test().demote_grace_frames (4),
    // holding the promoted mip across the first 3 coarse-demand frames to prevent thrashing.
    for _ in 0..3 {
        let _ = probe.render(&world);
        assert_eq!(probe.renderer.mip_residency_stats().demotions, 0);
    }
    // Frame 7 (far): 4th consecutive coarse-demand frame commits demotion to tail mip 2
    // (0 extra CPU decodes) and keeps automatic demand at mip 2 so Frame 8 renders the demoted tail
    // with 0 allocations.
    let _ = probe.render(&world);
    assert_eq!(mip0_decodes.load(Ordering::Relaxed), 1);
    assert_eq!(probe.renderer.mip_residency_stats().demotions, 1);
    let _ = layer_hash;
    // Frame 8 (close): renders the already-committed demoted Blue tail with 0 texture creations!
    probe.mapping = close_mapping;
    let (demoted_px, work_demoted) = probe.render(&world);
    let demoted_sample = probe.pixel(&demoted_px, 1.0, 1.0);
    assert!(
        demoted_sample[2] > demoted_sample[0].saturating_add(50),
        "demoted terrain array must sample Blue tail again, got {demoted_sample:?}"
    );
    assert_eq!(work_demoted.created_texture_calls, 0);
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn terrain_streamable_auto_promotes_without_manual_demand() {
    use nara_asset::image::{
        ImageContentHash, ImageFlags, ImageMipLoadError, ImageMipProvider,
        StreamableImageDescriptor,
    };
    use nara_render_core::gpu::{MipStreamingConfig, RenderMemoryBudget};
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct AutoTerrainProvider {
        levels: Vec<Vec<u8>>,
        mip0_decodes: Arc<AtomicUsize>,
    }
    impl ImageMipProvider for AutoTerrainProvider {
        fn load_mip(&self, level: u32) -> Result<Vec<u8>, ImageMipLoadError> {
            if level == 0 {
                self.mip0_decodes.fetch_add(1, Ordering::Relaxed);
            }
            self.levels
                .get(level as usize)
                .cloned()
                .ok_or(ImageMipLoadError::OutOfRange {
                    level,
                    count: self.levels.len() as u32,
                })
        }
    }

    let extent = ImageExtent::new(256, 256);
    let mip_count = extent.mip_level_count();
    let tail_base = 2; // 64x64 Blue tail, 256x256 Red mip 0
    let mut levels = Vec::with_capacity(mip_count as usize);
    for level in 0..mip_count {
        let ext = extent.mip_extent(level).unwrap();
        let rgba = if level == 0 {
            [225, 32, 24, 255]
        } else {
            [24, 40, 225, 255]
        };
        levels.push(rgba.repeat(ext.pixel_count() as usize));
    }
    let mut tail_pixels = Vec::new();
    for bytes in &levels[tail_base as usize..] {
        tail_pixels.extend_from_slice(bytes);
    }
    let mip0_decodes = Arc::new(AtomicUsize::new(0));
    let stable_id = ImageContentHash::for_streamable(
        extent,
        ImageFormat::Rgba8,
        ImageColorSpace::Srgb,
        ImageFlags::empty(),
        mip_count,
        content_digest(b"terrain-auto-promote-layer3"),
        b"terrain-auto-promote-layer3",
    );
    let streamable_layer = ImageAsset::from_streamable(
        StreamableImageDescriptor::new(
            extent,
            ImageFormat::Rgba8,
            ImageColorSpace::Srgb,
            ImageFlags::empty(),
            mip_count,
            tail_base,
            stable_id,
            tail_pixels,
            Arc::new(AutoTerrainProvider {
                levels,
                mip0_decodes: Arc::clone(&mip0_decodes),
            }),
        )
        .unwrap(),
    );

    let mut world = World::new();
    world.init_resource::<AssetServer>();
    world.init_resource::<Assets<ImageAsset>>();
    world.insert_resource(RenderMemoryBudget {
        mip_streaming: MipStreamingConfig::minimal_test(),
        ..RenderMemoryBudget::desktop()
    });
    let camera = world
        .spawn(Camera::pbr_3d().try_with_projection(PROJECTION).unwrap())
        .id();
    world.spawn(AmbientLight {
        color: Color::WHITE,
        intensity: 0.85,
    });
    let (albedo_ref, albedo_handle) = install_image(&mut world, 78);
    world
        .resource_mut::<Assets<ImageAsset>>()
        .insert(albedo_handle, streamable_layer);

    let mut terrain = cliff();
    terrain.settings.layers[3].albedo_texture = Some(albedo_ref.into());
    terrain.settings.layers[3].uv_scale = 0.03;
    world.spawn((terrain, Transform::IDENTITY, GlobalTransform::IDENTITY));
    let pose = Transform::from_translation(Vec3::NEG_X * 16.0)
        .try_looking_at(Vec3::ZERO, Vec3::Y)
        .unwrap();
    let mut probe = Probe::new(camera, pose);

    // NO manual `submit_mip_demand` or `submit_array_mip_demand` anywhere in this test!
    // Frame 0: cold load mounts Blue tail (0 mip-0 decodes) and TerrainFeature3d submits demand.
    let (px0, _) = probe.render(&world);
    let sample0 = probe.pixel(&px0, 1.0, 1.0);
    assert!(
        sample0[2] > sample0[0].saturating_add(50),
        "cold load must sample Blue tail, got {sample0:?}"
    );
    assert_eq!(mip0_decodes.load(Ordering::Relaxed), 0);

    // Frame 1: pre-consumer migration automatically promotes terrain D2Array to mip 0!
    let _ = probe.render(&world);
    assert_eq!(mip0_decodes.load(Ordering::Relaxed), 1);
    assert_eq!(probe.renderer.mip_residency_stats().promotions, 1);

    // Frame 2: automatically samples promoted Red mip 0 with 0 extra texture allocations!
    let (px2, work2) = probe.render(&world);
    let sample2 = probe.pixel(&px2, 1.0, 1.0);
    assert!(
        sample2[0] > sample2[2].saturating_add(50),
        "close-up terrain must automatically promote to Red mip 0, got {sample2:?}"
    );
    assert_eq!(work2.created_texture_calls, 0);
}
