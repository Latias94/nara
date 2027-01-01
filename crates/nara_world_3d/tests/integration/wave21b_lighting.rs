use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering::Relaxed},
};

use nara_render_3d::{
    FeatureDescriptor, FeatureFlags, FeatureHook, FeatureTextureRead, RenderFeature3d,
    RenderFeature3dPrepare, RenderFeature3dShadowCasterView, RenderFeature3dStage, ViewBlackboard,
    WorldFieldShared, WorldHydrologyFieldMetadata,
};
use nara_render_core::gpu::WgpuRenderError;
use nara_render_data_3d::NotShadowReceiver;
use nara_scene::EnvironmentHistory3d;
use nara_world_3d::{River3d, RiverControlPoint3d, WaterPhase3d};

use super::*;

fn assert_steady(work: WgpuNativeWorkStats) {
    assert_eq!(
        (
            work.created_buffer_calls,
            work.created_texture_calls,
            work.created_geometry_bind_group_calls,
            work.created_post_process_bind_group_calls,
            work.created_pipeline_calls
        ),
        (0, 0, 0, 0, 0),
        "{work:?}",
    );
}

struct HydrologyObserver(Arc<Mutex<Option<u64>>>);

impl RenderFeature3d for HydrologyObserver {
    fn descriptor(&self) -> FeatureDescriptor {
        FeatureDescriptor {
            // Keep the renderer's shared inputs active in the dry baseline as well.
            flags: FeatureFlags::SCENE_COLOR
                | FeatureFlags::OPAQUE_DEPTH
                | FeatureFlags::SCENE_LIGHTING
                | FeatureFlags::SHADOW_CASCADES,
            shared_reads: &[FeatureTextureRead {
                key: WorldFieldShared::HYDROLOGY,
                hook: FeatureHook::Prepare,
                optional: true,
            }],
            ..FeatureDescriptor::new(RenderFeature3dStage::BeforeTransparent)
        }
    }

    fn prepare(
        &mut self,
        _: &mut RenderFeature3dPrepare<'_, '_>,
        board: &mut ViewBlackboard<'_, '_>,
    ) -> Result<(), WgpuRenderError> {
        let field = board.submission_field(WorldFieldShared::HYDROLOGY)?;
        *self.0.lock().unwrap() = field.map(|field| field.generation);
        let Some(field) = field else {
            return Ok(());
        };
        assert_eq!(
            field.texture.target.format,
            wgpu::TextureFormat::Rgba16Float
        );
        assert_eq!(
            field.texture.target.view.texture().depth_or_array_layers(),
            1
        );
        assert_eq!(field.dirty_tiles, &[0]);
        let bounds = board.get::<WorldHydrologyFieldMetadata>().unwrap().bounds;
        assert!(bounds.extent_xz.into_iter().all(|span| span > 0.0));
        Ok(())
    }
}

