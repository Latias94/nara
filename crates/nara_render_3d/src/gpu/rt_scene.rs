//! Shared, view-independent acceleration structures for rigid opaque geometry.

#[cfg(not(target_family = "wasm"))]
pub mod trace;

use std::collections::{HashMap, HashSet};

use nara_asset::{
    AssetResolver, AssetSnapshots,
    model::{MeshAsset, MeshTopology},
};
use nara_core::Vec3;
use nara_ecs::{Without, World};
use nara_render_core::gpu::{
    GpuContext, GpuEpoch,
    mesh_asset::{MeshKey, MeshPool},
    ray_tracing::{
        ActiveRtScene, BlasGeometryDesc, BlasMeshKey, BlasPool, PooledMeshRtGeometry,
        RtGeometryMeta, RtSceneError, RtSceneInstance, TlasBuilder,
    },
};
use nara_render_data::RenderLayers;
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
    mask: u8,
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

/// Origin of the shared TLAS in the current floating-origin domain. Capture
/// this alongside the scene. External, world-space scenes default to zero.
#[derive(Default, Clone, Copy, PartialEq)]
pub struct RtSceneAnchor([f64; 3]);

#[derive(nara_ecs::Resource)]
struct PublishedAnchor {
    scene: std::sync::Weak<nara_render_core::gpu::ray_tracing::RtSceneResources>,
    anchor: RtSceneAnchor,
}

impl RtSceneAnchor {
    fn tile(position: Vec3) -> Self {
        const SIZE: f64 = 32.0;
        Self(
            position
                .to_array()
                .map(|v| (f64::from(v) / SIZE).round() * SIZE),
        )
    }

    fn for_world(world: &World) -> Self {
        let Some(views) = world.get_resource::<nara_render_core::ExtractedViews>() else {
            return Self::default();
        };
        let mut cameras = views.as_slice().iter().filter_map(|view| {
            let camera = crate::CameraGeometry3d::new(view.mapping_3d()?)?;
            let position = camera.relative_origin(
                world
                    .get::<GlobalTransform>(view.camera_entity)
                    .map(GlobalTransform::translation),
            );
            position.is_finite().then_some((view, position))
        });
        #[cfg(not(target_family = "wasm"))]
        if let Some((_, position)) = cameras
            .clone()
            .find(|(view, _)| automatic::requested(world, view))
        {
            return Self::tile(position);
        }
        cameras
            .next()
            .map_or_else(Self::default, |(_, p)| Self::tile(p))
    }

    fn publish(self, world: &mut World, scene: ActiveRtScene) {
        world.insert_resource(PublishedAnchor {
            scene: std::sync::Arc::downgrade(&scene.0),
            anchor: self,
        });
        world.insert_resource(scene);
    }

    pub fn capture(world: &World) -> Self {
        world
            .get_resource::<PublishedAnchor>()
            .filter(|p| {
                world
                    .get_resource::<ActiveRtScene>()
                    .is_some_and(|s| std::ptr::eq(p.scene.as_ptr(), std::sync::Arc::as_ptr(&s.0)))
            })
            .map_or_else(Self::default, |p| p.anchor)
    }

    pub fn relative(self, position: Vec3) -> Vec3 {
        Vec3::from_array(std::array::from_fn(|i| {
            (f64::from(position[i]) - self.0[i]) as f32
        }))
    }
}

fn rows(global: &GlobalTransform, anchor: RtSceneAnchor) -> Option<[[f32; 4]; 3]> {
    let matrix = global.matrix();
    let translation = anchor.relative(global.translation());
    if !translation.is_finite() {
        return None;
    }
    Some(std::array::from_fn(|i| {
        matrix.row(i).truncate().extend(translation[i]).to_array()
    }))
}

// Static refers to the vertex stream. Rigid instances can move without rebuilding BLAS.
type MeshQuery = nara_ecs::CachedQuery<
    (
        &'static Mesh3d,
        &'static StandardMaterial,
        &'static GlobalTransform,
        Option<&'static Visibility>,
        Option<&'static InheritedVisibility>,
        Option<&'static RenderLayers>,
    ),
    (Without<SkinnedMesh>, Without<MorphWeights3d>),
>;

