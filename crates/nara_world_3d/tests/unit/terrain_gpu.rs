use std::{
    any::Any,
    sync::{Arc, Mutex},
};

use nara_asset::model::MeshTopology;
use nara_core::{Aabb3d, Color, Mat4, Vec2, Vec3};
use nara_ecs::World;
use nara_pbr_shader::{PsoAlphaMode, PsoManifest, PsoManifestEntry, PsoPassMask};
use nara_render_3d::{
    AmbientLight, Camera, CameraProjection, DirectionalLight, Gpu3dPass, MaterialLayoutTier,
    MsaaSamples, PsoPrewarmTarget, RenderFeature3d, RenderFeature3dPrepare,
    RenderFeature3dShadowCasterView, ShadowConfig3d,
};
use nara_render_core::{
    Extent2d, ExtractedView, ExtractedViews, RenderFramePacket, RenderFrameSourceGeneration,
    RenderImage2d, RenderImagePacket, RenderTarget, RenderViewId, ViewLoadOp, ViewportRect,
    build_image_render_frame_packet,
    gpu::{GpuContext, RenderInput, Renderer, WgpuRenderError, readback_rgba8},
};
use nara_scene::spatial::{GlobalTransform, Transform};

use crate::Heightfield3dAsset;

use super::{Terrain3d, TerrainFeature3d, TerrainUniform};

#[test]
fn rejected_runtime_splat_falls_back_until_the_grid_is_repaired() {
    use nara_core::{Mat4, ViewMapping3d};
    use nara_render_data_3d::{TerrainMaterialSplat3d, TerrainSplatTexel3d};

    let mut terrain = Terrain3d::new(Heightfield3dAsset::flat(3, 3, Vec2::ONE, 1.0).unwrap());
    terrain.settings.material_splat = Some(
        TerrainMaterialSplat3d::try_new(
            1,
            1,
            [TerrainSplatTexel3d {
                indices: [15, 0, 0, 0],
                weights: [255, 0, 0, 0],
            }],
        )
        .unwrap(),
    );
    let mut world = World::new();
    let entity = world.spawn(terrain).id();
    let mut feature = TerrainFeature3d::default();
    let camera = world.spawn_empty().id();
    let frame = crate::gpu::test_frame(
        &world,
        [(camera, ViewMapping3d::new(Mat4::IDENTITY).unwrap())],
    );
    world
        .entity_mut(entity)
        .insert(nara_scene::spatial::InheritedVisibility::VISIBLE);
    let capture = |feature: &mut TerrainFeature3d, world: &World| {
        feature.capture_terrain(world, &[&frame]);
        feature.extraction.surfaces[0]
            .component
            .settings
            .material_splat
            .is_some()
    };
    assert!(!capture(&mut feature, &world));
    assert!(!capture(&mut feature, &world));
    assert_eq!(feature.warned_splats.len(), 1);

    world
        .get_mut::<Terrain3d>(entity)
        .unwrap()
        .settings
        .layers
        .resize(16, Default::default());
    assert!(capture(&mut feature, &world));
    assert!(feature.warned_splats.is_empty());
    world.increment_change_tick();
    let snapshot = feature.extraction.surfaces[0].component.clone();
    for _ in 0..12 {
        assert!(capture(&mut feature, &world));
        assert!(std::sync::Arc::ptr_eq(
            &snapshot,
            &feature.extraction.surfaces[0].component
        ));
    }
    world
        .get_mut::<Terrain3d>(entity)
        .unwrap()
        .settings
        .material_splat
        .as_mut()
        .unwrap()
        .texels
        .0[0] = 0;
    assert!(capture(&mut feature, &world));
    assert!(!std::sync::Arc::ptr_eq(
        &snapshot,
        &feature.extraction.surfaces[0].component
    ));
}

