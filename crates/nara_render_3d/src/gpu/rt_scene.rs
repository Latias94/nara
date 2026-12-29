//! Shared, view-independent acceleration structures for rigid opaque geometry.

use std::collections::{HashMap, HashSet};

use nara_asset::{
    AssetResolver, AssetSnapshots,
    model::{MeshAsset, MeshTopology},
};
use nara_ecs::{Without, World};
use nara_render_core::gpu::{
    GpuContext, GpuEpoch,
    mesh_asset::{MeshKey, MeshPool},
    ray_tracing::{
        ActiveRtScene, BlasGeometryDesc, BlasMeshKey, BlasPool, RtGeometryMeta, RtSceneError,
        RtSceneInstance, TlasBuilder,
    },
};
use nara_scene::spatial::{GlobalTransform, InheritedVisibility, MorphWeights3d, Visibility};
use wgpu::util::DeviceExt;

use crate::{AlphaMode, Gpu3dPass, Material3dDescriptor, Mesh3d, SkinnedMesh, StandardMaterial};

impl Gpu3dPass {
    /// Create a collector for a host that controls the build encoder and publication.
    pub fn rt_scene_collector() -> RtSceneCollector {
        RtSceneCollector::default()
    }

    /// Uploaded triangle spans are valid until the next pool prune.
    pub fn rt_mesh_pool(&self) -> &MeshPool {
        &self.driven.pool
    }
}

#[derive(PartialEq)]
struct Item {
    key: MeshKey,
    transform: [[f32; 4]; 3],
    meta: RtGeometryMeta,
}

fn material_meta(material: &Material3dDescriptor) -> RtGeometryMeta {
    let c = material.base_color;
    RtGeometryMeta {
        albedo_roughness: [c.r, c.g, c.b, material.roughness],
        emissive_metallic: material
            .emissive
            .to_vec3()
            .extend(material.metallic)
            .to_array(),
        normal_flags: [0., 0., 0., f32::from(material.double_sided)],
        ..Default::default()
    }
}

fn rows(global: &GlobalTransform) -> [[f32; 4]; 3] {
    let matrix = global.matrix();
    std::array::from_fn(|i| matrix.row(i).to_array())
}

// Static refers to the vertex stream. Rigid instances can move without rebuilding BLAS.
fn extract(world: &mut World, meshes: &mut AssetSnapshots<MeshAsset>) -> Vec<Item> {
    let mut query = world.query_filtered::<(
        &Mesh3d,
        &StandardMaterial,
        &GlobalTransform,
        Option<&Visibility>,
        Option<&InheritedVisibility>,
    ), (Without<SkinnedMesh>, Without<MorphWeights3d>)>();
    query
        .iter(world)
        .filter_map(|(mesh, material, global, visibility, inherited)| {
            if visibility == Some(&Visibility::Hidden) || inherited.is_some_and(|v| !v.get()) {
                return None;
            }
            let material = AssetResolver::resolve(world, Some(&material.0))
                .value?
                .descriptor();
            if material.alpha_mode != AlphaMode::Opaque
                || !global.affine().is_finite()
                || global.affine().matrix3.determinant() == 0.0
            {
                return None;
            }
            let mesh = meshes.resolve(world, &mesh.0)?;
            if mesh.topology() != MeshTopology::TriangleList
                || mesh.attributes().skin.is_some()
                || !mesh.morph_targets().is_empty()
                || mesh.indices().is_empty()
            {
                return None;
            }
            Some(Item {
                key: MeshKey(mesh),
                transform: rows(global),
                meta: material_meta(material),
            })
        })
        .collect()
}

/// Retains immutable mesh identities and their BLAS across submissions.
#[derive(Default)]
pub struct RtSceneCollector {
    epoch: Option<GpuEpoch>,
    meshes: AssetSnapshots<MeshAsset>,
    blas: BlasPool,
    tlas: TlasBuilder,
    standalone: HashMap<MeshKey, (BlasMeshKey, u32)>,
    next_id: u64,
}