fn extract(
    world: &World,
    meshes: &mut AssetSnapshots<MeshAsset>,
    query: &mut MeshQuery,
    items: &mut Vec<Item>,
    anchor: RtSceneAnchor,
) {
    items.clear();
    items.extend(query.iter(world).filter_map(
        |(mesh, material, global, visibility, inherited, layers)| {
            let layers = layers.copied().unwrap_or_default();
            if layers.is_empty() {
                return None;
            }
            // Hardware RT instances expose an 8-bit visibility mask; preserve exact bits
            // for layers 0..8 and keep high-only layers (8..64) visible to 0xff queries.
            let low = (layers.bits() & 0xff) as u8;
            let mask = if low == 0 { 0xff } else { low };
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
            let transform = rows(global, anchor)?;
            Some(Item {
                mask,
                key: MeshKey(mesh),
                transform,
                meta: material_meta(material),
            })
        },
    ));
}

type Lookup<'a> = dyn Fn(&MeshKey) -> Option<(usize, PooledMeshRtGeometry<'a>)> + 'a;

// The core pool module is private. Erase the concrete guard type while keeping
// its borrow scoped to the entire lookup/build/submit transaction.
#[cfg(not(target_family = "wasm"))]
type ReadPool = dyn Fn(&mut dyn FnMut(u64, &Lookup<'_>)) -> bool + Send + Sync;
#[cfg(not(target_family = "wasm"))]
#[derive(Clone)]
struct RtMeshPoolHandle(std::sync::Arc<ReadPool>);
#[cfg(not(target_family = "wasm"))]
impl RtMeshPoolHandle {
    fn new(pool: &MeshPool) -> Self {
        let handle = pool.rt_handle();
        Self(std::sync::Arc::new(move |visit| {
            let index = handle.read();
            if !index.is_alive() {
                return false;
            }
            visit(index.revision(), &|key| index.lookup(key));
            true
        }))
    }
    fn is_alive(&self) -> bool {
        (self.0)(&mut |_, _| {})
    }
}

#[cfg(not(target_family = "wasm"))]
const _: fn() = || {
    fn assert_shared<T: Send + Sync>() {}
    assert_shared::<RtMeshPoolHandle>();
};

/// Retains immutable mesh identities and their BLAS across submissions.
#[derive(Default)]
pub struct RtSceneCollector {
    epoch: Option<GpuEpoch>,
    meshes: AssetSnapshots<MeshAsset>,
    query: Option<(nara_ecs::bevy_ecs::world::WorldId, MeshQuery)>,
    scratch: Vec<Item>,
    anchor: RtSceneAnchor,
    blas: BlasPool,
    tlas: TlasBuilder,
    standalone: HashMap<MeshKey, (BlasMeshKey, u32)>,
    next_id: u64,
    first_geometry: [u32; 4],
}

impl RtSceneCollector {
    pub fn pooled_blas_count(&self) -> usize {
        self.blas.resident_blas_count() - self.standalone.len()
    }
    pub fn standalone_blas_count(&self) -> usize {
        self.standalone.len()
    }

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
        world.remove_resource::<PublishedAnchor>();
        if !gpu.supports_inline_ray_query() {
            *self = Self::default();
            return Ok(());
        }
        let items = self.prepare(gpu, world);
        if !items.is_empty() {
            let lookup = |key: &MeshKey| {
                Some((
                    pool?.resident_page_id(key)?,
                    pool?.pooled_mesh_rt_geometry(key)?,
                ))
            };
            match self.build(gpu, &lookup, encoder, &items) {
                Ok(scene) => self.anchor.publish(world, scene),
                Err(error) => {
                    // Never retain pending spans from a failed submission.
                    *self = Self::default();
                    return Err(error);
                }
            }
        }
        self.scratch = items;
        Ok(())
    }

    fn prepare(&mut self, gpu: &GpuContext, world: &mut World) -> Vec<Item> {
        if self.epoch != Some(gpu.epoch()) {
            *self = Self {
                epoch: Some(gpu.epoch()),
                ..Default::default()
            };
        }
        let mut items = std::mem::take(&mut self.scratch);
        if self.query.as_ref().is_none_or(|(id, _)| *id != world.id()) {
            self.query = Some((world.id(), MeshQuery::new_in(world)));
        }
        self.anchor = RtSceneAnchor::for_world(world);
        extract(
            world,
            &mut self.meshes,
            &mut self.query.as_mut().unwrap().1,
            &mut items,
            self.anchor,
        );
        if items.is_empty() {
            // Drop obsolete acceleration structures without losing the registered query.
            *self = Self {
                epoch: self.epoch,
                query: self.query.take(),
                ..Default::default()
            };
        }
        items
    }

    fn build(
        &mut self,
        gpu: &GpuContext,
        lookup: &Lookup<'_>,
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
            let pooled = if whole { lookup(key) } else { None };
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
                mask: item.mask,
                flags: 0,
            });
        }
        self.standalone.retain(|_, (id, _)| active.contains(id));
        self.blas.retain(|id| active.contains(id));
        self.meshes.prune();
        self.first_geometry = instances[0].meta.geometry_refs;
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