fn terrain_probe_source() -> String {
    format!(
        "{}\n{}",
        super::TERRAIN_3D(),
        r#"
@group(0) @binding(9) var<storage, read_write> result: array<vec4f, 9>;
@compute @workgroup_size(1) fn test_blend() {
    let weights = array<f32, 16>(0.05, 0.2, 0.1, 0.0, 0.25, 0.2, 0.15, 0.05,
        0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0);
    let selected = top_layers(weights, 16u);
    let heights = vec4f(0.1, 0.95, 0.5, 0.4);
    result[0] = vec4f(selected.indices);
    result[1] = selected.weights;
    result[2] = height_weights(selected.weights, heights, 8.0);
    result[3] = height_weights(vec4f(0.5, 0.0, 0.5, 0.0), vec4f(0.0, 1.0, 0.0, 1.0), 32.0);
    result[4] = top_layers(array<f32, 16>(), 16u).weights;
    let split = vec4f(2.0, 6.0, 10.0, 0.5);
    let w = far_weight(split, 9.0);
    result[5] = vec4f(w, sun_visibility(0.625, w, 0.25) * 0.5 * 0.25,
        far_weight(vec4f(split.xyz, 0.0), 9.9), far_weight(vec4f(split.xyz, 0.0), 10.0));
    let east = vec3f(1.0, 0.0, 0.0);
    result[6] = vec4f(far_visibility(vec3f(0.0), east), far_visibility(vec3f(0.0), -east),
        far_visibility(vec3f(0.0), vec3f(0.0, 1.0, 0.0)), far_visibility(vec3f(3.5, 0.0, 0.0), east));
    // The shared border keeps its XZ coordinates and interpolates on this lattice.
    result[7] = vec4f(edge_step_at(4.0, 10.0, 2.0, 13.0, 0.0, 2.0),
        edge_step_at(4.0, 10.0, 4.0, 13.0, 0.0, 2.0),
        edge_step_at(4.0, 10.0, 9.0, 13.0, 0.0, 2.0),
        edge_step_at(4.0, 10.0, 13.0, 13.0, 0.0, 2.0));
    let bounds = vec4f(0.0, 0.0, 1.0, 1.0);
    result[8] = vec4f(elevation_layer(vec2f(0.5), bounds, 0),
        elevation_layer(vec2f(0.5), bounds, 1),
        elevation_layer(vec2f(0.25), bounds, 0),
        elevation_layer(vec2f(0.25, 0.5), bounds, 0));
}
"#
    )
}

#[test]
fn terrain_probe_validates_with_the_elevation_array() {
    let module = naga::front::wgsl::parse_str(&terrain_probe_source()).unwrap();
    naga::valid::Validator::new(
        naga::valid::ValidationFlags::all(),
        naga::valid::Capabilities::all(),
    )
    .validate(&module)
    .unwrap();
}