#[test]
#[ignore = "requires a native Vulkan adapter"]
fn river_summer_caustics_and_winter_banks_reuse_gpu_resources() {
    let mut world = World::new();
    let camera = world.spawn(Camera::pbr_3d()).id();
    let pose = Transform::from_xyz(8.0, 19.0, 16.0)
        .try_looking_at(Vec3::ZERO, Vec3::Y)
        .unwrap();
    world.spawn((
        DirectionalLight {
            color: Color::rgb(1.0, 0.94, 0.8),
            intensity: 2.4,
            shadows_enabled: false,
        },
        GlobalTransform::from_transform(
            Transform::from_looking_to(Vec3::ZERO, Vec3::new(0.28, -1.0, -0.25), Vec3::Z).unwrap(),
        ),
    ));
    world.spawn((AmbientLight {
        color: Color::rgb(0.7, 0.82, 1.0),
        intensity: 0.65,
    },));
    world.spawn((
        Mesh3d::from_mesh(geometry::plane(Vec2::splat(75.0)).unwrap()),
        GlobalTransform::from_transform(Transform::from_xyz(0.0, -0.54, 0.0)),
        StandardMaterial::unlit(Color::rgb(0.25, 0.24, 0.14)),
        NotShadowCaster,
    ));
    let make_point = |position, half_width, rapids| RiverControlPoint3d {
        position,
        half_width,
        bed_depth: 0.65,
        flow_speed: 1.45,
        rapids,
        tint: Color::rgb(0.025, 0.28, 0.25),
        clarity: 0.96,
        shoreline_ice_bias: 1.0,
    };
    let river = world
        .spawn(River3d {
            points: vec![
                make_point(Vec3::new(-6.0, 0.0, -13.0), 2.6, 0.4),
                make_point(Vec3::new(0.0, 0.0, -6.0), 2.8, 0.8),
                make_point(Vec3::new(-1.0, 0.0, 1.0), 2.6, 1.0),
                make_point(Vec3::new(5.0, 0.0, 8.0), 3.0, 0.55),
                make_point(Vec3::new(5.5, 0.0, 15.0), 3.0, 0.5),
            ],
            ..Default::default()
        })
        .id();
    for (x, z, size) in [
        (-3.8, -6.0, 0.7),
        (3.8, -4.1, 0.65),
        (-4.0, -0.5, 0.58),
        (5.1, 4.0, 0.9),
        (0.9, 7.5, 0.75),
        (9.0, 10.0, 0.8),
    ] {
        unlit_box(
            &mut world,
            Vec3::new(x, -0.20, z),
            Vec3::new(size, size * 0.65, size * 0.8),
            Color::rgb(0.30, 0.32, 0.29),
        );
    }
    world.insert_resource(WaterPhase3d {
        flow: 0.25,
        ripple: 0.4,
    });
    let generation = Arc::new(Mutex::new(None));
    let mut renderer = Offscreen::with_features(704, 600, |pass| {
        pass.register_feature(HydrologyObserver(generation.clone()));
    })
    .without_post_processing();
    let projection = CameraProjection::Orthographic {
        zoom: 1.0,
        height: 26.0,
        near: 0.1,
        far: 90.0,
    };
    let (_, first_work) = renderer.render(&world, camera, pose, projection);
    for _ in 0..4 {
        renderer.render(&world, camera, pose, projection);
    }
    let steady_generation = generation.lock().unwrap().unwrap();
    let (summer, summer_work) = renderer.render(&world, camera, pose, projection);
    assert_steady(summer_work);
    const HYDROLOGY_UPLOAD_BYTES: u64 = 256 * 256 * 16;
    assert!(first_work.total_uploaded_bytes >= HYDROLOGY_UPLOAD_BYTES);
    assert!(
        summer_work.total_uploaded_bytes < HYDROLOGY_UPLOAD_BYTES,
        "{summer_work:?}"
    );
    assert_eq!(*generation.lock().unwrap(), Some(steady_generation));
    world.resource_mut::<WaterPhase3d>().ripple += 0.7;
    let (advanced, advanced_work) = renderer.render(&world, camera, pose, projection);
    assert_eq!(*generation.lock().unwrap(), Some(steady_generation));
    assert_eq!(
        summer_work.total_uploaded_bytes,
        advanced_work.total_uploaded_bytes
    );
    let moving = summer
        .iter()
        .zip(&advanced)
        .filter(|(a, b)| a[1].abs_diff(b[1]) > 12)
        .count();
    assert!(
        moving > 120,
        "animated caustics and flow: {moving} changed pixels"
    );
    world.resource_mut::<WaterPhase3d>().ripple -= 0.7;
    world.insert_resource(EnvironmentHistory3d::new(super::super::hydrology::winter()));
    for _ in 0..4 {
        renderer.render(&world, camera, pose, projection);
    }
    let (winter, winter_work) = renderer.render(&world, camera, pose, projection);
    assert_steady(winter_work);
    assert!(generation.lock().unwrap().unwrap() > steady_generation);
    assert_eq!(
        summer_work.total_uploaded_bytes,
        winter_work.total_uploaded_bytes
    );
    let frost = summer
        .iter()
        .zip(&winter)
        .filter(|(a, b)| b[2].saturating_sub(a[2]) > 20)
        .count();
    assert!(frost > 400, "frosted coverage: {frost} pixels");
    renderer.capture("river_summer", &summer);
    renderer.capture("river_winter_freeze", &winter);

    world.despawn(river);
    for _ in 0..5 {
        renderer.render(&world, camera, pose, projection);
    }
    let (_, baseline) = renderer.render(&world, camera, pose, projection);
    assert_eq!(*generation.lock().unwrap(), None);
    world.spawn((flat_water(), GlobalTransform::IDENTITY));
    for _ in 0..5 {
        renderer.render(&world, camera, pose, projection);
    }
    let (_, stock_work) = renderer.render(&world, camera, pose, projection);
    let baseline = baseline.total_bind_group_calls();
    let water_groups =
        [summer_work, winter_work, stock_work].map(|work| work.total_bind_group_calls());
    assert!(
        water_groups.into_iter().all(|count| count <= baseline),
        "bind groups without water: {baseline}; summer river, winter river, stock water: {water_groups:?}"
    );
    drop(renderer);
    prepare_visible_river_after_clearing_extracted_device_state();
}

