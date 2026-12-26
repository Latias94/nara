use std::{path::Path, sync::Arc, time::Duration};

use nara_app::VirtualTime;
use nara_asset::model::{Material3dAsset, Material3dDescriptor, ShadingModel3d};
use nara_core::{Color, Vec2, Vec3};
use nara_ecs::{Entity, World};
use nara_render_3d::{
    AmbientLight, Camera, CameraProjection, DirectionalLight, Gpu3dPass, Mesh3d, MsaaSamples,
    NotShadowCaster, PbrViewInheritance, ShadowConfig3d, StandardMaterial, geometry,
};
use nara_render_core::{
    Extent2d, ExtractedView, ExtractedViews, RenderFrameBuilder, RenderFrameSourceGeneration,
    RenderImage2d, RenderImagePacket, RenderTarget, RenderViewId, ViewLoadOp, ViewportRect,
    gpu::{GpuContext, RenderReport, Renderer, WgpuImageOutput, post_process::HdrSettings},
};
use nara_render_data::RenderLayers;
use nara_render_host::write_rgba8_png;
use nara_scene::{
    WorldOriginOffset3d,
    spatial::{GlobalTransform, InheritedVisibility, Transform},
};
use nara_world_3d::{
    FoliageFeature3d, FoliageField3d, FoliageSettings3d, FoliageSpeciesKind3d, FoliageSpeciesMix3d,
    FoliageSpeciesWeight3d, Heightfield3dAsset, InteractorShape3d, PlanarReflectionGuard,
    Terrain3d, TerrainLayer3d, TerrainMaterialSplat3d, TerrainSplatTexel3d, WorldInteractor3d,
    WorldInteractorState3d, install_world_3d_features,
};

struct Capture {
    gpu: GpuContext,
    renderer: Renderer,
    generation: RenderFrameSourceGeneration,
    next_frame: u64,
    extent: Extent2d,
    stride: u32,
    readback: wgpu::Buffer,
}

impl Capture {
    fn new(width: u32, height: u32) -> Self {
        Self::with_setup(width, height, install_world_3d_features)
    }

    fn with_pre_visibility_foliage(width: u32, height: u32) -> Self {
        Self::with_setup(width, height, |pass| {
            pass.register_feature(nara_world_3d::TerrainFeature3d::default());
            FoliageFeature3d::default().register(pass);
        })
    }