#[cfg(not(target_family = "wasm"))]
pub(super) mod automatic {
    use super::*;
    use nara_app::{App, CoreStage, PluginError};
    use nara_ecs::{IntoScheduleConfigs, Local, Resource};
    use nara_render_core::{
        ExtractedView, ExtractedViews, ViewPipelineId,
        gpu::{RenderPassRegistry, WgpuRenderError, ray_tracing::RtSceneResources},
        view::RenderExtractSet,
    };
    use nara_render_data_3d::{DdgiVolume3d, SscsSettings, SsrSettings};
    use std::sync::{Arc, Mutex, Weak};

    // The pass owns the binding. Dropping it revokes access from the previous
    // world, including when a renderer is detached or its caches are cleared.
    #[derive(Resource, Default)]
    pub(super) struct Bridge(Mutex<Weak<Device>>);

    struct Device {
        gpu: GpuContext,
        pool: RtMeshPoolHandle,
    }

    #[derive(Default)]
    pub(in crate::gpu) struct AutomaticRt {
        gpu: Option<GpuContext>,
        binding: Option<Arc<Device>>,
    }

    impl AutomaticRt {
        pub(in crate::gpu) fn invalidate_if_stale(&mut self, gpu: &GpuContext) {
            if self
                .gpu
                .as_ref()
                .is_some_and(|old| old.epoch() != gpu.epoch() || gpu.is_lost())
            {
                *self = Self::default();
            }
        }

        pub(in crate::gpu) fn prepare_device(&mut self, gpu: &GpuContext) {
            if self.gpu.is_none() && !gpu.is_lost() && gpu.supports_inline_ray_query() {
                self.gpu = Some(gpu.clone());
            }
        }

        pub(in crate::gpu) fn bind(&mut self, world: &World, pool: &MeshPool) {
            let (Some(gpu), Some(bridge)) = (&self.gpu, world.get_resource::<Bridge>()) else {
                self.binding = None;
                return;
            };
            let mut slot = bridge.0.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(current) = &self.binding
                && slot.upgrade().is_some_and(|old| Arc::ptr_eq(&old, current))
                && current.pool.is_alive()
            {
                return;
            }
            let device = Arc::new(Device {
                gpu: gpu.clone(),
                pool: RtMeshPoolHandle::new(pool),
            });
            *slot = Arc::downgrade(&device);
            self.binding = Some(device);
        }
    }

    #[cfg(test)]
    fn mixed_views(world: &mut World) -> (ExtractedViews, ExtractedView) {
        use nara_core::{Mat3, Mat4};
        use nara_render_core::{
            RenderLayerMask, RenderTarget, RenderViewId, ViewMapping2d, ViewMapping3d, ViewportRect,
        };

        let viewport = ViewportRect::new(0, 0, 32, 32).unwrap();
        let view = |camera, mapping: nara_render_core::ViewMapping| {
            ExtractedView::from_camera(
                RenderViewId::try_acquire().unwrap(),
                camera,
                RenderLayerMask::DEFAULT,
                RenderTarget::PrimaryWindow,
                viewport,
                mapping,
                0,
                None,
            )
        };
        let custom = world
            .spawn((
                crate::Camera::pbr_3d(),
                ViewPipelineId::new("test.custom"),
                SsrSettings::default(),
            ))
            .id();
        // Even an explicit stock pipeline selection cannot turn a 2D mapping into 3D.
        let flat = world
            .spawn((
                crate::Camera::flat_2d(),
                ViewPipelineId::RENDER_3D,
                DdgiVolume3d::default(),
            ))
            .id();
        let stock = world
            .spawn((crate::Camera::pbr_3d(), SsrSettings::default()))
            .id();
        let mapping = ViewMapping3d::new(Mat4::IDENTITY).unwrap();
        let mut views = ExtractedViews::default();
        views.push(view(custom, mapping.into()));
        views.push(view(
            flat,
            ViewMapping2d::orthographic(Mat3::IDENTITY, 2., viewport)
                .unwrap()
                .into(),
        ));
        (views, view(stock, mapping.into()))
    }