#[test]
#[ignore = "requires a native Vulkan adapter"]
fn gerstner_water_with_zero_wave_amplitude_animates_caustics() {
    let mut world = World::new();
    let camera = world.spawn(Camera::pbr_3d()).id();
    world.spawn((
        DirectionalLight {
            intensity: 3.0,
            ..Default::default()
        },
        GlobalTransform::from_transform(
            Transform::from_looking_to(Vec3::ZERO, Vec3::new(0.1, -1.0, 0.2), Vec3::Z).unwrap(),
        ),
    ));
    world.spawn((
        Mesh3d::from_mesh(geometry::plane(Vec2::splat(12.0)).unwrap()),
        GlobalTransform::from_transform(Transform::from_xyz(0.0, -0.65, 0.0)),
        StandardMaterial::unlit(Color::rgb(0.22, 0.19, 0.14)),
        NotShadowCaster,
    ));
    world.spawn((
        Water3d {
            refraction_strength: 0.0,
            ..flat_water()
        },
        GlobalTransform::IDENTITY,
    ));
    world.insert_resource(WaterPhase3d::default());
    let mut renderer = Offscreen::new(128, 128).without_post_processing();
    let projection = CameraProjection::Orthographic {
        zoom: 1.0,
        height: 8.0,
        near: 0.1,
        far: 30.0,
    };
    let (first, _) = renderer.render(&world, camera, overhead_camera(), projection);
    world.resource_mut::<WaterPhase3d>().advance(1.0, 1.0, 1.7);
    let (second, _) = renderer.render(&world, camera, overhead_camera(), projection);
    let animated = first
        .iter()
        .zip(&second)
        .filter(|(a, b)| a[1].abs_diff(b[1]) > 12)
        .count();
    assert!(
        animated > 300,
        "phase moved {animated} caustic pixels on the flat bottom"
    );
}

struct LanternBlocker {
    enabled: Arc<AtomicBool>,
    pipeline: Option<wgpu::RenderPipeline>,
    tiles: Vec<wgpu::BindGroup>,
}

impl RenderFeature3d for LanternBlocker {
    fn descriptor(&self) -> FeatureDescriptor {
        FeatureDescriptor {
            flags: FeatureFlags::CAST_LOCAL_SHADOWS,
            ..FeatureDescriptor::new(RenderFeature3dStage::AfterOpaque)
        }
    }

    fn is_active_for_view(&self, _: &ExtractedView) -> bool {
        self.enabled.load(Relaxed)
    }