    fn with_setup(width: u32, height: u32, setup: impl FnOnce(&mut Gpu3dPass)) -> Self {
        let gpu = GpuContext::request(
            wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle_from_env()),
            None,
        )
        .expect("native WGPU adapter");
        let mut renderer = Renderer::new(gpu.clone());
        let mut pass = Gpu3dPass::default();
        setup(&mut pass);
        renderer
            .passes_mut()
            .register_view_pass(nara_render_core::ViewPipelineId::RENDER_3D, pass)
            .unwrap();
        let extent = Extent2d::new(width, height).unwrap();
        let stride = (width * 4).next_multiple_of(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT);
        let readback = gpu.device().create_buffer(&wgpu::BufferDescriptor {
            label: Some("nara_foliage_craft_readback"),
            size: u64::from(stride) * u64::from(height),
            usage: wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        Self {
            gpu,
            renderer,
            generation: RenderFrameSourceGeneration::try_acquire().unwrap(),
            next_frame: 0,
            extent,
            stride,
            readback,
        }
    }

    fn image(&self) -> RenderImagePacket {
        RenderImagePacket::new(RenderImage2d::allocate_handle().unwrap(), self.extent).unwrap()
    }

    fn draw(
        &mut self,
        world: &World,
        images: &[RenderImagePacket],
        views: &[ExtractedView],
    ) -> (Vec<Vec<[u8; 4]>>, RenderReport) {
        let mut extracted = ExtractedViews::default();
        for view in views {
            extracted.push(*view);
        }
        if let Some(origin) = world.get_resource::<WorldOriginOffset3d>() {
            extracted.set_world_origin_offset(origin.accumulated_offset);
        }
        let mut builder = RenderFrameBuilder::new(self.generation, self.next_frame, &extracted);
        self.next_frame += 1;
        for &image in images {
            builder.add_image(image);
        }
        let output = self
            .renderer
            .render_frame(world, &builder.build().unwrap(), &[])
            .unwrap();
        let pixels = images
            .iter()
            .map(|image| {
                self.read_pixels(
                    &output
                        .images
                        .iter()
                        .find(|(packet, _)| packet.image() == image.image())
                        .unwrap()
                        .1,
                )
            })
            .collect();
        self.renderer.check_errors().unwrap();
        (pixels, output.report)
    }

    fn read_pixels(&self, output: &WgpuImageOutput) -> Vec<[u8; 4]> {
        let mut encoder = self
            .gpu
            .device()
            .create_command_encoder(&Default::default());
        encoder.copy_texture_to_buffer(
            output.native_texture().unwrap().as_image_copy(),
            wgpu::TexelCopyBufferInfo {
                buffer: &self.readback,
                layout: wgpu::TexelCopyBufferLayout {
                    bytes_per_row: Some(self.stride),
                    ..Default::default()
                },
            },
            wgpu::Extent3d {
                width: self.extent.width,
                height: self.extent.height,
                depth_or_array_layers: 1,
            },
        );
        let submission = self.gpu.queue().submit([encoder.finish()]);
        let (tx, rx) = std::sync::mpsc::channel();
        let slice = self.readback.slice(..);
        slice.map_async(wgpu::MapMode::Read, move |res| tx.send(res).unwrap());
        let timeout = Duration::from_secs(10);
        self.gpu
            .device()
            .poll(wgpu::PollType::Wait {
                submission_index: Some(submission),
                timeout: Some(timeout),
            })
            .unwrap();
        rx.recv_timeout(timeout).unwrap().unwrap();
        let bytes = slice.get_mapped_range().unwrap();
        let pixels = bytes
            .chunks_exact(self.stride as usize)
            .flat_map(|row| {
                bytemuck::cast_slice::<u8, [u8; 4]>(&row[..self.extent.width as usize * 4])
                    .iter()
                    .copied()
            })
            .collect();
        drop(bytes);
        self.readback.unmap();
        pixels
    }
}

fn base_world(shadows: bool) -> World {
    let mut world = World::new();
    world.init_resource::<VirtualTime>();
    world.init_resource::<WorldInteractorState3d>();
    world.insert_resource(ShadowConfig3d {
        cascade_resolution: 1024,
        ..Default::default()
    });
    world.spawn((
        AmbientLight {
            color: Color::rgb(0.86, 0.92, 1.0),
            intensity: 0.55,
        },
        RenderLayers::ALL,
    ));
    world.spawn((
        DirectionalLight {
            color: Color::rgb(1.0, 0.94, 0.82),
            intensity: 2.8,
            shadows_enabled: shadows,
        },
        GlobalTransform::from_transform(
            Transform::from_translation(Vec3::new(14.0, 18.0, 12.0))
                .try_looking_at(Vec3::ZERO, Vec3::Y)
                .unwrap(),
        ),
        RenderLayers::ALL,
    ));
    world
}

fn spawn_camera(world: &mut World, samples: MsaaSamples) -> Entity {
    let mut camera = Camera::pbr_3d();
    camera.pbr_mut().unwrap().msaa = samples;
    world.spawn((camera, RenderLayers::DEFAULT)).id()
}

fn make_view(
    image: RenderImagePacket,
    camera: Entity,
    eye: Vec3,
    focus: Vec3,
    clear: Color,
) -> ExtractedView {
    let viewport = ViewportRect::from_extent(image.extent()).unwrap();
    let pose = Transform::from_translation(eye)
        .try_looking_at(focus, Vec3::Y)
        .unwrap();
    ExtractedView {
        view_layers: nara_render_core::RenderLayerMask::DEFAULT,
        id: RenderViewId::try_acquire().unwrap(),
        camera_entity: camera,
        target: RenderTarget::Image(image.image()),
        order: 0,
        viewport,
        mapping: CameraProjection::Perspective {
            fov_y: 52.0_f32.to_radians(),
            near: 0.1,
            far: Some(150.0),
        }
        .view_mapping(pose.affine().into(), viewport)
        .unwrap()
        .into(),
        load: ViewLoadOp::Clear(clear),
    }
}

fn extract_interactors(world: &mut World, elapsed: Duration, delta: Duration) {
    let origin = world
        .get_resource::<WorldOriginOffset3d>()
        .copied()
        .unwrap_or_default();
    world.insert_resource(VirtualTime {
        elapsed,
        delta,
        ..Default::default()
    });
    world.resource_scope(|world, mut state: nara_ecs::Mut<WorldInteractorState3d>| {
        let mut query = world.query::<(
            Entity,
            &WorldInteractor3d,
            &GlobalTransform,
            Option<&RenderLayers>,
        )>();
        state.extract_layered(delta.as_secs_f32(), origin, query.iter(world));
    });
}

fn mean_rgb_region(
    pixels: &[[u8; 4]],
    width: usize,
    x0: usize,
    x1: usize,
    y0: usize,
    y1: usize,
) -> [f32; 3] {
    let mut sum = [0.0_f64; 3];
    let mut count = 0usize;
    for y in y0..y1 {
        for x in x0..x1 {
            let p = pixels[y * width + x];
            sum[0] += f64::from(p[0]);
            sum[1] += f64::from(p[1]);
            sum[2] += f64::from(p[2]);
            count += 1;
        }
    }
    let denom = count.max(1) as f64;
    [
        (sum[0] / denom) as f32,
        (sum[1] / denom) as f32,
        (sum[2] / denom) as f32,
    ]
}

fn mean_abs_diff(a: &[[u8; 4]], b: &[[u8; 4]]) -> f32 {
    assert_eq!(a.len(), b.len());
    let total: u64 = a
        .iter()
        .zip(b)
        .map(|(p, q)| {
            u64::from(p[0].abs_diff(q[0]))
                + u64::from(p[1].abs_diff(q[1]))
                + u64::from(p[2].abs_diff(q[2]))
        })
        .sum();
    total as f32 / (a.len().max(1) * 3) as f32
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn default_settings_preserve_grass_and_pixel_card_parity() {
    let mut capture = Capture::new(256, 192);
    let mut world = base_world(false);
    let camera = spawn_camera(&mut world, MsaaSamples::Off);
    let hf = Arc::new(Heightfield3dAsset::flat(17, 17, Vec2::splat(20.0), 0.0).unwrap());

    let default_settings = FoliageSettings3d {
        spacing: 0.18,
        min_elevation: -1.0,
        use_world_wind: false,
        wind_strength: 0.0,
        ..Default::default()
    };
    let field = world
        .spawn((
            FoliageField3d::new(hf).with_settings(default_settings),
            GlobalTransform::IDENTITY,
            InheritedVisibility::VISIBLE,
        ))
        .id();

    let img = capture.image();
    let v = make_view(
        img,
        camera,
        Vec3::new(0.0, 2.2, 6.0),
        Vec3::new(0.0, 0.3, 0.0),
        Color::rgb(0.02, 0.03, 0.05),
    );
    let (frames_default, _) = capture.draw(&world, &[img], &[v]);
    let default_pixels = &frames_default[0];
    let green_count = default_pixels
        .iter()
        .filter(|p| p[1] > p[0].saturating_add(15) && p[1] > p[2].saturating_add(15))
        .count();
    assert!(
        green_count > 4_000,
        "default grass should fill the meadow, got {green_count} green pixels"
    );

    // Explicitly re-assign default values for all new craft knobs; output must match exactly.
    let mut explicit_defaults = default_settings;
    explicit_defaults.clump_scale = 0.0;
    explicit_defaults.clump_strength = 0.0;
    explicit_defaults.terrain_root_blend = 0.0;
    explicit_defaults.terrain_normal_blend = 0.36;
    explicit_defaults.trail_enabled = false;
    explicit_defaults.species_mix = FoliageSpeciesMix3d::default();
    world.get_mut::<FoliageField3d>(field).unwrap().settings = explicit_defaults;
    let img2 = capture.image();
    let v2 = make_view(
        img2,
        camera,
        Vec3::new(0.0, 2.2, 6.0),
        Vec3::new(0.0, 0.3, 0.0),
        Color::rgb(0.02, 0.03, 0.05),
    );
    let (frames_explicit, _) = capture.draw(&world, &[img2], &[v2]);
    assert!(
        mean_abs_diff(default_pixels, &frames_explicit[0]) < 0.05,
        "explicit defaults must remain bit-consistent with stock grass"
    );

    // Pixel-card preset must render cleanly without errors or unwanted SDF discard.
    let mut card_settings = FoliageSettings3d::pixel_card_preset();
    card_settings.min_elevation = -1.0;
    card_settings.use_world_wind = false;
    card_settings.wind_strength = 0.0;
    world.get_mut::<FoliageField3d>(field).unwrap().settings = card_settings;
    let img3 = capture.image();
    let v3 = make_view(
        img3,
        camera,
        Vec3::new(0.0, 2.2, 6.0),
        Vec3::new(0.0, 0.3, 0.0),
        Color::rgb(0.02, 0.03, 0.05),
    );
    let (frames_card, _) = capture.draw(&world, &[img3], &[v3]);
    let card_green = frames_card[0]
        .iter()
        .filter(|p| p[1] > p[0].saturating_add(12) && p[1] > p[2].saturating_add(12))
        .count();
    assert!(
        card_green > 3_000,
        "pixel-card preset should render lush tufts, got {card_green} green pixels"
    );
    assert!(
        mean_abs_diff(default_pixels, &frames_card[0]) > 4.0,
        "pixel-card mode should visibly differ from standard blades"
    );
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn voronoi_clumping_and_terrain_root_blend_rgba_and_indexed_splats() {
    let mut capture = Capture::new(256, 192);
    let mut world = base_world(false);
    let camera = spawn_camera(&mut world, MsaaSamples::Off);

    // 1. Linked Terrain3d with 4-channel RGBA splat (red clay on left, golden sand on right)
    //    paired with a SEPARATE FoliageField3d carrying its own grass density mask.
    let cols = 17usize;
    let rows = 17usize;
    let mut terrain_splats = Vec::with_capacity(cols * rows);
    let mut grass_mask_splats = Vec::with_capacity(cols * rows);
    for _z in 0..rows {
        for x in 0..cols {
            if x < cols / 2 {
                terrain_splats.push([255, 0, 0, 0]);
            } else {
                terrain_splats.push([0, 255, 0, 0]);
            }
            // Grass density mask lives in channel 2 everywhere — intentionally disjoint from terrain's ch 0/1!
            grass_mask_splats.push([0, 0, 255, 0]);
        }
    }
    let terrain_hf = Arc::new(
        Heightfield3dAsset::flat(rows, cols, Vec2::splat(20.0), 0.0)
            .unwrap()
            .with_splat_weights(terrain_splats)
            .unwrap(),
    );
    let grass_hf = Arc::new(
        Heightfield3dAsset::flat(rows, cols, Vec2::splat(20.0), 0.0)
            .unwrap()
            .with_splat_weights(grass_mask_splats)
            .unwrap(),
    );

    let mut terrain = Terrain3d::new(terrain_hf);
    terrain.settings.layers[0] = TerrainLayer3d {
        base_color: Color::rgb(0.88, 0.08, 0.06),
        uv_scale: 0.0,
        ..Default::default()
    };
    terrain.settings.layers[1] = TerrainLayer3d {
        base_color: Color::rgb(0.08, 0.16, 0.90),
        uv_scale: 0.0,
        ..Default::default()
    };
    let terrain_entity = world
        .spawn((
            terrain,
            GlobalTransform::IDENTITY,
            InheritedVisibility::VISIBLE,
        ))
        .id();

    let base_settings = FoliageSettings3d {
        spacing: 0.14,
        blade_width: 0.11,
        blade_height_min: 0.45,
        blade_height_max: 0.70,
        min_elevation: -1.0,
        splat_channel: Some(2),
        splat_threshold: 0.5,
        use_world_wind: false,
        wind_strength: 0.0,
        root_color: Color::rgb(0.06, 0.25, 0.06),
        tip_color: Color::rgb(0.10, 0.32, 0.08),
        dry_tip_color: Color::rgb(0.10, 0.32, 0.08),
        ..Default::default()
    };
    let grass_entity = world
        .spawn((
            FoliageField3d::new(grass_hf)
                .with_terrain(terrain_entity)
                .with_settings(base_settings),
            GlobalTransform::IDENTITY,
            InheritedVisibility::VISIBLE,
        ))
        .id();

    let eye = Vec3::new(0.0, 2.8, 5.2);
    let focus = Vec3::new(0.0, 0.2, 0.0);
    let render_once = |cap: &mut Capture, w: &World| {
        let img = cap.image();
        let v = make_view(img, camera, eye, focus, Color::BLACK);
        cap.draw(w, &[img], &[v]).0.pop().unwrap()
    };

    let unblended = render_once(&mut capture, &world);

    // Enable Voronoi clumping and verify visible macro-clump modulation.
    let mut clumped_settings = base_settings;
    clumped_settings.clump_scale = 2.0;
    clumped_settings.clump_strength = 0.92;
    clumped_settings.clump_lean_coherence = 0.85;
    clumped_settings.dry_tip_color = Color::rgb(0.65, 0.50, 0.14);
    world
        .get_mut::<FoliageField3d>(grass_entity)
        .unwrap()
        .settings = clumped_settings;
    let clumped = render_once(&mut capture, &world);
    let clump_diff = mean_abs_diff(&unblended, &clumped);
    assert!(
        clump_diff > 2.5,
        "Voronoi clumping must visibly modulate blade height, lean, and tint (diff={clump_diff})"
    );

    // Enable terrain root blending on the 4-channel RGBA splat terrain.
    let mut blended_settings = base_settings;
    blended_settings.terrain_root_blend = 1.0;
    blended_settings.terrain_normal_blend = 0.65;
    world
        .get_mut::<FoliageField3d>(grass_entity)
        .unwrap()
        .settings = blended_settings;
    let blended_rgba = render_once(&mut capture, &world);
    let left_rgba = mean_rgb_region(&blended_rgba, 256, 20, 110, 70, 175);
    let right_rgba = mean_rgb_region(&blended_rgba, 256, 146, 236, 70, 175);
    let left_unblended = mean_rgb_region(&unblended, 256, 20, 110, 70, 175);
    let right_unblended = mean_rgb_region(&unblended, 256, 146, 236, 70, 175);
    assert!(
        (left_rgba[0] - left_unblended[0]) > 6.0 && left_rgba[0] > right_rgba[0] + 10.0,
        "left-half grass roots should blend toward red layer 0: left={left_rgba:?}, right={right_rgba:?}, unblended={left_unblended:?}"
    );
    assert!(
        (right_rgba[2] - right_unblended[2]) > 6.0 && right_rgba[2] > left_rgba[2] + 10.0,
        "right-half grass roots should blend toward blue layer 1: left={left_rgba:?}, right={right_rgba:?}, unblended={right_unblended:?}"
    );

    // 2. Same-entity Terrain3d using a 6-layer indexed TerrainMaterialSplat3d palette + cliff slope_layer.
    world.despawn(grass_entity);
    world.despawn(terrain_entity);

    let mut indexed_samples = Vec::with_capacity(cols * rows);
    for _z in 0..rows {
        for x in 0..cols {
            let layer_idx = if x < cols / 2 { 4u8 } else { 5u8 };
            indexed_samples.push(TerrainSplatTexel3d {
                indices: [layer_idx, 0, 0, 0],
                weights: [255, 0, 0, 0],
            });
        }
    }
    let indexed_splat =
        TerrainMaterialSplat3d::try_new(cols as u32, rows as u32, indexed_samples).unwrap();
    let indexed_hf =
        Arc::new(Heightfield3dAsset::flat(rows, cols, Vec2::splat(20.0), 0.0).unwrap());
    let mut indexed_terrain = Terrain3d::new(Arc::clone(&indexed_hf));
    indexed_terrain.settings.layers = vec![
        TerrainLayer3d::default(),
        TerrainLayer3d::default(),
        TerrainLayer3d::default(),
        TerrainLayer3d::default(),
        // Layer 4 (left): bright warm yellow-orange
        TerrainLayer3d {
            base_color: Color::rgb(0.95, 0.72, 0.06),
            uv_scale: 0.0,
            ..Default::default()
        },
        // Layer 5 (right): vivid magenta
        TerrainLayer3d {
            base_color: Color::rgb(0.90, 0.08, 0.85),
            uv_scale: 0.0,
            ..Default::default()
        },
    ];
    indexed_terrain.settings.material_splat = Some(indexed_splat);
    indexed_terrain.settings.slope_layer = Some(0);

    let mut same_entity_settings = blended_settings;
    same_entity_settings.splat_channel = None;
    world.spawn((
        indexed_terrain,
        FoliageField3d::new(indexed_hf).with_settings(same_entity_settings),
        GlobalTransform::IDENTITY,
        InheritedVisibility::VISIBLE,
    ));

    let blended_indexed = render_once(&mut capture, &world);
    let left_idx = mean_rgb_region(&blended_indexed, 256, 20, 110, 70, 175);
    let right_idx = mean_rgb_region(&blended_indexed, 256, 146, 236, 70, 175);
    assert!(
        left_idx[1] > right_idx[1] + 10.0 && right_idx[2] > left_idx[2] + 10.0,
        "indexed 6-layer TerrainMaterialSplat3d on same entity must blend layers 4 & 5 into roots: left={left_idx:?}, right={right_idx:?}"
    );
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn persistent_trail_stamping_height_filter_decay_pause_rebase_reflection_and_128_interactors() {
    // Use the dedicated PreVisibility producer registration path (`FoliageFeature3d::register`).
    let mut capture = Capture::with_pre_visibility_foliage(256, 192);
    let mut world = base_world(true);
    let camera = spawn_camera(&mut world, MsaaSamples::Off);
    let hf = Arc::new(Heightfield3dAsset::flat(33, 33, Vec2::splat(36.0), 0.0).unwrap());

    let mut terrain = Terrain3d::new(Arc::clone(&hf));
    // Distinct warm dirt color underneath so crushed grass visibly exposes soil + changed silhouette.
    terrain.settings.layers[0] = TerrainLayer3d {
        base_color: Color::rgb(0.62, 0.34, 0.14),
        uv_scale: 0.0,
        ..Default::default()
    };
    let terrain_entity = world
        .spawn((
            terrain,
            GlobalTransform::IDENTITY,
            InheritedVisibility::VISIBLE,
        ))
        .id();

    let field_settings = FoliageSettings3d {
        spacing: 0.14,
        blade_width: 0.09,
        blade_height_min: 0.55,
        blade_height_max: 0.80,
        min_elevation: -2.0,
        use_world_wind: false,
        wind_strength: 0.0,
        trail_enabled: true,
        trail_extent_m: 32.0,
        trail_recovery_seconds: 2.0,
        ..Default::default()
    };
    let field_entity = world
        .spawn((
            FoliageField3d::new(hf)
                .with_terrain(terrain_entity)
                .with_settings(field_settings),
            GlobalTransform::IDENTITY,
            InheritedVisibility::VISIBLE,
        ))
        .id();

    let eye = Vec3::new(0.0, 4.5, 6.2);
    let focus = Vec3::new(0.0, 0.0, 0.0);
    let render_primary = |cap: &mut Capture, w: &World, cam_eye: Vec3, cam_focus: Vec3| {
        let img = cap.image();
        let v = make_view(img, camera, cam_eye, cam_focus, Color::BLACK);
        cap.draw(w, &[img], &[v]).0.pop().unwrap()
    };

    // Baseline untouched meadow.
    extract_interactors(
        &mut world,
        Duration::from_millis(100),
        Duration::from_millis(100),
    );
    let baseline = render_primary(&mut capture, &world, eye, focus);

    // 1. Elevated bridge/flyer height filter: interactor at y = 4.0 over ground y = 0.0 must NOT crush grass!
    let bridge_car = world
        .spawn((
            WorldInteractor3d {
                shape: InteractorShape3d::Sphere { radius: 1.2 },
                radius_falloff: 0.5,
                bend_strength: 1.0,
                ..Default::default()
            },
            GlobalTransform::from_transform(Transform::from_xyz(0.0, 4.0, 0.0)),
            RenderLayers::DEFAULT,
        ))
        .id();
    extract_interactors(
        &mut world,
        Duration::from_millis(200),
        Duration::from_millis(100),
    );
    let with_bridge = render_primary(&mut capture, &world, eye, focus);
    assert!(
        mean_abs_diff(&baseline, &with_bridge) < 0.25,
        "elevated interactor on bridge (y=4.0) must NOT crush grass underneath (diff={})",
        mean_abs_diff(&baseline, &with_bridge)
    );
    world.despawn(bridge_car);

    // 2. Stamp 128 active interactors (> MAX_WORLD_INTERACTORS=64!) across the meadow, then despawn
    //    all 128 so ONLY the persistent GPU trail ring buffer remains.
    let mut swarm = Vec::with_capacity(128);
    for i in 0..128 {
        let gx = (i % 16) as f32 * 0.55 - 4.1;
        let gz = (i / 16) as f32 * 0.55 - 2.0;
        let e = world
            .spawn((
                WorldInteractor3d {
                    shape: InteractorShape3d::Sphere { radius: 0.45 },
                    radius_falloff: 0.25,
                    bend_strength: 1.0,
                    ..Default::default()
                },
                GlobalTransform::from_transform(Transform::from_xyz(gx, 0.2, gz)),
                RenderLayers::DEFAULT,
            ))
            .id();
        swarm.push(e);
    }
    extract_interactors(
        &mut world,
        Duration::from_millis(300),
        Duration::from_millis(100),
    );
    let _stamped_live = render_primary(&mut capture, &world, eye, focus);

    // Despawn all 128 interactors and advance slightly (50ms) so live vertex interactors = 0.
    for e in swarm {
        world.despawn(e);
    }
    extract_interactors(
        &mut world,
        Duration::from_millis(350),
        Duration::from_millis(50),
    );
    let persistent_after_despawn = render_primary(&mut capture, &world, eye, focus);
    let persistent_diff = mean_abs_diff(&baseline, &persistent_after_despawn);
    assert!(
        persistent_diff > 4.0,
        "128 despawned interactors must leave a strong persistent trail in the ring buffer (diff={persistent_diff})"
    );

    // 3. VirtualTime pause + repeated extract + WorldOriginRebaseEvent stability.
    let paused_mover = world
        .spawn((
            WorldInteractor3d {
                shape: InteractorShape3d::Sphere { radius: 1.4 },
                radius_falloff: 0.4,
                bend_strength: 1.0,
                ..Default::default()
            },
            GlobalTransform::from_transform(Transform::from_xyz(0.0, 0.2, 3.5)),
            RenderLayers::DEFAULT,
        ))
        .id();
    // Paused (delta = 0, same elapsed = 350ms): must NOT decay existing trail or stamp paused mover.
    extract_interactors(&mut world, Duration::from_millis(350), Duration::ZERO);
    let _paused_frame = render_primary(&mut capture, &world, eye, focus);
    world.despawn(paused_mover);
    extract_interactors(&mut world, Duration::from_millis(350), Duration::ZERO);
    let after_pause = render_primary(&mut capture, &world, eye, focus);
    assert!(
        mean_abs_diff(&persistent_after_despawn, &after_pause) < 0.35,
        "paused VirtualTime must neither decay existing trail nor stamp new persistent footprints (diff={})",
        mean_abs_diff(&persistent_after_despawn, &after_pause)
    );

    // Simulate a WorldOriginRebaseEvent shift of +64m on X (entities shift by -64m, offset += 64m).
    let rebase_shift = 64.0_f32;
    world.insert_resource(WorldOriginOffset3d {
        accumulated_offset: [f64::from(rebase_shift), 0.0, 0.0],
        last_delta: Vec3::new(rebase_shift, 0.0, 0.0),
        generation: 1,
    });
    let rebased_xf = GlobalTransform::from_transform(Transform::from_xyz(-rebase_shift, 0.0, 0.0));
    world.entity_mut(terrain_entity).insert(rebased_xf);
    world.entity_mut(field_entity).insert(rebased_xf);
    extract_interactors(&mut world, Duration::from_millis(350), Duration::ZERO);
    let rebased = render_primary(
        &mut capture,
        &world,
        eye - Vec3::X * rebase_shift,
        focus - Vec3::X * rebase_shift,
    );
    let diff_after_vs_rebased = mean_abs_diff(&after_pause, &rebased);
    assert!(
        diff_after_vs_rebased < 1.2,
        "WorldOriginRebaseEvent must keep persistent trail locked to world ground (diff={diff_after_vs_rebased})"
    );
    // Restore origin before reflection + decay checks.
    world.insert_resource(WorldOriginOffset3d::default());
    world
        .entity_mut(terrain_entity)
        .insert(GlobalTransform::IDENTITY);
    world
        .entity_mut(field_entity)
        .insert(GlobalTransform::IDENTITY);

    // 4. PlanarReflectionGuard view + split-screen secondary primary camera isolation.
    let img_refl = capture.image();
    let img_primary = capture.image();
    let img_split = capture.image();
    let refl_cam = world
        .spawn((
            Camera::pbr_3d(),
            PlanarReflectionGuard,
            RenderLayers::DEFAULT,
        ))
        .id();
    let split_cam = spawn_camera(&mut world, MsaaSamples::Off);
    extract_interactors(
        &mut world,
        Duration::from_millis(550),
        Duration::from_millis(200),
    );
    let v_refl = make_view(
        img_refl,
        refl_cam,
        Vec3::new(0.0, 4.5, -6.2),
        focus,
        Color::BLACK,
    );
    world.entity_mut(refl_cam).insert(PbrViewInheritance {
        consumer: v_refl.id,
        camera,
        override_fog: false,
    });
    let v_primary = make_view(img_primary, camera, eye, focus, Color::BLACK);
    let v_split = make_view(
        img_split,
        split_cam,
        Vec3::new(10.0, 4.5, 6.2),
        Vec3::new(10.0, 0.0, 0.0),
        Color::BLACK,
    );
    // Deliberately record reflection BEFORE primary view in the same submission!
    let (multi_frames, _) = capture.draw(
        &world,
        &[img_refl, img_primary, img_split],
        &[v_refl, v_primary, v_split],
    );
    assert_eq!(multi_frames.len(), 3);
    // Primary view must still show clear trail (not wiped by reflection or split-screen camera!).
    let mid_decay_diff = mean_abs_diff(&baseline, &multi_frames[1]);
    assert!(
        mid_decay_diff > 2.0 && mid_decay_diff < persistent_diff + 1.0,
        "primary trail should decay smoothly once per submission without reflection/split-screen interference (mid={mid_decay_diff}, initial={persistent_diff})"
    );

    // 5. Exponential decay exp(-2.995732 * dt / recovery_seconds): advance past 2.5x recovery_seconds
    //    and verify the meadow springs almost completely back to baseline!
    let mut elapsed_ms = 550u64;
    for _ in 0..10 {
        elapsed_ms += 500;
        extract_interactors(
            &mut world,
            Duration::from_millis(elapsed_ms),
            Duration::from_millis(500),
        );
        let _ = render_primary(&mut capture, &world, eye, focus);
    }
    let recovered = render_primary(&mut capture, &world, eye, focus);
    let recovered_diff = mean_abs_diff(&baseline, &recovered);
    assert!(
        recovered_diff < persistent_diff * 0.25,
        "after 5.0s (2.5x recovery_seconds), trail should recover near baseline (recovered_diff={recovered_diff}, initial={persistent_diff})"
    );
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn multi_species_ground_cover_depth_shadow_color_parity_and_visual_capture() {
    // Part A: Depth Prepass & CSM Shadow coverage parity test (1x and 4x MSAA).
    for samples in [MsaaSamples::Off, MsaaSamples::X4] {
        let mut capture = Capture::new(256, 192);
        let mut world = base_world(true);
        let camera = spawn_camera(&mut world, samples);
        world.entity_mut(camera).insert(HdrSettings::linear());
        let hf = Arc::new(Heightfield3dAsset::flat(9, 9, Vec2::new(6.0, 1.4), 0.0).unwrap());

        // Bright magenta unlit backdrop quad directly behind the single-row flower bed.
        let magenta_mat = Arc::new(
            Material3dAsset::new(Material3dDescriptor {
                shading_model: ShadingModel3d::Unlit,
                base_color: Color::rgb(1.0, 0.0, 1.0),
                double_sided: true,
                ..Default::default()
            })
            .unwrap(),
        );
        let wall_mesh = geometry::quad(Vec2::new(14.0, 6.0)).unwrap();
        world.spawn((
            Mesh3d::from_mesh(wall_mesh),
            StandardMaterial::from_asset(magenta_mat),
            NotShadowCaster,
            GlobalTransform::from_transform(Transform::from_xyz(0.0, 2.0, -1.6)),
            InheritedVisibility::VISIBLE,
            RenderLayers::DEFAULT,
        ));

        // White ground slab receiving directional CSM shadows cast by the wildflower strip.
        let floor_mat = Arc::new(
            Material3dAsset::new(Material3dDescriptor {
                base_color: Color::rgb(0.85, 0.85, 0.85),
                roughness: 0.95,
                metallic: 0.0,
                ..Default::default()
            })
            .unwrap(),
        );
        let floor_mesh = geometry::plane(Vec2::new(14.0, 14.0)).unwrap();
        world.spawn((
            Mesh3d::from_mesh(floor_mesh),
            StandardMaterial::from_asset(floor_mat),
            NotShadowCaster,
            GlobalTransform::from_transform(Transform::from_xyz(0.0, -0.02, 0.0)),
            InheritedVisibility::VISIBLE,
            RenderLayers::DEFAULT,
        ));

        // Wildflower-only strip right in front of the magenta wall so gaps between petals/stems
        // MUST reveal the magenta wall behind them (fails if depth prepass writes solid quads!).
        let flower_only = FoliageSpeciesMix3d {
            grass: FoliageSpeciesWeight3d {
                kind: FoliageSpeciesKind3d::Grass,
                weight: 0.0,
                ..FoliageSpeciesMix3d::default_grass()
            },
            wildflower: FoliageSpeciesWeight3d {
                kind: FoliageSpeciesKind3d::Wildflower,
                weight: 1.0,
                height_scale: 1.4,
                width_scale: 2.4,
                accent_color: Color::rgb(1.0, 0.92, 0.12),
            },
            clover: FoliageSpeciesMix3d::default_clover(),
            fern: FoliageSpeciesMix3d::default_fern(),
            reed: FoliageSpeciesMix3d::default_reed(),
        };
        let settings = FoliageSettings3d {
            spacing: 0.42,
            blade_width: 0.16,
            blade_height_min: 1.05,
            blade_height_max: 1.25,
            min_elevation: -1.0,
            cast_shadows: true,
            use_world_wind: false,
            wind_strength: 0.0,
            species_mix: flower_only,
            ..Default::default()
        };
        world.spawn((
            FoliageField3d::new(hf).with_settings(settings),
            GlobalTransform::IDENTITY,
            InheritedVisibility::VISIBLE,
            RenderLayers::DEFAULT,
        ));

        let img = capture.image();
        let v = make_view(
            img,
            camera,
            Vec3::new(0.0, 1.05, 3.0),
            Vec3::new(0.0, 0.95, -1.6),
            Color::rgb(0.05, 0.08, 0.14),
        );
        let (frames, _) = capture.draw(&world, &[img], &[v]);
        let pixels = &frames[0];
        let yellow_blossom = pixels
            .iter()
            .filter(|p| p[0] > 140 && p[1] > 120 && p[2] < 100)
            .count();
        let magenta_through_gaps = pixels
            .iter()
            .filter(|p| p[0] > 180 && p[2] > 180 && p[1] < 80)
            .count();
        // Verify magenta backdrop pixels appear directly inside the horizontal flower-head band
        // (y in 40..130, x in 32..224), proving discarded SDF texels did not occlude depth.
        let mut magenta_in_flower_band = 0usize;
        let mut yellow_in_flower_band = 0usize;
        for y in 40..130 {
            for x in 32..224 {
                let p = pixels[y * 256 + x];
                if p[0] > 180 && p[2] > 180 && p[1] < 80 {
                    magenta_in_flower_band += 1;
                }
                if p[0] > 140 && p[1] > 120 && p[2] < 100 {
                    yellow_in_flower_band += 1;
                }
            }
        }
        assert!(
            yellow_blossom > 500 && yellow_in_flower_band > 400,
            "samples={samples:?}: wildflowers must render crisp yellow petals (total={yellow_blossom}, band={yellow_in_flower_band})"
        );
        assert!(
            magenta_through_gaps > 1_500 && magenta_in_flower_band > 1_000,
            "samples={samples:?}: magenta backdrop must remain visible through wildflower SDF cutouts (total={magenta_through_gaps}, band={magenta_in_flower_band})"
        );
    }

    // Part B: Scenic 5-species clumped meadow + terrain blend + persistent footpath trail visual showcase (4x MSAA).
    let width = 1280u32;
    let height = 720u32;
    let mut capture = Capture::with_pre_visibility_foliage(width, height);
    let mut world = World::new();
    world.init_resource::<VirtualTime>();
    world.init_resource::<WorldInteractorState3d>();
    world.insert_resource(ShadowConfig3d {
        cascade_resolution: 2048,
        ..Default::default()
    });
    world.spawn((
        AmbientLight {
            color: Color::rgb(0.68, 0.80, 1.0),
            intensity: 0.32,
        },
        RenderLayers::ALL,
    ));
    world.spawn((
        DirectionalLight {
            color: Color::rgb(1.0, 0.90, 0.72),
            intensity: 3.4,
            shadows_enabled: true,
        },
        GlobalTransform::from_transform(
            Transform::from_translation(Vec3::new(16.0, 11.5, 9.0))
                .try_looking_at(Vec3::ZERO, Vec3::Y)
                .unwrap(),
        ),
        RenderLayers::ALL,
    ));
    let camera = spawn_camera(&mut world, MsaaSamples::X4);

    let cols = 65usize;
    let rows = 65usize;
    let mut terrain_splats = Vec::with_capacity(cols * rows);
    for z in 0..rows {
        for x in 0..cols {
            let nx = x as f32 / (cols - 1) as f32 * 2.0 - 1.0;
            let nz = z as f32 / (rows - 1) as f32 * 2.0 - 1.0;
            // Winding dirt/moss transition across the meadow
            let path = (nx - 0.22 * (nz * 2.4).sin()).abs();
            let soil = (1.0 - ((path - 0.06) / 0.24).clamp(0.0, 1.0)) * 0.85;
            let damp = ((nz + 0.5).clamp(0.0, 1.0)) * 0.55;
            let w0 = ((1.0 - soil) * (1.0 - damp) * 255.0) as u8;
            let w1 = (soil * 255.0) as u8;
            let w2 = ((1.0 - soil) * damp * 255.0) as u8;
            terrain_splats.push([w0, w1, w2, 0]);
        }
    }
    let hf = Arc::new(
        Heightfield3dAsset::from_fn(rows, cols, Vec2::splat(40.0), 2.2, |x, z| {
            0.35 * (x * 0.14).sin() * (z * 0.12).cos() + 0.18 * ((x + z) * 0.09).cos()
        })
        .unwrap()
        .with_splat_weights(terrain_splats)
        .unwrap(),
    );

    let mut terrain = Terrain3d::new(Arc::clone(&hf));
    terrain.settings.layers[0] = TerrainLayer3d {
        base_color: Color::rgb(0.11, 0.22, 0.06), // Lush meadow loam
        uv_scale: 0.0,
        ..Default::default()
    };
    terrain.settings.layers[1] = TerrainLayer3d {
        base_color: Color::rgb(0.36, 0.24, 0.12), // Warm sunlit dirt path
        uv_scale: 0.0,
        ..Default::default()
    };
    terrain.settings.layers[2] = TerrainLayer3d {
        base_color: Color::rgb(0.08, 0.18, 0.09), // Damp moss soil
        uv_scale: 0.0,
        ..Default::default()
    };
    let terrain_entity = world
        .spawn((
            terrain,
            GlobalTransform::IDENTITY,
            InheritedVisibility::VISIBLE,
        ))
        .id();

    let mixed_species = FoliageSpeciesMix3d {
        grass: FoliageSpeciesWeight3d {
            kind: FoliageSpeciesKind3d::Grass,
            weight: 0.52,
            height_scale: 1.0,
            width_scale: 1.0,
            accent_color: Color::WHITE,
        },
        wildflower: FoliageSpeciesWeight3d {
            kind: FoliageSpeciesKind3d::Wildflower,
            weight: 0.16,
            height_scale: 1.05,
            width_scale: 1.85,
            accent_color: Color::rgb(1.0, 0.76, 0.10),
        },
        clover: FoliageSpeciesWeight3d {
            kind: FoliageSpeciesKind3d::Clover,
            weight: 0.12,
            height_scale: 0.55,
            width_scale: 1.95,
            accent_color: Color::rgb(0.16, 0.48, 0.14),
        },
        fern: FoliageSpeciesWeight3d {
            kind: FoliageSpeciesKind3d::Fern,
            weight: 0.11,
            height_scale: 1.25,
            width_scale: 2.25,
            accent_color: Color::rgb(0.10, 0.38, 0.09),
        },
        reed: FoliageSpeciesWeight3d {
            kind: FoliageSpeciesKind3d::Reed,
            weight: 0.09,
            height_scale: 1.65,
            width_scale: 0.95,
            accent_color: Color::rgb(0.56, 0.34, 0.16),
        },
    };
    let meadow_settings = FoliageSettings3d {
        max_blades: 262_144,
        view_distance: 45.0,
        lod_distance: 22.0,
        spacing: 0.14,
        blade_width: 0.075,
        blade_height_min: 0.34,
        blade_height_max: 0.72,
        min_elevation: -5.0,
        cast_shadows: true,
        shadow_max_cascade: 1,
        use_world_wind: false,
        wind_strength: 0.24,
        clump_scale: 2.4,
        clump_strength: 0.72,
        clump_lean_coherence: 0.68,
        terrain_root_blend: 0.85,
        terrain_normal_blend: 0.48,
        trail_enabled: true,
        trail_extent_m: 36.0,
        trail_recovery_seconds: 8.0,
        species_mix: mixed_species,
        ..Default::default()
    };
    world.spawn((
        FoliageField3d::new(Arc::clone(&hf))
            .with_terrain(terrain_entity)
            .with_settings(meadow_settings),
        GlobalTransform::IDENTITY,
        InheritedVisibility::VISIBLE,
    ));

    // Stamp a smooth curved walking trail through the foreground grass so the indentation is clearly visible.
    let walker = world
        .spawn((
            WorldInteractor3d {
                shape: InteractorShape3d::Sphere { radius: 0.55 },
                radius_falloff: 0.35,
                bend_strength: 1.0,
                ..Default::default()
            },
            GlobalTransform::IDENTITY,
            RenderLayers::DEFAULT,
        ))
        .id();

    let eye = Vec3::new(0.0, 2.35, 7.6);
    let focus = Vec3::new(0.0, 0.55, -2.5);
    let sky_clear = Color::rgb(0.42, 0.66, 0.92);
    let mut elapsed_ms = 0u64;
    for step in 0..16 {
        let u = step as f32 / 15.0;
        let z = 4.2 - u * 7.2;
        let x = -0.9 + 1.45 * (u * std::f32::consts::PI).sin();
        let y = hf.sample_height(x, z).unwrap_or(0.0) + 0.15;
        world
            .entity_mut(walker)
            .insert(GlobalTransform::from_transform(Transform::from_xyz(
                x, y, z,
            )));
        elapsed_ms += 60;
        extract_interactors(
            &mut world,
            Duration::from_millis(elapsed_ms),
            Duration::from_millis(60),
        );
        let img = capture.image();
        let v = make_view(img, camera, eye, focus, sky_clear);
        let _ = capture.draw(&world, &[img], &[v]);
    }
    // Despawn walker so final frame shows the clean persistent trampled trail through the meadow!
    world.despawn(walker);
    elapsed_ms += 60;
    extract_interactors(
        &mut world,
        Duration::from_millis(elapsed_ms),
        Duration::from_millis(60),
    );
    let final_img = capture.image();
    let final_view = make_view(final_img, camera, eye, focus, sky_clear);
    let (final_frames, _) = capture.draw(&world, &[final_img], &[final_view]);
    let pixels = &final_frames[0];

    if let Ok(path) = std::env::var("NARA_FOLIAGE_CRAFT_SNAPSHOT") {
        let out = Path::new(&path);
        if let Some(parent) = out.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        let rgba: Vec<u8> = pixels.iter().flat_map(|p| *p).collect();
        write_rgba8_png(out, width, height, &rgba).unwrap();
    }

    let yellow_flowers = pixels
        .iter()
        .filter(|p| p[0] > 170 && p[1] > 140 && p[0] > p[2].saturating_add(35))
        .count();
    let green_foliage = pixels
        .iter()
        .filter(|p| p[1] > p[0].saturating_add(8) && p[1] > p[2].saturating_add(14))
        .count();
    assert!(
        green_foliage > 120_000,
        "5-species meadow should richly cover the foreground ({green_foliage} green px)"
    );
    assert!(
        yellow_flowers > 5_000,
        "wildflowers should stand out across the clumped meadow ({yellow_flowers} blossom px)"
    );
}
