use std::collections::HashSet;

use bytemuck::{Pod, Zeroable};
use nara_asset::image::ImageAsset;
use nara_core::{BoundingSphere, Mat3, Mat4, Vec3};
use nara_ecs::{Entity, World};
use nara_render_core::{
    MAX_VIEWS_PER_TARGET, RenderViewId,
    gpu::{RenderPassContext, WgpuRenderError},
};
use nara_scene::{
    components::ReflectionProbe3dSource,
    spatial::{Frustum, GlobalTransform3d, InheritedVisibility},
};

use crate::{EnvironmentMap, ReflectionProbe3d, resolve_image_product};

use super::{
    CachedQuery,
    ibl::{CacheKey, IblCache, IblSource, max_slots},
    scene::Scene,
};

pub(super) struct Environments {
    keys: HashSet<CacheKey>,
    sources: Vec<EnvironmentOwner>,
    probes: Vec<usize>,
    pub(super) bake_view: Option<RenderViewId>,
    pub(super) capacity_exceeded: bool,
}

enum EnvironmentOwner {
    Camera(RenderViewId),
    Probe(usize),
}

impl Environments {
    pub(super) fn new(scene: &Scene, device: &wgpu::Device) -> Self {
        let maximum = max_slots(device);
        let mut keys = HashSet::new();
        let mut sources = Vec::new();
        for &id in &scene.view_order {
            if let Some(source) = scene.camera_environment(id)
                && keys.insert(source.key())
            {
                sources.push(EnvironmentOwner::Camera(id));
            }
        }
        let capacity_exceeded = keys.len() > maximum;
        let mut probes = Vec::new();
        for (index, probe) in scene.probes.iter().enumerate() {
            let key = probe.source().key();
            if keys.contains(&key) {
                probes.push(index);
            } else if keys.len() < maximum {
                keys.insert(key);
                sources.push(EnvironmentOwner::Probe(index));
                probes.push(index);
            }
        }
        Self {
            keys,
            bake_view: scene.view_order.first().copied(),
            sources,
            probes,
            capacity_exceeded,
        }
    }

    pub(super) fn sources<'a>(&'a self, scene: &'a Scene) -> impl Iterator<Item = IblSource<'a>> {
        self.sources.iter().filter_map(|owner| match *owner {
            EnvironmentOwner::Camera(id) => scene.camera_environment(id),
            EnvironmentOwner::Probe(index) => Some(scene.probes[index].source()),
        })
    }

    pub(super) fn keys(&self) -> &HashSet<CacheKey> {
        &self.keys
    }

    pub(super) fn probes<'a>(
        &'a self,
        scene: &'a Scene,
    ) -> impl ExactSizeIterator<Item = &'a Probe> {
        self.probes.iter().map(|&index| &scene.probes[index])
    }
}

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
pub(super) struct ProbeData {
    // WGSL mat3x3 stores each column in a vec4-sized stride.
    world_to_box: [[f32; 4]; 3],
    center_blend: [f32; 4],
    array_layer: [u32; 4],
}

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
pub(super) struct ReflectionData {
    info: [u32; 4],
    camera_slots: [u32; MAX_VIEWS_PER_TARGET],
    first: ProbeData,
}

#[derive(Default)]
pub(super) struct ReflectionBuffer {
    bytes: Vec<u8>,
    empty: Option<wgpu::Buffer>,
    target: Option<wgpu::Buffer>,
}

impl ReflectionBuffer {
    pub(super) fn clear_target(&mut self) {
        self.target = None;
    }