impl RtSceneCollector {
    /// Publish before extracting DDGI, SSCS and SSR. Record consumers on the same
    /// encoder or submit the build first. Discard this collector and the published
    /// resource if the build encoder is abandoned.
    pub fn collect(
        &mut self,
        gpu: &GpuContext,
        pool: Option<&MeshPool>,
        encoder: &mut wgpu::CommandEncoder,
        world: &mut World,
    ) -> Result<(), RtSceneError> {
        world.remove_resource::<ActiveRtScene>();
        if !gpu.supports_inline_ray_query() {
            *self = Self::default();
            return Ok(());
        }
        let items = self.prepare(gpu, world);
        if !items.is_empty() {
            match self.build(gpu, pool, encoder, &items) {
                Ok(scene) => world.insert_resource(scene),
                Err(error) => {
                    // Never retain pending spans from a failed submission.
                    *self = Self::default();
                    return Err(error);
                }
            }
        }
        Ok(())
    }

    fn prepare(&mut self, gpu: &GpuContext, world: &mut World) -> Vec<Item> {
        if self.epoch != Some(gpu.epoch()) {
            *self = Self {
                epoch: Some(gpu.epoch()),
                ..Default::default()
            };
        }
        let items = extract(world, &mut self.meshes);
        if items.is_empty() {
            *self = Self::default();
        }
        items
    }

    fn build(
        &mut self,
        gpu: &GpuContext,
        pool: Option<&MeshPool>,
        encoder: &mut wgpu::CommandEncoder,
        items: &[Item],
    ) -> Result<ActiveRtScene, RtSceneError> {
        let mut instances = Vec::with_capacity(items.len());
        let mut active = HashSet::new();
        for item in items {
            let key = &item.key;
            let mut meta = item.meta;
            // A partial submesh table can omit triangles from the raster stream.
            let whole = key
                .0
                .draw_index_ranges()
                .try_fold(0, |end, range| (range.start == end).then_some(range.end))
                == Some(key.0.indices().len());
            let pooled = pool
                .filter(|_| whole)
                .and_then(|p| Some((p.resident_page_id(key)?, p.pooled_mesh_rt_geometry(key)?)));
            let blas_id = if let Some((page, geometry)) = pooled {
                meta.geometry_refs = [
                    page as u32,
                    geometry.base_vertex,
                    geometry.first_index,
                    geometry.index_count / 3,
                ];
                self.blas.insert_pooled(gpu, geometry)?
            } else {
                let (id, triangles) = self.standalone_blas(gpu, key.clone())?;
                meta.geometry_refs[3] = triangles;
                id
            };
            active.insert(blas_id.clone());
            instances.push(RtSceneInstance {
                blas_id,
                transform: item.transform,
                meta,
                mask: 0xff,
                flags: 0,
            });
        }
        self.standalone.retain(|_, (id, _)| active.contains(id));
        self.blas.retain(|id| active.contains(id));
        self.meshes.prune();
        let snapshot = self.tlas.build(gpu, encoder, &mut self.blas, &instances)?;
        Ok(ActiveRtScene(snapshot))
    }