#[test]
#[ignore = "requires a native Vulkan adapter"]
fn terrain_top_four_and_height_weights_match_scalar_reference() {
    use std::time::Duration;

    use nara_render_core::gpu::{
        ComputeBindGroup, ComputeBinding, ComputeBuffer, ComputePassSpec, ComputePipelineSpec,
        GpuComputeGraph, readback_compute_buffer,
    };
    use nara_render_host::OffscreenRunner;

    let gpu = OffscreenRunner::request_gpu(
        Some(if cfg!(target_os = "macos") {
            wgpu::Backends::METAL
        } else {
            wgpu::Backends::VULKAN
        }),
        None,
    )
    .unwrap();
    let source = terrain_probe_source();
    let pipeline = ComputePipelineSpec {
        label: "terrain material blend math",
        source: &source,
        entry_point: "test_blend",
    }
    .compile(&gpu)
    .unwrap();
    let buffer = ComputeBuffer::new(
        &gpu,
        "terrain blend readback",
        9 * 16,
        wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_SRC,
    )
    .unwrap();
    let mut terrain = <TerrainUniform as bytemuck::Zeroable>::zeroed();
    terrain.grid = [9, 9, 16, 1];
    terrain.terrain = [8., 8., 1., 0.];
    terrain.material_grid[3] = 8;
    terrain.macro_phase[3] = 8.;
    terrain.normal_from_local = super::padded_mat3(nara_core::Mat3::IDENTITY);
    let uniform = ComputeBuffer::new(
        &gpu,
        "terrain probe",
        size_of::<TerrainUniform>() as u64,
        wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
    )
    .unwrap();
    uniform.write_pod(&gpu, 0, &[terrain]).unwrap();
    let heights = ComputeBuffer::new(
        &gpu,
        "east ridge",
        81 * 4,
        wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
    )
    .unwrap();
    let mut samples = [0f32; 81];
    for row in samples.as_chunks_mut::<9>().0 {
        row[6] = 2.;
        row[8] = 2.;
    }
    heights.write_pod(&gpu, 0, &samples).unwrap();
    let texture = gpu.device().create_texture(&wgpu::TextureDescriptor {
        label: Some("terrain elevation edge probe"),
        size: wgpu::Extent3d {
            width: 2,
            height: 2,
            depth_or_array_layers: 2,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: wgpu::TextureFormat::R32Float,
        usage: wgpu::TextureUsages::COPY_DST | wgpu::TextureUsages::TEXTURE_BINDING,
        view_formats: &[],
        texture_binding_view_dimension: None,
    });
    let empty = -1.0e30_f32;
    gpu.queue().write_texture(
        texture.as_image_copy(),
        bytemuck::cast_slice(&[empty, 2., 6., empty, empty, empty, empty, empty]),
        wgpu::TexelCopyBufferLayout {
            offset: 0,
            bytes_per_row: Some(8),
            rows_per_image: Some(2),
        },
        texture.size(),
    );
    let elevation = texture.create_view(&wgpu::TextureViewDescriptor::default());
    let mut graph = GpuComputeGraph::new();
    graph
        .add_pass(
            &gpu,
            ComputePassSpec {
                label: "terrain material blend math",
                pipeline: &pipeline,
                workgroups: [1, 1, 1],
                bind_groups: &[ComputeBindGroup {
                    group: 0,
                    bindings: &[
                        ComputeBinding::UniformBuffer {
                            binding: 0,
                            buffer: &uniform,
                        },
                        ComputeBinding::StorageBuffer {
                            binding: 1,
                            buffer: &heights,
                            read_only: true,
                        },
                        ComputeBinding::TextureView {
                            binding: 8,
                            view: &elevation,
                            storage: false,
                        },
                        ComputeBinding::StorageBuffer {
                            binding: 9,
                            buffer: &buffer,
                            read_only: false,
                        },
                    ],
                }],
            },
        )
        .unwrap();
    graph.submit(&gpu).unwrap();
    let bytes = readback_compute_buffer(&gpu, &buffer, Duration::from_secs(10)).unwrap();
    let [
        indices,
        splat,
        height,
        zero_weights,
        fallback,
        shadow,
        visibility,
        seam,
        edge,
    ]: [[f32; 4]; 9] = bytemuck::pod_read_unaligned(&bytes);
    assert_eq!(edge, [4., empty, empty, 6.]);
    assert_eq!(shadow, [0.5, 0.03125, 0., 1.]);
    assert_eq!(visibility, [0., 1., 1., 1.]);
    assert_eq!(seam, [1., 2., 4., 4.]);
    assert_eq!(indices, [4.0, 1.0, 5.0, 6.0]);
    let weights = [0.25f32, 0.2, 0.2, 0.15];
    let raised =
        std::array::from_fn::<_, 4, _>(|i| weights[i] * (8.0f32 * [0.1, 0.95, 0.5, 0.4][i]).exp2());
    for i in 0..4 {
        assert!((splat[i] - weights[i] / weights.iter().sum::<f32>()).abs() < 1e-6);
        assert!((height[i] - raised[i] / raised.iter().sum::<f32>()).abs() < 1e-6);
    }
    assert_eq!(zero_weights, [0.5, 0.0, 0.5, 0.0]);
    assert_eq!(fallback, [1.0, 0.0, 0.0, 0.0]);
}

#[derive(Default)]
struct ObservedTerrain {
    terrain: TerrainFeature3d,
    cache_cleared_after_extract: bool,
    cascade_round_trip_errors: Vec<f32>,
    cookie_atlas: Option<nara_render_core::gpu::GpuAllocationId>,
    atlas_replaced: bool,
}

struct TerrainProbe(Arc<Mutex<ObservedTerrain>>);

impl RenderFeature3d for TerrainProbe {
    fn descriptor(&self) -> nara_render_3d::FeatureDescriptor {
        let mut descriptor = self.0.lock().unwrap().terrain.descriptor();
        descriptor
            .flags
            .remove(nara_render_3d::FeatureFlags::DEPTH_PREPASS);
        descriptor
    }

    fn is_active_for_view(&self, view: &ExtractedView) -> bool {
        self.0.lock().unwrap().terrain.is_active_for_view(view)
    }

    fn extract(&mut self, world: &World, frames: &[&RenderFramePacket]) {
        self.0.lock().unwrap().terrain.extract(world, frames);
    }

    fn shadow_caster_bounds(&self, view: &ExtractedView, visit: &mut dyn FnMut(Aabb3d)) {
        self.0
            .lock()
            .unwrap()
            .terrain
            .shadow_caster_bounds(view, visit);
    }

    fn prepare_shadow_cascade(
        &mut self,
        cascade: &RenderFeature3dShadowCasterView<'_>,
        gpu: &mut RenderFeature3dPrepare<'_, '_>,
        board: &mut nara_render_3d::ViewBlackboard<'_, '_>,
    ) -> Result<(), WgpuRenderError> {
        let mut observed = self.0.lock().unwrap();
        observed
            .terrain
            .prepare_shadow_cascade(cascade, gpu, board)?;
        let uniform: TerrainUniform =
            bytemuck::pod_read_unaligned(&observed.terrain.bytes[..size_of::<TerrainUniform>()]);
        let origin = cascade.camera.raster_origin();
        let relative = Mat4::from_cols_array_2d(&uniform.world_from_local);
        let expected = cascade.clip_from_origin(origin) * relative;
        assert_eq!(uniform.clip_from_local, expected.to_cols_array_2d());

        let mut round_trip = cascade.clip_from_origin(Vec3::ZERO);
        round_trip.w_axis = (round_trip.as_dmat4() * origin.as_dvec3().extend(1.0)).as_vec4();
        let error = ((round_trip * relative).w_axis - expected.w_axis)
            .abs()
            .max_element();
        observed.cascade_round_trip_errors.push(error);
        Ok(())
    }

    fn shadow_cascade(
        &mut self,
        cascade: &RenderFeature3dShadowCasterView<'_>,
        pass: &mut wgpu::RenderPass<'_>,
        board: &mut nara_render_3d::ViewBlackboard<'_, '_>,
    ) -> Result<(), WgpuRenderError> {
        self.0
            .lock()
            .unwrap()
            .terrain
            .shadow_cascade(cascade, pass, board)
    }

    fn prepare(
        &mut self,
        gpu: &mut RenderFeature3dPrepare<'_, '_>,
        board: &mut nara_render_3d::ViewBlackboard<'_, '_>,
    ) -> Result<(), WgpuRenderError> {
        let mut observed = self.0.lock().unwrap();
        observed.terrain.prepare(gpu, board)?;
        if let Some(cookies) = &board.attachments().light_cookies {
            let atlas = cookies.atlas_residency;
            if let Some(old) = observed.cookie_atlas.replace(atlas)
                && old != atlas
                && !old.is_live()
            {
                assert!(
                    !observed
                        .terrain
                        .gpu
                        .as_ref()
                        .unwrap()
                        .lighting
                        .binds_allocation(old)
                );
                observed.atlas_replaced = true;
            }
        }
        Ok(())
    }

    fn draw(
        &mut self,
        pass: &mut wgpu::RenderPass<'_>,
        board: &mut nara_render_3d::ViewBlackboard<'_, '_>,
    ) -> Result<(), WgpuRenderError> {
        self.0.lock().unwrap().terrain.draw(pass, board)
    }

    fn clear_caches(&mut self) {
        let mut observed = self.0.lock().unwrap();
        observed.cache_cleared_after_extract = !observed.terrain.textures.is_empty();
        observed.terrain.clear_caches();
    }
}

#[test]
#[ignore = "requires a native Vulkan adapter"]
fn terrain_lighting_releases_bind_groups_when_the_cookie_atlas_is_replaced() {
    use nara_asset::image::{ImageAsset, ImageColorSpace, ImageExtent, ImageFormat};
    use nara_render_3d::LightCookie3d;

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
    let observed = Arc::new(Mutex::new(ObservedTerrain::default()));
    let mut pass = Gpu3dPass::default();
    pass.register_feature(TerrainProbe(Arc::clone(&observed)));
    let mut renderer = Renderer::new(gpu.clone());
    renderer
        .passes_mut()
        .register_view_pass(nara_render_core::ViewPipelineId::RENDER_3D, pass)
        .unwrap();
    let mut world = World::new();
    world.spawn((
        Terrain3d::new(Heightfield3dAsset::flat(9, 9, Vec2::splat(8.0), 0.0).unwrap()),
        GlobalTransform::IDENTITY,
    ));
    let camera = world.spawn(Camera::pbr_3d()).id();
    let light = world
        .spawn((
            DirectionalLight {
                intensity: 2.0,
                shadows_enabled: false,
                ..Default::default()
            },
            GlobalTransform::from_transform(
                Transform::from_looking_to(Vec3::ZERO, Vec3::NEG_Y, Vec3::NEG_Z).unwrap(),
            ),
        ))
        .id();
    let extent = Extent2d::new(32, 32).unwrap();
    let viewport = ViewportRect::from_extent(extent).unwrap();
    let image = RenderImagePacket::new(RenderImage2d::allocate_handle().unwrap(), extent).unwrap();
    let eye = Transform::from_xyz(0.0, 9.0, 8.0)
        .try_looking_at(Vec3::ZERO, Vec3::Y)
        .unwrap();
    let mut views = ExtractedViews::default();
    views.push(ExtractedView {
        view_layers: nara_render_core::RenderLayerMask::DEFAULT,
        id: RenderViewId::try_acquire().unwrap(),
        camera_entity: camera,
        target: RenderTarget::Image(image.image()),
        order: 0,
        viewport,
        mapping: CameraProjection::Orthographic {
            zoom: 1.0,
            height: 7.0,
            near: 0.1,
            far: 30.0,
        }
        .view_mapping(eye.affine().into(), viewport)
        .unwrap()
        .into(),
        load: ViewLoadOp::Clear(Color::BLACK),
    });
    let generation = RenderFrameSourceGeneration::try_acquire().unwrap();
    for (stamp, size) in [(0, 4), (1, 64)] {
        world.entity_mut(light).insert(LightCookie3d::from_image(
            ImageAsset::new(
                ImageExtent::new(size, size),
                ImageFormat::Rgba8,
                ImageColorSpace::Linear,
                vec![255; (size * size * 4) as usize],
            )
            .unwrap(),
        ));
        let packet = build_image_render_frame_packet(generation, stamp, &views, image)
            .unwrap()
            .unwrap();
        let (out, _) = renderer
            .render_to_image(&world, &RenderInput::capture(&world, packet))
            .unwrap();
        readback_rgba8(&gpu, out.native_texture().unwrap()).unwrap();
        renderer.check_errors().unwrap();
    }
    assert!(observed.lock().unwrap().atlas_replaced);
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn distant_terrain_uploads_the_native_camera_relative_cascade_projection() {
    let gpu = GpuContext::request(
        wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle_from_env()),
        None,
    )
    .unwrap();
    let observed = Arc::new(Mutex::new(ObservedTerrain::default()));
    let mut pass = Gpu3dPass::default();
    pass.register_feature(TerrainProbe(Arc::clone(&observed)));
    let mut renderer = Renderer::new(gpu);
    renderer
        .passes_mut()
        .register_view_pass(nara_render_core::ViewPipelineId::RENDER_3D, pass)
        .unwrap();
    let mut world = World::new();
    world.insert_resource(ShadowConfig3d {
        cascade_resolution: 256,
        shadow_distance: 40.0,
        ..Default::default()
    });
    let sun = Transform::from_translation(Vec3::new(-8.0, 11.0, 3.0))
        .try_looking_at(Vec3::ZERO, Vec3::Y)
        .unwrap();
    world.spawn((
        DirectionalLight {
            color: Color::WHITE,
            intensity: 4.0,
            shadows_enabled: true,
        },
        sun,
        GlobalTransform::from_transform(sun),
    ));
    let base = Vec3::new(8_388_608.0, 0.0, 4_194_304.0);
    let terrain = Transform::from_translation(base);
    let field = Heightfield3dAsset::flat(17, 17, Vec2::splat(8.0), 1.0).unwrap();
    world.spawn((
        Terrain3d::new(field),
        terrain,
        GlobalTransform::from_transform(terrain),
    ));
    let eye = Transform::from_translation(base + Vec3::new(0.0, 10.0, 9.0))
        .try_looking_at(base, Vec3::Y)
        .unwrap();
    let camera = world.spawn(Camera::pbr_3d()).id();
    let extent = Extent2d::new(32, 32).unwrap();
    let viewport = ViewportRect::from_extent(extent).unwrap();
    let image = RenderImagePacket::new(RenderImage2d::allocate_handle().unwrap(), extent).unwrap();
    let mut views = ExtractedViews::default();
    views.push(ExtractedView {
        view_layers: nara_render_core::RenderLayerMask::DEFAULT,
        id: RenderViewId::try_acquire().unwrap(),
        camera_entity: camera,
        target: RenderTarget::Image(image.image()),
        order: 0,
        viewport,
        mapping: CameraProjection::Orthographic {
            zoom: 1.0,
            height: 14.0,
            near: 0.1,
            far: 40.0,
        }
        .view_mapping(eye.affine().into(), viewport)
        .unwrap()
        .into(),
        load: ViewLoadOp::Clear(Color::BLACK),
    });
    let packet = build_image_render_frame_packet(
        RenderFrameSourceGeneration::try_acquire().unwrap(),
        0,
        &views,
        image,
    )
    .unwrap()
    .unwrap();
    renderer
        .render_to_image(&world, &RenderInput::capture(&world, packet))
        .unwrap();
    renderer.poll_gpu().unwrap();
    renderer.check_errors().unwrap();
    let observed = observed.lock().unwrap();
    assert_eq!(observed.cascade_round_trip_errors.len(), 3);
    assert!(
        observed
            .cascade_round_trip_errors
            .iter()
            .any(|error| *error > 0.002),
        "{:?}",
        observed.cascade_round_trip_errors
    );
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn terrain_draws_after_a_device_epoch_change_and_releases_the_last_draw() {
    let instance =
        wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle_from_env());
    let old_gpu = GpuContext::request(instance.clone(), None).unwrap();
    let gpu = GpuContext::request(instance, None).unwrap();
    assert_ne!(old_gpu.epoch(), gpu.epoch());

    let observed = Arc::new(Mutex::new(ObservedTerrain::default()));
    let mut pass = Gpu3dPass::default();
    pass.register_feature(TerrainProbe(Arc::clone(&observed)));
    let manifest = PsoManifest::new([PsoManifestEntry {
        tier: MaterialLayoutTier::FullPbr,
        alpha: PsoAlphaMode::Opaque,
        topology: MeshTopology::TriangleList,
        double_sided: false,
        uses_scene_color: false,
        custom_shader: None,
        shader_digest: None,
        passes: PsoPassMask::MESH,
    }])
    .unwrap();
    let prewarm = pass
        .prewarm_pso_manifest(
            &old_gpu,
            &manifest,
            &PsoPrewarmTarget {
                color_formats: vec![wgpu::TextureFormat::Rgba16Float],
                sample_counts: vec![MsaaSamples::Off],
            },
            |_| None,
        )
        .unwrap();
    assert!(prewarm.compiled > 0);
    assert_eq!(prewarm.failed, 0);
    let mut world = World::new();
    let projection = CameraProjection::Orthographic {
        zoom: 1.0,
        height: 4.0,
        near: 0.1,
        far: 20.0,
    };
    let pose = Transform::from_translation(Vec3::Y * 10.0)
        .try_looking_at(Vec3::ZERO, Vec3::NEG_Z)
        .unwrap();
    let camera_entity = world
        .spawn(Camera::pbr_3d().try_with_projection(projection).unwrap())
        .id();
    world.spawn(AmbientLight {
        color: Color::WHITE,
        intensity: 1.0,
    });
    let field = Heightfield3dAsset::flat(17, 17, Vec2::splat(8.0), 0.0).unwrap();
    let entity = world
        .spawn((
            Terrain3d::new(field),
            Transform::IDENTITY,
            GlobalTransform::IDENTITY,
        ))
        .id();
    let extent = Extent2d::new(32, 32).unwrap();
    let viewport = ViewportRect::from_extent(extent).unwrap();
    let image = RenderImagePacket::new(RenderImage2d::allocate_handle().unwrap(), extent).unwrap();
    let mut views = ExtractedViews::default();
    views.push(ExtractedView {
        view_layers: nara_render_core::RenderLayerMask::DEFAULT,
        id: RenderViewId::try_acquire().unwrap(),
        camera_entity,
        target: RenderTarget::Image(image.image()),
        order: 0,
        viewport,
        mapping: projection
            .view_mapping(pose.affine().into(), viewport)
            .unwrap()
            .into(),
        load: ViewLoadOp::Clear(Color::BLACK),
    });
    let frame = build_image_render_frame_packet(
        RenderFrameSourceGeneration::try_acquire().unwrap(),
        0,
        &views,
        image,
    )
    .unwrap()
    .unwrap();
    let input = RenderInput::capture(&world, frame);
    let render = |renderer: &mut Renderer, world: &World| {
        let (output, _) = renderer.render_to_image(world, &input).unwrap();
        let pixels = readback_rgba8(renderer.context(), output.native_texture().unwrap()).unwrap();
        renderer.check_errors().unwrap();
        let center = (16 * 32 + 16) * 4;
        <[u8; 4]>::try_from(&pixels[center..center + 4]).unwrap()
    };

    let mut old_renderer = Renderer::new(old_gpu);
    old_renderer
        .passes_mut()
        .register_view_pass(nara_render_core::ViewPipelineId::RENDER_3D, pass)
        .unwrap();
    let old_pixel = render(&mut old_renderer, &world);
    let pass = old_renderer
        .passes_mut()
        .remove_view_pass(nara_render_core::ViewPipelineId::RENDER_3D)
        .unwrap();
    let pass = (pass as Box<dyn Any>)
        .downcast::<Gpu3dPass>()
        .expect("the registered 3D pass");
    let mut renderer = Renderer::new(gpu);
    renderer
        .passes_mut()
        .register_view_pass(nara_render_core::ViewPipelineId::RENDER_3D, *pass)
        .unwrap();

    let first_pixel = render(&mut renderer, &world);
    assert!(first_pixel[1] > 50, "first terrain frame: {first_pixel:?}");
    assert_eq!(first_pixel, old_pixel);
    let binding = {
        let observed = observed.lock().unwrap();
        assert!(observed.cache_cleared_after_extract);
        assert_eq!(observed.terrain.draws.len(), 1);
        assert!(observed.terrain.lighting.is_some());
        observed.terrain.draws[0].bindings.clone()
    };
    for _ in 0..2 {
        assert_eq!(render(&mut renderer, &world), first_pixel);
        let observed = observed.lock().unwrap();
        assert!(observed.terrain.draws[0].bindings == binding);
    }

    world.despawn(entity);
    assert_eq!(render(&mut renderer, &world), [0, 0, 0, 255]);
    let terrain = &observed.lock().unwrap().terrain;
    assert!(terrain.draws.is_empty());
    assert!(terrain.pending.is_empty());
    assert!(terrain.lighting.is_none());
    assert!(terrain.gpu.as_ref().unwrap().bindings.is_empty());
}

#[test]
fn terrain_captures_shading_per_camera_and_clears_removed_overrides() {
    use nara_core::ViewMapping3d;
    use nara_render_3d::{CameraShading3d, RenderDebugView3d};
    let mut world = World::new();
    let mut camera = Camera::pbr_3d();
    camera.pbr_mut().unwrap().shading = CameraShading3d::Normals;
    let a = world.spawn((camera, RenderDebugView3d::LodLevel)).id();
    let b = world
        .spawn((Camera::pbr_3d(), RenderDebugView3d::ShadowCascades))
        .id();
    let mapping = ViewMapping3d::new(Mat4::IDENTITY).unwrap();
    let packet = crate::gpu::test_frame(&world, [(a, mapping), (b, mapping)]);
    let mut feature = TerrainFeature3d::default();
    assert_eq!(feature.name(), "world.terrain");
    for expected in [[7, 5], [2, 0]] {
        feature.extract(&world, &[&packet]);
        let views = feature.views.lock().unwrap();
        for (view, code) in packet.views().iter().zip(expected) {
            assert_eq!(views[&view.id].shading, code);
        }
        world.entity_mut(a).remove::<RenderDebugView3d>();
        world.entity_mut(b).insert(RenderDebugView3d::None);
    }
}