    fn prepare_local_shadow(
        &mut self,
        tile: &RenderFeature3dShadowCasterView<'_, true>,
        gpu: &mut RenderFeature3dPrepare<'_, '_>,
        _: &mut ViewBlackboard<'_, '_>,
    ) -> Result<(), WgpuRenderError> {
        if tile.tile_index() == 0 {
            self.tiles.clear();
        }
        let pipeline = self.pipeline.get_or_insert_with(|| {
            let shader = gpu.device().create_shader_module(wgpu::ShaderModuleDescriptor {
                label: Some("Lantern blocker"),
                source: wgpu::ShaderSource::Wgsl(r"
                    @group(0) @binding(0) var<uniform> clip: mat4x4f;
                    @vertex fn vs(@builtin(vertex_index) index: u32) -> @builtin(position) vec4f {
                        let corners = array(vec2f(-1.0, -1.0), vec2f(1.0, -1.0), vec2f(-1.0, 1.0), vec2f(1.0, 1.0));
                        let corner = corners[index];
                        return clip * vec4f(corner.x * 0.9 + 1.4, 1.7, corner.y * 1.15 - 0.3, 1.0);
                    }
                ".into()),
            });
            gpu.device().create_render_pipeline(&wgpu::RenderPipelineDescriptor {
                label: Some("Lantern blocker"), layout: None,
                vertex: wgpu::VertexState { module: &shader, entry_point: Some("vs"), compilation_options: Default::default(), buffers: &[] },
                primitive: wgpu::PrimitiveState { topology: wgpu::PrimitiveTopology::TriangleStrip, ..Default::default() },
                depth_stencil: Some(wgpu::DepthStencilState { format: tile.camera.depth_format,
                    depth_write_enabled: Some(true), depth_compare: Some(wgpu::CompareFunction::Greater), stencil: Default::default(), bias: Default::default() }),
                multisample: Default::default(), fragment: None, multiview_mask: None, cache: None,
            })
        });
        let clip = tile.clip_from_origin(Vec3::ZERO).to_cols_array();
        let buffer = gpu.upload_buffer(
            "lantern blocker clip",
            wgpu::BufferUsages::UNIFORM,
            bytemuck::cast_slice(&clip),
        )?;
        self.tiles.push(nara_render_core::gpu::bind_group(
            gpu.device(),
            "lantern blocker",
            &pipeline.get_bind_group_layout(0),
            &[nara_render_core::gpu::binding(
                0,
                buffer.as_entire_binding(),
            )],
        ));
        Ok(())
    }

    fn local_shadow(
        &mut self,
        tile: &RenderFeature3dShadowCasterView<'_, true>,
        pass: &mut wgpu::RenderPass<'_>,
        _: &mut ViewBlackboard<'_, '_>,
    ) -> Result<(), WgpuRenderError> {
        assert_eq!(tile.tile_viewport().physical_width, tile.resolution);
        pass.set_pipeline(self.pipeline.as_ref().unwrap());
        pass.set_bind_group(0, &self.tiles[tile.tile_index()], &[]);
        pass.draw(0..4, 0..1);
        Ok(())
    }
}

#[test]
#[ignore = "requires a native Vulkan adapter"]
fn foliage_receives_warm_point_light_and_feature_atlas_shadow() {
    let mut world = World::new();
    world.insert_resource(ShadowConfig3d {
        local_shadow_budget: 1,
        local_shadow_resolution: 512,
        ..Default::default()
    });
    let camera = world.spawn(Camera::pbr_3d()).id();
    let pose = Transform::from_xyz(3.2, 7.5, 9.0)
        .try_looking_at(Vec3::ZERO, Vec3::Y)
        .unwrap();
    world.spawn((AmbientLight {
        color: Color::rgb(0.27, 0.40, 0.66),
        intensity: 0.20,
    },));
    let mut grass = FoliageField3d::new(
        Heightfield3dAsset::flat(8, 8, Vec2::new(16.0, 12.0), 0.05)
            .unwrap()
            .into(),
    );
    grass.settings.min_elevation = 0.0;
    grass.settings.spacing = 0.12;
    grass.settings.blade_width = 0.09;
    grass.settings.blade_height_min = 0.25;
    grass.settings.blade_height_max = 0.62;
    grass.settings.wind_strength = 0.0;
    world.spawn((
        grass,
        GlobalTransform::IDENTITY,
        InheritedVisibility::VISIBLE,
    ));
    world.spawn((
        Mesh3d::from_mesh(geometry::plane(Vec2::splat(32.0)).unwrap()),
        GlobalTransform::IDENTITY,
        StandardMaterial::unlit(Color::rgb(0.018, 0.027, 0.016)),
        NotShadowCaster,
        NotShadowReceiver,
    ));
    let enabled = Arc::new(AtomicBool::new(false));
    let mut renderer = Offscreen::with_features(704, 512, |pass| {
        pass.register_feature(LanternBlocker {
            enabled: enabled.clone(),
            pipeline: None,
            tiles: Vec::new(),
        })
    })
    .without_post_processing();
    let projection = CameraProjection::Orthographic {
        zoom: 1.0,
        height: 9.5,
        near: 0.1,
        far: 45.0,
    };
    let (ambient, _) = renderer.render(&world, camera, pose, projection);
    world.spawn((
        PointLight {
            color: Color::rgb(1.0, 0.39, 0.10),
            intensity: 48.0,
            range: 9.0,
            shadows_enabled: false,
        },
        GlobalTransform::from_transform(Transform::from_xyz(-3.0, 2.6, -0.4)),
    ));
    let (warm, _) = renderer.render(&world, camera, pose, projection);
    assert!(
        brightest_increase(&ambient, &warm, 0) > 28,
        "point light failed to warm the grass"
    );
    let spot = Transform::from_looking_to(
        Vec3::new(1.4, 4.5, -1.0),
        Vec3::new(0.0, -1.0, 0.24),
        Vec3::Z,
    )
    .unwrap();
    world.spawn((
        SpotLight {
            color: Color::rgb(1.0, 0.74, 0.37),
            intensity: 125.0,
            range: 12.0,
            inner_angle: 0.35,
            outer_angle: 0.62,
            shadows_enabled: true,
        },
        GlobalTransform::from_transform(spot),
    ));
    let (open, _) = renderer.render(&world, camera, pose, projection);
    enabled.store(true, Relaxed);
    let (shadow, _) = renderer.render(&world, camera, pose, projection);
    let occluded = open
        .iter()
        .zip(&shadow)
        .filter(|(a, b)| a[0].saturating_sub(b[0]) > 28)
        .count();
    assert!(
        occluded > 250,
        "feature shadow removed light from {occluded} grass pixels"
    );
    renderer.capture("foliage_local_lighting", &shadow);
}

#[test]
#[ignore = "requires a native Vulkan adapter"]
fn terrain_receives_local_lights_and_casts_local_shadows() {
    let mut world = World::new();
    world.insert_resource(ShadowConfig3d {
        local_shadow_budget: 2,
        local_shadow_resolution: 512,
        ..Default::default()
    });
    let camera = world.spawn(Camera::pbr_3d()).id();
    let pose = Transform::from_xyz(0.0, 12.5, 11.5)
        .try_looking_at(Vec3::new(0.0, 0.5, 0.0), Vec3::Y)
        .unwrap();
    world.spawn((AmbientLight {
        color: Color::rgb(0.24, 0.30, 0.45),
        intensity: 0.16,
    },));

    let cols = 65usize;
    let rows = 65usize;
    let mut flat_heights = vec![0.0f32; cols * rows];
    let flat_field = Heightfield3dAsset::new(
        cols,
        rows,
        Vec2::new(20.0, 20.0),
        1.0,
        flat_heights.clone().into(),
    )
    .unwrap();
    for z in 0..rows {
        for x in 0..cols {
            let wx = (x as f32 / (cols - 1) as f32 - 0.5) * 20.0;
            let wz = (z as f32 / (rows - 1) as f32 - 0.5) * 20.0;
            // Smooth central ridge blocking a low-angle spotlight shining from +X toward -X.
            let ridge = (1.0 - ((wx - 1.2).abs() / 1.4).clamp(0.0, 1.0)).powi(2)
                * (1.0 - (wz.abs() / 4.2).clamp(0.0, 1.0));
            flat_heights[z * cols + x] = ridge * 2.6;
        }
    }
    let ridge_field =
        Heightfield3dAsset::new(cols, rows, Vec2::new(20.0, 20.0), 1.0, flat_heights.into())
            .unwrap();
    let mut terrain = Terrain3d::new(Arc::new(flat_field));
    terrain.settings.layers[0] = TerrainLayer3d {
        base_color: Color::rgb(0.62, 0.62, 0.60),
        roughness: 0.88,
        ..Default::default()
    };
    let terrain_entity = world
        .spawn((
            terrain.clone(),
            GlobalTransform::IDENTITY,
            InheritedVisibility::VISIBLE,
        ))
        .id();

    let mut renderer = Offscreen::new(640, 480).without_post_processing();
    let projection = CameraProjection::Orthographic {
        zoom: 1.0,
        height: 15.0,
        near: 0.1,
        far: 60.0,
    };
    let (ambient, _) = renderer.render(&world, camera, pose, projection);

    // Warm lantern point light on the left half of the terrain.
    world.spawn((
        PointLight {
            color: Color::rgb(1.0, 0.48, 0.14),
            intensity: 56.0,
            range: 9.0,
            shadows_enabled: false,
        },
        GlobalTransform::from_transform(Transform::from_xyz(-4.5, 2.2, 1.2)),
    ));
    let (warm, _) = renderer.render(&world, camera, pose, projection);
    assert!(
        brightest_increase(&ambient, &warm, 0) > 30,
        "point light failed to illuminate TerrainFeature3d"
    );

    // Cool spotlight shining from +X across x=1.2 toward the flat receiving plain on x < 0.
    let spot_pose = Transform::from_looking_to(
        Vec3::new(6.2, 2.8, 0.0),
        Vec3::new(-1.0, -0.34, 0.0).normalize(),
        Vec3::Y,
    )
    .unwrap();
    world.spawn((
        SpotLight {
            color: Color::rgb(0.32, 0.78, 1.0),
            intensity: 240.0,
            range: 18.0,
            inner_angle: 0.32,
            outer_angle: 0.68,
            shadows_enabled: true,
        },
        GlobalTransform::from_transform(spot_pose),
    ));
    let (unoccluded, _) = renderer.render(&world, camera, pose, projection);

    // Raise the terrain ridge and confirm TerrainFeature3d casts a crisp local shadow behind it.
    world
        .get_mut::<Terrain3d>(terrain_entity)
        .unwrap()
        .heightfield = Arc::new(ridge_field);
    for _ in 0..4 {
        renderer.render(&world, camera, pose, projection);
    }
    let (shadowed, steady_work) = renderer.render(&world, camera, pose, projection);
    assert_steady(steady_work);
    let occluded = unoccluded
        .iter()
        .zip(&shadowed)
        .filter(|(open, dark)| open[2].saturating_sub(dark[2]) > 24)
        .count();
    assert!(
        occluded > 600,
        "terrain ridge failed to cast a local shadow: only {occluded} pixels darkened"
    );
    renderer.capture("terrain_local_lighting", &shadowed);
}

fn prepare_visible_river_after_clearing_extracted_device_state() {
    struct ResetWater(nara_world_3d::WaterFeature3d, Arc<AtomicBool>);
    impl RenderFeature3d for ResetWater {
        fn descriptor(&self) -> FeatureDescriptor {
            self.0.descriptor()
        }
        fn extract(&mut self, world: &World, frames: &[&nara_render_core::RenderFramePacket]) {
            self.0.extract(world, frames);
            self.0.clear_caches();
        }
        fn is_active_for_view(&self, view: &ExtractedView) -> bool {
            self.0.is_active_for_view(view)
        }
        fn prepare(
            &mut self,
            gpu: &mut RenderFeature3dPrepare<'_, '_>,
            board: &mut ViewBlackboard<'_, '_>,
        ) -> Result<(), WgpuRenderError> {
            self.0.prepare(gpu, board)?;
            self.1.store(true, Relaxed);
            Ok(())
        }
    }
    let mut world = World::new();
    let camera = world.spawn(Camera::pbr_3d()).id();
    world.spawn(River3d::default());
    let prepared = Arc::new(AtomicBool::new(false));
    let mut renderer = Offscreen::with_features(64, 64, |pass| {
        pass.register_feature(ResetWater(Default::default(), prepared.clone()));
    })
    .without_post_processing();
    renderer.render(
        &world,
        camera,
        overhead_camera(),
        CameraProjection::Orthographic {
            zoom: 1.,
            height: 24.,
            near: 0.1,
            far: 100.,
        },
    );
    assert!(prepared.load(Relaxed));
}