    fn standalone_blas(
        &mut self,
        gpu: &GpuContext,
        key: MeshKey,
    ) -> Result<(BlasMeshKey, u32), RtSceneError> {
        if let Some(cached) = self.standalone.get(&key) {
            return Ok(cached.clone());
        }
        let mesh = &key.0;
        let count = u32::try_from(mesh.positions().len()).map_err(|_| RtSceneError::Capacity)?;
        let indices: Vec<u32> = mesh.draw_triangles().flatten().collect();
        let desc = BlasGeometryDesc::new(count, &indices, BlasGeometryDesc::OPAQUE)?;
        let limits = gpu.device().limits();
        if u64::from(count) * 12 > limits.max_buffer_size
            || u64::from(desc.index_count()) * 4 > limits.max_buffer_size
            || count.max(desc.triangle_count()) > limits.max_blas_primitive_count
        {
            return Err(RtSceneError::Capacity);
        }
        let buffer = |label, contents: &[u8]| {
            gpu.device()
                .create_buffer_init(&wgpu::util::BufferInitDescriptor {
                    label: Some(label),
                    contents,
                    usage: wgpu::BufferUsages::BLAS_INPUT,
                })
        };
        let positions: Vec<_> = mesh.positions().iter().map(|p| p.to_array()).collect();
        self.next_id = self.next_id.checked_add(1).ok_or(RtSceneError::Capacity)?;
        let id = self.blas.insert_standalone(
            gpu,
            self.next_id,
            desc,
            &buffer("nara_rt_positions", bytemuck::cast_slice(&positions)),
            &buffer("nara_rt_indices", bytemuck::cast_slice(&indices)),
        )?;
        let entry = (id, desc.triangle_count());
        self.standalone.insert(key, entry.clone());
        Ok(entry)
    }
}

// The host adopts the pass before opening the first frame. Learn its device at
// the first requesting view, then publish before subsequent read-only extraction.
#[cfg(not(target_family = "wasm"))]
mod automatic {
    use super::*;
    use crate::{
        FeatureDescriptor, RenderFeature3d, RenderFeature3dAppExt, RenderFeature3dPrepare,
        RenderFeature3dStage, ViewBlackboard,
    };
    use nara_app::{App, CoreStage, PluginError};
    use nara_ecs::{IntoScheduleConfigs, Local, Resource};
    use nara_render_core::{
        ExtractedView, ExtractedViews, RenderFramePacket, RenderViewId, ViewPipelineId,
        gpu::{WgpuRenderError, ray_tracing::RtSceneResources},
    };
    use nara_render_data_3d::{DdgiVolume3d, SscsSettings, SsrSettings};
    use std::sync::{Arc, Mutex, Weak};

    #[derive(Default, Clone, Resource)]
    struct Device(Arc<Mutex<Option<GpuContext>>>);

    fn requested(world: &World, view: &ExtractedView) -> bool {
        let camera = view.camera_entity;
        world
            .get::<SsrSettings>(camera)
            .is_some_and(SsrSettings::is_active)
            || world
                .get::<SscsSettings>(camera)
                .is_some_and(|s| s.is_active())
            || world
                .get::<DdgiVolume3d>(camera)
                .is_some_and(|s| s.enabled && s.intensity > 0.)
    }

    #[derive(Default)]
    struct DiscoverDevice {
        device: Device,
        inspected: bool,
        request: Option<RenderViewId>,
    }

    impl RenderFeature3d for DiscoverDevice {
        fn descriptor(&self) -> FeatureDescriptor {
            FeatureDescriptor::new(RenderFeature3dStage::AfterOpaque)
        }
        fn begin_frame_extraction(
            &mut self,
            world: &World,
            frames: &[&RenderFramePacket],
            _: bool,
        ) {
            self.request = if self.inspected {
                None
            } else {
                frames
                    .iter()
                    .flat_map(|f| f.views())
                    .find(|v| requested(world, v))
                    .map(|v| v.id)
            };
        }

        fn is_active_for_view(&self, view: &ExtractedView) -> bool {
            self.request == Some(view.id)
        }

        fn prepare(
            &mut self,
            gpu: &mut RenderFeature3dPrepare<'_, '_>,
            _: &mut ViewBlackboard<'_, '_>,
        ) -> Result<(), WgpuRenderError> {
            let gpu = gpu.gpu_context();
            if gpu.supports_inline_ray_query() {
                *self.device.0.lock().unwrap_or_else(|e| e.into_inner()) = Some(gpu.clone());
            }
            self.inspected = true;
            Ok(())
        }
        fn clear_caches(&mut self) {
            self.inspected = false;
            *self.device.0.lock().unwrap_or_else(|e| e.into_inner()) = None;
        }
    }