    pub(super) fn upload(
        &mut self,
        context: &mut RenderPassContext<'_>,
        cache: &mut IblCache,
        scene: &Scene,
    ) -> Result<wgpu::Buffer, WgpuRenderError> {
        const LABEL: &str = "nara_3d_reflections";
        if let Some(buffer) = &self.target {
            return Ok(buffer.clone());
        }
        let environments = scene.environments(context.device);
        if environments.sources.is_empty() {
            // WebGPU zero-initializes buffers before their first read.
            return Ok(self
                .empty
                .get_or_insert_with(|| {
                    context.create_buffer(&wgpu::BufferDescriptor {
                        label: Some(LABEL),
                        size: size_of::<ReflectionData>() as u64,
                        usage: wgpu::BufferUsages::STORAGE,
                        mapped_at_creation: false,
                    })
                })
                .clone());
        }
        for source in environments.sources(scene) {
            if !cache.restore(context, source, environments.keys())? {
                return Err(WgpuRenderError::InvalidTarget(
                    "3D environment must be baked before shading",
                ));
            }
        }
        let probes = environments.probes(scene);
        let probe_count = u32::try_from(probes.len())
            .map_err(|_| WgpuRenderError::Capacity("3D reflection probes"))?;
        let table_size = size_of::<ProbeData>() as u64 * u64::from(probe_count.max(1));
        let size = (size_of::<ReflectionData>() - size_of::<ProbeData>()) as u64 + table_size;
        if size > context.device.limits().max_storage_buffer_binding_size {
            return Err(WgpuRenderError::Capacity("3D reflection probes"));
        }
        self.bytes.clear();
        self.bytes
            .try_reserve_exact(size as usize)
            .map_err(|_| WgpuRenderError::Capacity("3D reflection probes"))?;
        self.bytes
            .extend_from_slice(bytemuck::bytes_of(&[probe_count, 0, 0, 0]));
        let mut camera_slots = [0; MAX_VIEWS_PER_TARGET];
        for (&id, slot) in scene.view_order.iter().zip(&mut camera_slots) {
            if let Some(source) = scene.camera_environment(id) {
                *slot = baked_slot(cache, source)?;
            }
        }
        self.bytes
            .extend_from_slice(bytemuck::bytes_of(&camera_slots));
        for probe in probes {
            let slot = baked_slot(cache, probe.source())?;
            self.bytes
                .extend_from_slice(bytemuck::bytes_of(&probe.data(slot)));
        }
        if probe_count == 0 {
            self.bytes
                .extend_from_slice(bytemuck::bytes_of(&ProbeData::zeroed()));
        }
        let buffer = context.upload_buffer(LABEL, wgpu::BufferUsages::STORAGE, &self.bytes)?;
        self.target = Some(buffer.clone());
        Ok(buffer)
    }
}

fn baked_slot(cache: &mut IblCache, source: IblSource<'_>) -> Result<u32, WgpuRenderError> {
    cache.slot(source).ok_or(WgpuRenderError::InvalidTarget(
        "3D environment must be baked before shading",
    ))
}

pub(super) struct Probe {
    data: ProbeData,
    bounds: BoundingSphere,
    image: ProbeImage,
}

#[cfg(all(test, not(target_family = "wasm")))]
mod tests;

enum ProbeImage {
    Hdr(EnvironmentMap),
    Ldr(ImageAsset),
}

type RuntimeProbeQuery = (
    Entity,
    &'static GlobalTransform3d,
    &'static ReflectionProbe3d,
    Option<&'static InheritedVisibility>,
);
type CookedProbeQuery = (
    Entity,
    &'static GlobalTransform3d,
    &'static ReflectionProbe3dSource,
    Option<&'static ReflectionProbe3d>,
    Option<&'static InheritedVisibility>,
);

#[derive(Default)]
pub(super) struct ReflectionExtractor {
    runtime: CachedQuery<RuntimeProbeQuery>,
    cooked: CachedQuery<CookedProbeQuery>,
}