    #[test]
    fn only_stock_views_with_3d_mappings_request_automatic_rt() {
        let mut world = World::new();
        let (views, stock) = mixed_views(&mut world);
        for view in views.as_slice() {
            assert!(!requested(&world, view));
        }
        assert!(requested(&world, &stock));
    }

    #[cfg(test)]
    mod gpu_native {
        use super::*;

        #[test]
        #[ignore = "requires native GPU with EXPERIMENTAL_RAY_QUERY"]
        fn bridge_tracks_the_live_world_pool_and_device_epoch() {
            use nara_render_core::gpu::{GpuDeviceRequirements, RenderViewPass};

            let request = || {
                GpuContext::request_with_requirements(
                    wgpu::Instance::new(
                        wgpu::InstanceDescriptor::new_without_display_handle_from_env(),
                    ),
                    None,
                    GpuDeviceRequirements::default().with_experimental_ray_query(true),
                )
                .unwrap()
            };
            let gpu = request();
            if !gpu.supports_inline_ray_query() {
                eprintln!("Skipping RT on {:?}", gpu.adapter().get_info());
                return;
            }
            let mut scene = World::new();
            scene.init_resource::<Bridge>();
            scene.spawn(super::super::tests::cube());
            let (views, stock) = mixed_views(&mut scene);
            scene.insert_resource(views);
            let pool = MeshPool::default();
            let mut rt = AutomaticRt::default();
            rt.prepare_device(&gpu);
            rt.bind(&scene, &pool);
            let mut schedule = nara_ecs::Schedule::default();
            schedule.add_systems(publish);
            schedule.run(&mut scene);
            assert!(!scene.contains_resource::<ActiveRtScene>());
            scene.resource_mut::<ExtractedViews>().push(stock);
            schedule.run(&mut scene);
            assert!(scene.contains_resource::<ActiveRtScene>());
            let mut stale = State::default();
            stale.revoke(&mut scene);
            assert!(
                scene.contains_resource::<ActiveRtScene>(),
                "explicit scene survives"
            );
            stale.published = Arc::downgrade(&scene.resource::<ActiveRtScene>().0);
            stale.build_failed(&mut scene, WgpuRenderError::GpuBoundaryBusy);
            assert!(!scene.contains_resource::<ActiveRtScene>());
            schedule.run(&mut scene);
            assert!(
                scene.contains_resource::<ActiveRtScene>(),
                "automatic scene retries"
            );

            let mut worlds = [World::new(), World::new()];
            for world in &mut worlds {
                world.init_resource::<Bridge>();
            }
            let [a, b] = &worlds;
            let binding = |world: &World| world.resource::<Bridge>().0.lock().unwrap().clone();
            let mut pass = Gpu3dPass {
                automatic_rt: Some(AutomaticRt::default()),
                ..Default::default()
            };
            let extract = |pass: &mut Gpu3dPass, world: &World, gpu: &GpuContext| {
                pass.prepare_device(gpu);
                pass.begin_frame_extraction(world, &[], true);
            };
            extract(&mut pass, a, &gpu);
            let first = binding(a).upgrade().unwrap().pool.clone();
            extract(&mut pass, a, &gpu);
            assert!(Arc::ptr_eq(&first.0, &binding(a).upgrade().unwrap().pool.0));
            pass.driven.pool = MeshPool::default();
            assert!(!first.is_alive());
            extract(&mut pass, a, &gpu);
            assert!(binding(a).upgrade().unwrap().pool.is_alive());
            extract(&mut pass, b, &gpu);
            assert!(binding(a).upgrade().is_none());
            let old = binding(b);
            assert_eq!(old.upgrade().unwrap().gpu.epoch(), gpu.epoch());
            let next = request();
            assert!(pass.gpu.is_none());
            pass.prewarm_pso_manifest(&next, &Default::default(), &Default::default(), |_| None)
                .unwrap();
            assert!(old.upgrade().is_none());
            assert!(pass.automatic_rt.as_ref().unwrap().gpu.is_none());
            extract(&mut pass, b, &next);
            assert_eq!(binding(b).upgrade().unwrap().gpu.epoch(), next.epoch());
            pass.clear_caches();
            assert!(binding(b).upgrade().is_none());
            extract(&mut pass, b, &next);
            let rebound = binding(b);
            assert!(rebound.upgrade().is_some());
            pass.set_pso_manifest_with_shaders(Default::default(), []);
            pass.step_background_prewarm(&gpu, 1).unwrap();
            assert!(rebound.upgrade().is_none());
            extract(&mut pass, b, &gpu);
            assert!(binding(b).upgrade().is_some());
            pass.on_removed();
            assert!(binding(b).upgrade().is_none());
            assert!(pass.automatic_rt.as_ref().unwrap().gpu.is_none());
            extract(&mut pass, b, &gpu);
            assert!(binding(b).upgrade().is_some());
            drop(pass);
            assert!(binding(b).upgrade().is_none());
        }
    }