    #[derive(Default)]
    struct State {
        collector: RtSceneCollector,
        published: Weak<RtSceneResources>,
        previous: Vec<Item>,
    }

    fn publish(world: &mut World, mut state: Local<State>) {
        let gpu = world
            .resource::<Device>()
            .0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let current = world.get_resource::<ActiveRtScene>();
        // An explicitly supplied scene takes precedence over automatic collection.
        if current.is_some_and(|s| !std::ptr::eq(Arc::as_ptr(&s.0), state.published.as_ptr())) {
            if state.collector.epoch.is_some() {
                *state = State::default();
            }
            return;
        }
        let Some(gpu) = gpu.filter(|gpu| {
            !gpu.is_lost()
                && world
                    .get_resource::<ExtractedViews>()
                    .is_some_and(|views| views.as_slice().iter().any(|v| requested(world, v)))
        }) else {
            if current.is_some() {
                world.remove_resource::<ActiveRtScene>();
            }
            if state.collector.epoch.is_some() {
                *state = State::default();
            }
            return;
        };
        let reusable = current.is_some_and(|s| s.0.epoch == gpu.epoch());
        let items = state.collector.prepare(&gpu, world);
        if reusable && state.previous == items {
            return;
        }
        world.remove_resource::<ActiveRtScene>();
        if items.is_empty() {
            state.previous.clear();
            return;
        }
        let mut encoder = gpu
            .device()
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("nara_rt_scene_build"),
            });
        let result = state
            .collector
            .build(&gpu, None, &mut encoder, &items)
            .map_err(|e| WgpuRenderError::Validation(e.to_string()))
            .and_then(|scene| gpu.submit([encoder.finish()], &[]).map(|_| scene));
        match result {
            Ok(scene) => {
                state.published = Arc::downgrade(&scene.0);
                state.previous = items;
                world.insert_resource(scene);
            }
            Err(error) => {
                *state = State::default();
                nara_app::diagnostics::emit_diagnostic_to_tracing(&nara_core::Diagnostic {
                    code: Some("render3d.rt_scene".into()),
                    severity: nara_core::DiagnosticSeverity::Warning,
                    message: error.to_string(),
                    location: None,
                });
            }
        }
    }

    impl Gpu3dPass {
        /// Share one automatic collector between GI and post processing plugins.
        /// Custom hosts may publish their own scene before the first extraction.
        pub fn install_rt_scene(app: &mut App) -> Result<(), PluginError> {
            if !app.world().contains_resource::<Device>() {
                let device = Device::default();
                app.add_render_feature_3d(
                    ViewPipelineId::RENDER_3D,
                    DiscoverDevice {
                        device: device.clone(),
                        ..Default::default()
                    },
                )?;
                app.insert_resource(device)?;
                app.add_systems(
                    CoreStage::Extract,
                    publish.after(nara_scene::spatial::SpatialExtractSet::PublishViews),
                )?;
            }
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nara_core::{Color, Mat4, Vec3};
    use nara_scene::spatial::Transform;

    fn cube() -> (Mesh3d, StandardMaterial, GlobalTransform) {
        (
            Mesh3d::from_mesh(crate::geometry::cuboid(Vec3::ONE).unwrap()),
            StandardMaterial::default(),
            GlobalTransform::IDENTITY,
        )
    }

    #[test]
    fn material_preserves_linear_hdr_and_pbr_factors() {
        let mut world = World::new();
        let (mesh, material, pose) = cube();
        world.spawn((
            mesh,
            material
                .base_color(Color::rgb(0.1, 0.2, 0.3))
                .metallic(0.9)
                .roughness(0.05)
                .emissive(Vec3::new(12., 4., 0.))
                .double_sided(true),
            pose,
        ));
        let meta = extract(&mut world, &mut AssetSnapshots::default())[0].meta;
        assert_eq!(meta.albedo_roughness, [0.1, 0.2, 0.3, 0.05]);
        assert_eq!(meta.emissive_metallic, [12., 4., 0., 0.9]);
        assert_eq!(meta.normal_flags[3], 1.);
    }

    #[test]
    fn affine_rows_preserve_translation_and_nonuniform_scale() {
        let pose = Transform {
            translation: Vec3::new(4., 5., 6.),
            scale: Vec3::new(2., 3., -4.),
            rotation: nara_core::Quat::from_rotation_y(0.7),
        };
        let global = GlobalTransform::from_transform(pose);
        let p = Vec3::new(2., 1., 3.);
        let result = rows(&global).map(|r| nara_core::Vec4::from_array(r).dot(p.extend(1.)));
        assert!(Vec3::from_array(result).abs_diff_eq(global.matrix().transform_point3(p), 1e-5));
    }

    #[test]
    fn excludes_deformed_hidden_and_nonopaque_meshes_without_frustum_culling() {
        let mut world = World::new();
        world.spawn((cube(), SkinnedMesh::new(vec![Mat4::IDENTITY]).unwrap()));
        world.spawn((cube(), MorphWeights3d::default()));
        world.spawn((cube(), Visibility::Hidden));
        world.spawn((cube(), InheritedVisibility::HIDDEN));
        for alpha in [
            AlphaMode::Mask { cutoff: 0.5 },
            AlphaMode::Blend(Default::default()),
        ] {
            let (mesh, material, pose) = cube();
            world.spawn((mesh, material.alpha_mode(alpha), pose));
        }
        let (mesh, material, _) = cube();
        world.spawn((
            mesh,
            material,
            GlobalTransform::from_transform(Transform::from_translation(Vec3::Z * 500.)),
        ));
        let items = extract(&mut world, &mut AssetSnapshots::default());
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].transform[2][3], 500.);
    }

    #[cfg(not(target_family = "wasm"))]
    #[test]
    fn plugins_share_one_collector_and_wait_for_a_device() {
        use nara_render_core::{ViewPipelineId, gpu::RenderPassRegistry};

        let mut app = nara_app::App::new();
        app.add_plugins(crate::Render3dPlugins).unwrap();
        let features = |app: &mut nara_app::App| {
            let mut passes = app
                .world_mut()
                .unwrap()
                .non_send_mut::<RenderPassRegistry>();
            let pass = passes
                .view_pass_mut::<Gpu3dPass>(ViewPipelineId::RENDER_3D)
                .unwrap();
            pass.features[crate::RenderFeature3dStage::AfterOpaque as usize].len()
        };
        let before = features(&mut app);
        for _ in 0..2 {
            Gpu3dPass::install_rt_scene(&mut app).unwrap();
            assert_eq!(features(&mut app), before + 1);
        }
        app.world_mut().unwrap().spawn(cube());
        app.update_with_delta(nara_app::FixedTime::DEFAULT_TIMESTEP)
            .unwrap();
        assert!(!app.world().contains_resource::<ActiveRtScene>());
    }

    #[cfg(not(target_family = "wasm"))]
    #[test]
    fn non_rt_device_skips_collection() {
        let mut descriptor = wgpu::InstanceDescriptor::new_without_display_handle_from_env();
        descriptor.backends = wgpu::Backends::NOOP;
        descriptor.backend_options.noop.enable = true;
        let gpu = GpuContext::request(wgpu::Instance::new(descriptor), None).unwrap();
        let mut world = World::new();
        world.spawn(cube());
        let mut collector = Gpu3dPass::rt_scene_collector();
        let mut encoder = gpu
            .device()
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("nara_rt_noop"),
            });
        collector
            .collect(&gpu, None, &mut encoder, &mut world)
            .unwrap();
        assert!(!world.contains_resource::<ActiveRtScene>());
        assert_eq!(collector.blas.resident_blas_count(), 0);
    }
}