impl ReflectionExtractor {
    pub(super) fn capture(&mut self, world: &World, frusta: &[Frustum], probes: &mut Vec<Probe>) {
        let mut candidates = Vec::new();
        for (entity, transform, probe, visibility) in self.runtime.iter(world) {
            if visibility.is_none_or(|visibility| visibility.get())
                && let Some(value) = Probe::new(
                    transform.matrix(),
                    probe.half_extents,
                    probe.edge_blend,
                    || Some(ProbeImage::Hdr(probe.environment.clone())),
                )
                && frusta
                    .iter()
                    .any(|frustum| frustum.intersects_sphere(value.bounds))
            {
                candidates.push((probe.priority, entity, value));
            }
        }
        for (entity, transform, probe, runtime, visibility) in self.cooked.iter(world) {
            if runtime.is_none()
                && visibility.is_none_or(|visibility| visibility.get())
                && let Some(value) = Probe::new(
                    transform.matrix(),
                    probe.half_extents,
                    probe.edge_blend,
                    || {
                        resolve_image_product(world, probe.image)
                            .cloned()
                            .map(ProbeImage::Ldr)
                    },
                )
                && frusta
                    .iter()
                    .any(|frustum| frustum.intersects_sphere(value.bounds))
            {
                candidates.push((probe.priority, entity, value));
            }
        }
        candidates.sort_unstable_by(|(a_priority, a_entity, a), (b_priority, b_entity, b)| {
            b_priority
                .cmp(a_priority)
                .then_with(|| a.bounds.radius().total_cmp(&b.bounds.radius()))
                .then_with(|| a_entity.index().cmp(&b_entity.index()))
        });
        probes.extend(candidates.into_iter().map(|(_, _, probe)| probe));
    }
}

impl Probe {
    #[cfg(all(test, not(target_family = "wasm")))]
    pub(super) fn capture(world: &World, frusta: &[Frustum], probes: &mut Vec<Self>) {
        probes.clear();
        ReflectionExtractor::default().capture(world, frusta, probes);
    }

    fn new(
        transform: Mat4,
        extents: Vec3,
        blend: f32,
        image: impl FnOnce() -> Option<ProbeImage>,
    ) -> Option<Self> {
        if !extents.is_finite() || extents.min_element() <= 0.0 || !blend.is_finite() {
            return None;
        }
        let box_to_world = transform * Mat4::from_scale(extents);
        let center = box_to_world.w_axis.truncate();
        let axes = Mat3::from_mat4(box_to_world);
        let determinant = axes.determinant();
        if !determinant.is_finite() || determinant == 0.0 {
            return None;
        }
        let world_to_box = axes.try_inverse()?;
        let [x, y, z] = [axes.x_axis, axes.y_axis, axes.z_axis].map(|axis| axis.as_dvec3());
        // Opposite corners have equal radii. Four corners cover every affine image of the box.
        let radius = [x + y + z, x - y - z, x - y + z, x + y - z]
            .map(|corner| corner.length())
            .into_iter()
            .fold(0.0, f64::max);
        let mut rounded = radius as f32;
        if f64::from(rounded) < radius {
            rounded = rounded.next_up();
        }
        Some(Self {
            data: ProbeData {
                world_to_box: world_to_box
                    .to_cols_array_2d()
                    .map(|[x, y, z]| [x, y, z, 0.0]),
                center_blend: center.extend(blend.clamp(0.0, 1.0)).to_array(),
                array_layer: [0; 4],
            },
            bounds: BoundingSphere::new(center, rounded)?,
            image: image()?,
        })
    }

    pub(super) fn source(&self) -> IblSource<'_> {
        match &self.image {
            ProbeImage::Hdr(map) => IblSource::Hdr(map),
            ProbeImage::Ldr(image) => IblSource::Ldr(image),
        }
    }

    pub(super) const fn bounds(&self) -> (Vec3, f32) {
        (self.bounds.center(), self.bounds.radius())
    }

    pub(super) fn data(&self, array_layer: u32) -> ProbeData {
        let mut data = self.data;
        data.array_layer[0] = array_layer;
        data
    }
}