    pub(super) fn requested(world: &World, view: &ExtractedView) -> bool {
        if view.mapping_3d().is_none() || view.pipeline(world) != ViewPipelineId::RENDER_3D {
            return false;
        }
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

    #[derive(Resource)]
    pub struct AutomaticRtStats {
        scene: Weak<RtSceneResources>,
        pub pooled_blas_count: usize,
        pub standalone_blas_count: usize,
        pub first_geometry: [u32; 4],
    }

    #[derive(Default)]
    struct State {
        collector: RtSceneCollector,
        published: Weak<RtSceneResources>,
        previous: Vec<Item>,
        previous_pool_revision: u64,
        previous_pool: Option<RtMeshPoolHandle>,
    }

    impl State {
        fn build_failed(&mut self, world: &mut World, error: WgpuRenderError) {
            // Reusable snapshots returned before build. Even a transient failure
            // must revoke the old TLAS before other systems extract this frame.
            self.revoke(world);
            if matches!(error, WgpuRenderError::GpuBoundaryBusy) {
                return;
            }
            nara_app::diagnostics::emit_diagnostic_to_tracing(&nara_core::Diagnostic {
                code: Some("render3d.rt_scene".into()),
                severity: nara_core::DiagnosticSeverity::Warning,
                message: error.to_string(),
                location: None,
            });
        }

        fn revoke(&mut self, world: &mut World) {
            if world
                .get_resource::<ActiveRtScene>()
                .is_some_and(|scene| std::ptr::eq(Arc::as_ptr(&scene.0), self.published.as_ptr()))
            {
                world.remove_resource::<ActiveRtScene>();
                world.remove_resource::<PublishedAnchor>();
            }
            world.remove_resource::<AutomaticRtStats>();
            *self = Self::default();
        }
    }

    #[test]
    fn busy_rebuild_forgets_automatic_publication_and_retries_changed_geometry() {
        let mut world = World::new();
        let gpu = crate::gpu::gpu_driven::noop_gpu(None);
        let mut state = State::default();
        let entity = world.spawn(super::tests::cube()).id();
        state.previous = state.collector.prepare(&gpu, &mut world);
        assert_eq!(state.previous.len(), 1);
        world.insert_resource(AutomaticRtStats {
            scene: Weak::new(),
            pooled_blas_count: 1,
            standalone_blas_count: 0,
            first_geometry: [0; 4],
        });
        *world.get_mut::<GlobalTransform>(entity).unwrap() = GlobalTransform::from_transform(
            nara_scene::spatial::Transform::from_translation(nara_core::Vec3::X),
        );
        let changed = state.collector.prepare(&gpu, &mut world);
        assert!(changed != state.previous);
        state.build_failed(&mut world, WgpuRenderError::GpuBoundaryBusy);
        assert!(state.previous.is_empty());
        assert!(!world.contains_resource::<AutomaticRtStats>());
        assert!(state.collector.prepare(&gpu, &mut world) == changed);
    }

    #[test]
    fn removing_pass_revokes_automatic_device_without_waiting_for_drop() {
        use nara_render_core::gpu::RenderViewPass;
        let mut world = World::new();
        world.init_resource::<Bridge>();
        let mut pass = Gpu3dPass {
            automatic_rt: Some(AutomaticRt {
                gpu: Some(crate::gpu::gpu_driven::noop_gpu(None)),
                binding: None,
            }),
            ..Default::default()
        };
        pass.automatic_rt
            .as_mut()
            .unwrap()
            .bind(&world, &pass.driven.pool);
        let binding = world.resource::<Bridge>().0.lock().unwrap().clone();
        assert!(binding.upgrade().is_some());
        pass.on_removed();
        assert!(binding.upgrade().is_none());
        assert!(pass.automatic_rt.as_ref().unwrap().gpu.is_none());
    }

    fn publish(world: &mut World, mut state: Local<State>) {
        let current = world.get_resource::<ActiveRtScene>();
        // An explicitly supplied scene takes precedence over automatic collection.
        if current.is_some_and(|s| !std::ptr::eq(Arc::as_ptr(&s.0), state.published.as_ptr())) {
            if state.collector.epoch.is_some() {
                *state = State::default();
            }
            return;
        }
        let device = world
            .resource::<Bridge>()
            .0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .upgrade();
        let Some(device) = device.filter(|device| {
            device.pool.is_alive()
                && !device.gpu.is_lost()
                && world
                    .get_resource::<ExtractedViews>()
                    .is_some_and(|views| views.as_slice().iter().any(|v| requested(world, v)))
        }) else {
            if current.is_some() || state.collector.epoch.is_some() {
                state.revoke(world);
            }
            return;
        };
        let Device { gpu, pool } = device.as_ref();
        let reusable = current.is_some_and(|s| s.0.epoch == gpu.epoch())
            && state
                .previous_pool
                .as_ref()
                .is_some_and(|old| Arc::ptr_eq(&old.0, &pool.0));
        let previous_anchor = state.collector.anchor;
        let items = state.collector.prepare(gpu, world);
        if items.is_empty() {
            state.collector.scratch = items;
            let collector = std::mem::take(&mut state.collector);
            state.revoke(world);
            state.collector = collector;
            return;
        }
        let mut built = None;
        let alive = (pool.0)(&mut |revision, lookup| {
            if reusable
                && state.collector.anchor == previous_anchor
                && state.previous_pool_revision == revision
                && state.previous == items
            {
                return;
            }
            let mut encoder =
                gpu.device()
                    .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                        label: Some("nara_rt_scene_build"),
                    });
            let result = state
                .collector
                .build(gpu, lookup, &mut encoder, &items)
                .map_err(|e| WgpuRenderError::Validation(e.to_string()))
                .and_then(|scene| gpu.submit([encoder.finish()], &[]).map(|_| scene));
            built = Some((revision, result));
        });
        if !alive {
            state.revoke(world);
            return;
        }
        let Some((revision, result)) = built else {
            state.collector.scratch = items;
            return;
        };
        match result {
            Ok(scene) => {
                state.previous_pool_revision = revision;
                state.previous_pool = Some(pool.clone());
                state.published = Arc::downgrade(&scene.0);
                state.collector.scratch = std::mem::replace(&mut state.previous, items);
                world.insert_resource(AutomaticRtStats {
                    scene: state.published.clone(),
                    pooled_blas_count: state.collector.pooled_blas_count(),
                    standalone_blas_count: state.collector.standalone_blas_count(),
                    first_geometry: state.collector.first_geometry,
                });
                state.collector.anchor.publish(world, scene);
            }
            Err(error) => state.build_failed(world, error),
        }
    }

    impl Gpu3dPass {
        /// Residency of the currently published automatic snapshot, if any.
        pub fn automatic_rt_scene_stats(world: &World) -> Option<&AutomaticRtStats> {
            let active = world.get_resource::<ActiveRtScene>()?;
            world
                .get_resource::<AutomaticRtStats>()
                .filter(|stats| std::ptr::eq(stats.scene.as_ptr(), Arc::as_ptr(&active.0)))
        }

        /// Share one automatic collector between GI and post processing plugins.
        /// Custom hosts may publish their own scene before the first extraction.
        pub fn install_rt_scene(app: &mut App) -> Result<(), PluginError> {
            if !app.world().contains_resource::<Bridge>() {
                let missing = || PluginError::SetupFailed {
                    plugin: crate::RENDER_3D_CORE_PLUGIN_ID,
                    message: "automatic RT requires the stock Gpu3dPass".into(),
                };
                app.world_mut()?
                    .get_non_send_mut::<RenderPassRegistry>()
                    .ok_or_else(missing)?
                    .view_pass_mut::<Gpu3dPass>(ViewPipelineId::RENDER_3D)
                    .ok_or_else(missing)?
                    .automatic_rt = Some(AutomaticRt::default());
                app.init_resource::<Bridge>()?
                    .configure_sets(
                        CoreStage::Extract,
                        RenderExtractSet::PublishSceneResources
                            .after(nara_scene::spatial::SpatialExtractSet::PublishViews),
                    )?
                    .add_systems(
                        CoreStage::Extract,
                        publish.in_set(RenderExtractSet::PublishSceneResources),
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

    fn extract_items(world: &mut World) -> Vec<Item> {
        let mut items = Vec::new();
        let mut query = MeshQuery::new_in(world);
        extract(
            world,
            &mut AssetSnapshots::default(),
            &mut query,
            &mut items,
            RtSceneAnchor::for_world(world),
        );
        items
    }

    pub(super) fn cube() -> (Mesh3d, StandardMaterial, GlobalTransform) {
        (
            Mesh3d::from_mesh(crate::geometry::cuboid(Vec3::ONE).unwrap()),
            StandardMaterial::default(),
            GlobalTransform::IDENTITY,
        )
    }

    #[test]
    fn rt_layers_preserve_low_bits_keep_high_layers_visible_and_exclude_none() {
        let mut world = World::new();
        world.spawn(cube());
        for layers in [
            RenderLayers::DEFAULT,
            RenderLayers::layer(7),
            RenderLayers::from_layers(&[0, 3, 8]),
            RenderLayers::layer(8),
            RenderLayers::NONE,
        ] {
            world.spawn((cube(), layers));
        }
        let mut masks: Vec<_> = extract_items(&mut world)
            .into_iter()
            .map(|i| i.mask)
            .collect();
        masks.sort_unstable();
        assert_eq!(masks, [1, 1, 9, 128, 255]);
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
        let meta = extract_items(&mut world)[0].meta;
        assert_eq!(meta.albedo_roughness, [0.1, 0.2, 0.3, 0.05]);
        assert_eq!(meta.emissive_metallic, [12., 4., 0., 0.9]);
        assert_eq!(meta.normal_flags[3], 1.);
    }

    #[test]
    fn tlas_and_ray_origins_share_a_nearby_tile_at_100_km() {
        let eye = Vec3::new(100_000., -100_000., 100_000.);
        let anchor = RtSceneAnchor::tile(eye);
        let global =
            GlobalTransform::from_transform(Transform::from_translation(eye + Vec3::X * 0.125));
        let ray = anchor.relative(eye);
        assert_eq!(ray, Vec3::ZERO);
        assert_eq!(
            rows(&global, anchor).unwrap().map(|r| r[3]),
            [0.125, 0., 0.]
        );
        assert_eq!(ray + Vec3::X * 0.001, Vec3::X * 0.001);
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
        let result = rows(&global, RtSceneAnchor::default())
            .unwrap()
            .map(|r| nara_core::Vec4::from_array(r).dot(p.extend(1.)));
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
        let items = extract_items(&mut world);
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
            pass.submission_features_mut().count()
        };
        let before = features(&mut app);
        let systems = |app: &mut nara_app::App| {
            app.inspect_schedule(nara_app::CoreStage::Extract)
                .unwrap()
                .systems
                .len()
        };
        let initial = systems(&mut app);
        // GI and post processing each call this installer on the same stock pass.
        for _ in 0..2 {
            Gpu3dPass::install_rt_scene(&mut app).unwrap();
            assert_eq!(features(&mut app), before);
            assert!(app.world().contains_resource::<automatic::Bridge>());
            assert_eq!(systems(&mut app), initial + 1);
        }
        let world = app.world_mut().unwrap();
        world.spawn(cube());
        world.spawn((
            crate::Camera::pbr_3d(),
            Transform::IDENTITY,
            crate::SsrSettings::default(),
        ));
        app.update_with_delta(nara_app::FixedTime::DEFAULT_TIMESTEP)
            .unwrap();
        assert!(!app.world().contains_resource::<ActiveRtScene>());
        assert!(Gpu3dPass::automatic_rt_scene_stats(app.world()).is_none());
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

    #[test]
    fn rows_skips_rebased_translation_that_overflows_f32() {
        let anchor = RtSceneAnchor([2.0e38, 0.0, 0.0]);
        let extreme = GlobalTransform::from(Transform::from_xyz(-2.0e38, 0.0, 0.0));
        assert!(rows(&extreme, anchor).is_none());
        let nearby = GlobalTransform::from(Transform::from_xyz(2.0e38, 1.0, -2.0));
        assert!(rows(&nearby, anchor).is_some());
    }
}
