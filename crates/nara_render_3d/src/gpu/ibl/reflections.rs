use crate::gpu::bindings;
use crate::gpu::{GpuResult, Required};
use std::{collections::HashSet, mem::size_of};

use bytemuck::{Pod, Zeroable};
use nara_asset::image::ImageAsset;
use nara_core::{BoundingSphere, Mat3, Mat4, Vec3};
use nara_ecs::{CachedQuery, EntityRef, World};
use nara_render_core::{
    MAX_VIEWS_PER_TARGET, RenderFramePacket, RenderViewId,
    gpu::{RenderPassContext, WgpuRenderError},
};
use nara_render_data::RenderLayers;
use nara_render_data_3d::ReflectionCapture3d;
use nara_scene::{components::ReflectionProbe3dSource, spatial::GlobalTransform};

use super::{
    CaptureRequest, IblRenderer, IblSource, RadianceMap,
    cache::{CacheKey, IblCache, max_slots},
};
use nara_render_data_3d::{clusters::CELLS, light_extraction::visible, resolve_image_product};

use crate::ReflectionProbe3d;

mod ambient;
mod capture;
mod irradiance;

use ambient::CUBES_PER_VIEW;
pub(in crate::gpu) use ambient::{AmbientCube, AmbientExtractor, AmbientGridIssues};
use capture::CaptureDomains;
pub(super) use capture::ProbeCapture;
pub(in crate::gpu) use irradiance::{IrradianceExtractor, IrradianceProbe};

const DIFFUSE_CANDIDATES: usize = 8;
const DIFFUSE_OVERFLOW: u32 = 1 << 31;
const MAX_PROBE_BYTES: usize = 16 * 1024 * 1024;

/// Admitted environment sources and reflection probes for a captured scene.
pub(in crate::gpu) struct Environments {
    keys: HashSet<CacheKey>,
    sources: Vec<EnvironmentOwner>,
    probes: Vec<Probe>,
    pub(in crate::gpu) bake_view: Option<RenderViewId>,
    capacity_exceeded: bool,
}

enum EnvironmentOwner {
    Camera(RenderViewId),
    Probe(usize),
}

impl Environments {
    pub(in crate::gpu) fn new<'a>(
        view_order: &[RenderViewId],
        reflection_probes: &[Probe],
        camera_environment: impl Fn(RenderViewId) -> Option<IblSource<'a>>,
        device: &wgpu::Device,
        ibl: Option<&IblRenderer>,
    ) -> Self {
        Self::admit(
            view_order,
            reflection_probes,
            camera_environment,
            max_slots(device),
            ibl.map(|renderer| &renderer.cache),
        )
    }

    fn admit<'a>(
        view_order: &[RenderViewId],
        reflection_probes: &[Probe],
        camera_environment: impl Fn(RenderViewId) -> Option<IblSource<'a>>,
        maximum: usize,
        ibl: Option<&IblCache>,
    ) -> Self {
        let mut keys = HashSet::new();
        let mut sources = Vec::new();
        for &id in view_order {
            if let Some(IblSource::Atmospheric(sky)) = camera_environment(id) {
                sky.select(ibl);
            }
            if let Some(source) = camera_environment(id)
                && keys.insert(source.key())
            {
                sources.push(EnvironmentOwner::Camera(id));
            }
        }
        let capacity_exceeded = keys.len() > maximum;
        let mut probes = Vec::new();
        for probe in reflection_probes {
            if let Some(request) = probe.capture_request()
                && !ibl.is_some_and(|ibl| ibl.has_capture(request.key()))
                && IblCache::plan_capture(ibl, request).is_none()
            {
                continue;
            }
            let key = probe.key();
            if !keys.contains(&key) {
                if keys.len() >= maximum {
                    continue;
                }
                keys.insert(key);
                if probe.source().is_some() {
                    sources.push(EnvironmentOwner::Probe(probes.len()));
                }
            }
            probes.push(probe.clone());
        }
        Self {
            keys,
            bake_view: view_order.first().copied(),
            sources,
            probes,
            capacity_exceeded,
        }
    }

    pub(in crate::gpu) fn needs_bake<'a>(
        &'a self,
        view: RenderViewId,
        renderer: Option<&IblRenderer>,
        camera: impl Fn(RenderViewId) -> Option<IblSource<'a>>,
    ) -> GpuResult<bool> {
        if self.capacity_exceeded {
            return Err(WgpuRenderError::Capacity(
                "3D camera environment cube array",
            ));
        }
        Ok(self.bake_view == Some(view)
            && self
                .sources(camera)
                .any(|source| renderer.is_none_or(|ibl| ibl.cache.needs_bake(source))))
    }

    pub(super) fn sources<'a>(
        &'a self,
        camera_environment: impl Fn(RenderViewId) -> Option<IblSource<'a>>,
    ) -> impl Iterator<Item = IblSource<'a>> {
        self.sources.iter().filter_map(move |owner| match *owner {
            EnvironmentOwner::Camera(id) => camera_environment(id),
            EnvironmentOwner::Probe(index) => self.probes[index].source(),
        })
    }

    pub(super) fn keys(&self) -> &HashSet<CacheKey> {
        &self.keys
    }

    pub(in crate::gpu) fn probes(&self) -> impl ExactSizeIterator<Item = &Probe> + Clone {
        self.probes.iter()
    }

    pub(super) fn captures(&self) -> impl Iterator<Item = CaptureRequest> + Clone + '_ {
        self.probes().filter_map(Probe::capture_request)
    }

    pub(super) fn ready_probes<'a>(
        &'a self,
        ibl: &'a IblCache,
    ) -> impl Iterator<Item = &'a Probe> + Clone {
        self.probes().filter(|probe| {
            probe
                .capture_request()
                .is_none_or(|capture| ibl.capture_slot(capture.key()).is_some())
        })
    }
}

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
struct ReflectionProbeData {
    // WGSL mat3x3 stores each column in a vec4-sized stride.
    world_to_box: [[f32; 4]; 3],
    center_blend: [f32; 4],
    // Cube array layer and the bitmask of views that can sample this probe.
    array_layer: [u32; 4],
}

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
struct ProbeHeader {
    reflection_count: u32,
    // Offsets into the shared vec4u array are in 16-byte words.
    irradiance_offset: u32,
    irradiance_count: u32,
    irradiance_views: u32,
    camera_slots: [u32; MAX_VIEWS_PER_TARGET],
    irradiance_clusters: [u32; MAX_VIEWS_PER_TARGET],
    ambient_cubes: [u32; MAX_VIEWS_PER_TARGET],
}

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
pub(in crate::gpu) struct ProbeBufferLayout {
    header: ProbeHeader,
    first_word: [u32; 4],
}

#[derive(Clone)]
pub(in crate::gpu) struct ProbeBinding {
    buffer: wgpu::Buffer,
    size: u64,
}

impl ProbeBinding {
    pub(in crate::gpu) fn resource(&self) -> wgpu::BindingResource<'_> {
        wgpu::BindingResource::Buffer(wgpu::BufferBinding {
            buffer: &self.buffer,
            offset: 0,
            size: wgpu::BufferSize::new(self.size),
        })
    }
}

pub(in crate::gpu) struct ProbeInputs<'a> {
    pub(in crate::gpu) environments: &'a Environments,
    pub(in crate::gpu) view_order: &'a [RenderViewId],
    pub(in crate::gpu) irradiance_probes: &'a [IrradianceProbe],
    pub(in crate::gpu) ambient_cubes: &'a [AmbientCube],
    pub(in crate::gpu) origins: &'a [Vec3],
    pub(in crate::gpu) grids: &'a [(usize, crate::gpu::clusters::RelativeGrid)],
}

#[derive(Default)]
pub(super) struct ProbeBuffer {
    bytes: Vec<u8>,
    empty: Option<ProbeBinding>,
    target: Option<ProbeBinding>,
    candidates: Vec<[u32; DIFFUSE_CANDIDATES]>,
    pub(super) ambient_counts: [usize; MAX_VIEWS_PER_TARGET],
    pub(super) ambient_dropped: u32,
}

impl ProbeBuffer {
    pub(super) fn clear_target(&mut self) {
        self.target = None;
        self.ambient_counts.fill(0);
        self.ambient_dropped = 0;
    }

    pub(super) fn empty(&mut self, context: &mut RenderPassContext<'_>) -> ProbeBinding {
        // WebGPU zero-initializes buffers before their first read.
        self.empty
            .get_or_insert_with(|| {
                let size = size_of::<ProbeBufferLayout>() as u64;
                ProbeBinding {
                    buffer: bindings::buffer(
                        context,
                        "nara_3d_empty_probes",
                        size,
                        wgpu::BufferUsages::STORAGE,
                    ),
                    size,
                }
            })
            .clone()
    }

    pub(super) fn upload<'a>(
        &mut self,
        context: &mut RenderPassContext<'_>,
        cache: &mut IblCache,
        inputs: ProbeInputs<'a>,
        camera_environment: impl Fn(RenderViewId) -> Option<IblSource<'a>>,
    ) -> GpuResult<ProbeBinding> {
        const LABEL: &str = "nara_3d_probes";
        const HEADER_SIZE: usize = size_of::<ProbeHeader>();
        const REFLECTION_STRIDE: usize = size_of::<ReflectionProbeData>();
        const WORD_SIZE: usize = size_of::<[u32; 4]>();
        if let Some(binding) = &self.target {
            return Ok(binding.clone());
        }
        let ProbeInputs {
            environments,
            view_order,
            irradiance_probes,
            ambient_cubes,
            grids,
            origins,
        } = inputs;
        let reflection_count = environments.ready_probes(cache).count();
        if environments.sources.is_empty()
            && reflection_count == 0
            && irradiance_probes.is_empty()
            && ambient_cubes.is_empty()
        {
            return Ok(self.empty(context));
        }
        let limits = context.device.limits();
        let limit = (limits
            .max_storage_buffer_binding_size
            .min(limits.max_buffer_size) as usize)
            .min(MAX_PROBE_BYTES);
        // Preserve the world-space records consumed by water. Only the center
        // varies per view, so share inverse axes, capture offsets and SH terms.
        let center_bytes = origins.len() * WORD_SIZE;
        let reflection_bytes = reflection_count
            .checked_mul(REFLECTION_STRIDE + center_bytes)
            .filter(|&size| size <= limit.saturating_sub(HEADER_SIZE))
            .ok_or(WgpuRenderError::Capacity("3D reflection probes"))?;
        let irradiance_start = HEADER_SIZE + reflection_bytes;
        let cluster_bytes = size_of::<[u32; DIFFUSE_CANDIDATES]>() * CELLS;
        let max_irradiance = (limit - irradiance_start).saturating_sub(grids.len() * cluster_bytes)
            / (IrradianceProbe::STRIDE + center_bytes);
        let selected_indices = select_irradiance_probes(irradiance_probes, max_irradiance);
        let irradiance_count = selected_indices.len();
        let size = (irradiance_start + irradiance_count * (IrradianceProbe::STRIDE + center_bytes))
            .max(size_of::<ProbeBufferLayout>());
        if size > limit {
            return Err(WgpuRenderError::Capacity(LABEL));
        }
        for source in environments.sources(&camera_environment) {
            if !cache.restore(context, source, environments.keys())? {
                return Err(WgpuRenderError::InvalidTarget(
                    "3D environment must be baked before shading",
                ));
            }
        }
        let mut header = ProbeHeader {
            reflection_count: reflection_count as u32,
            irradiance_offset: (reflection_count * REFLECTION_STRIDE / WORD_SIZE) as u32,
            irradiance_count: irradiance_count as u32,
            irradiance_views: selected_indices
                .iter()
                .fold(0, |mask, &index| mask | irradiance_probes[index].views()),
            camera_slots: [0; MAX_VIEWS_PER_TARGET],
            ..ProbeHeader::zeroed()
        };
        for (&id, slot) in view_order.iter().zip(&mut header.camera_slots) {
            if let Some(source) = camera_environment(id) {
                *slot = baked_slot(cache, context.frame, source)?;
            }
        }
        self.bytes.clear();
        self.bytes
            .try_reserve_exact(size)
            .map_err(|_| WgpuRenderError::Capacity(LABEL))?;
        self.bytes.extend_from_slice(bytemuck::bytes_of(&header));
        for probe in environments.probes() {
            let data = match probe.dynamic_capture() {
                Some(capture) => {
                    let Some((slot, captured_origin)) = cache.capture_slot(capture.request().key())
                    else {
                        continue;
                    };
                    probe.captured_data(slot, capture, captured_origin)
                }
                None => probe.data(baked_slot(
                    cache,
                    context.frame,
                    probe.source().required("missing 3D probe source")?,
                )?),
            };
            self.bytes.extend_from_slice(bytemuck::bytes_of(&data));
        }
        for &index in &selected_indices {
            self.bytes
                .extend_from_slice(irradiance_probes[index].bytes());
        }
        for &origin in origins {
            for center in environments
                .ready_probes(cache)
                .map(|probe| probe.bounds().0)
                .chain(
                    selected_indices
                        .iter()
                        .map(|&i| irradiance_probes[i].bounds.center()),
                )
            {
                self.bytes
                    .extend_from_slice(bytemuck::bytes_of(&relative_point(center, origin)));
            }
        }
        for (view, grid) in grids {
            let view_mask = 1 << view;
            if header.irradiance_views & view_mask == 0 || self.bytes.len() + cluster_bytes > limit
            {
                continue;
            }
            header.irradiance_clusters[*view] =
                1 + ((self.bytes.len() - HEADER_SIZE) / WORD_SIZE) as u32;
            self.candidates.clear();
            self.candidates.resize(CELLS, [0; DIFFUSE_CANDIDATES]);
            for (index, &selected) in selected_indices.iter().enumerate() {
                let probe = &irradiance_probes[selected];
                if probe.views() & view_mask != 0
                    && let Some(span) = grid.sphere(probe.bounds.center(), probe.bounds.radius())
                {
                    for cell in span.cells() {
                        if let Some(entry) =
                            self.candidates[cell].iter_mut().find(|entry| **entry == 0)
                        {
                            *entry = index as u32 + 1;
                        } else {
                            self.candidates[cell][0] |= DIFFUSE_OVERFLOW;
                        }
                    }
                }
            }
            self.bytes
                .extend_from_slice(bytemuck::cast_slice(&self.candidates));
        }
        let mut tables = [[0u32; CUBES_PER_VIEW]; MAX_VIEWS_PER_TARGET];
        let table_bytes = size_of_val(&tables);
        for cube in ambient_cubes {
            let headers = cube.views.count_ones() as usize;
            let input_size =
                AmbientCube::byte_size(cube.words.len()) + (headers - 1) * 3 * WORD_SIZE;
            if self.bytes.len() + input_size + table_bytes > limit {
                self.ambient_dropped |= cube.views;
                continue;
            }
            let base = (self.bytes.len() - HEADER_SIZE) / WORD_SIZE;
            let [x, y, z] = cube.resolution;
            let words = [x, y, z, (base + headers * 3) as u32];
            for (i, table) in tables
                .iter_mut()
                .enumerate()
                .filter(|(i, _)| cube.views & (1 << i) != 0)
            {
                table[self.ambient_counts[i]] =
                    ((self.bytes.len() - HEADER_SIZE) / WORD_SIZE) as u32 + 1;
                self.ambient_counts[i] += 1;
                for bound in [cube.bounds.min(), cube.bounds.max()] {
                    self.bytes
                        .extend_from_slice(bytemuck::bytes_of(&relative_point(bound, origins[i])));
                }
                self.bytes.extend_from_slice(bytemuck::bytes_of(&words));
            }
            self.bytes
                .extend_from_slice(bytemuck::cast_slice(&cube.words));
            self.bytes
                .resize(HEADER_SIZE + (base * WORD_SIZE) + input_size, 0);
        }
        for (i, table) in tables
            .iter()
            .enumerate()
            .filter(|(i, _)| self.ambient_counts[*i] != 0)
        {
            header.ambient_cubes[i] = 1 + ((self.bytes.len() - HEADER_SIZE) / WORD_SIZE) as u32;
            self.bytes.extend_from_slice(bytemuck::bytes_of(table));
        }
        self.bytes[..HEADER_SIZE].copy_from_slice(bytemuck::bytes_of(&header));
        self.bytes.resize(self.bytes.len().max(size), 0);
        let buffer = context.upload_buffer(LABEL, wgpu::BufferUsages::STORAGE, &self.bytes)?;
        let binding = ProbeBinding {
            buffer,
            size: self.bytes.len() as u64,
        };
        self.target = Some(binding.clone());
        Ok(binding)
    }
}

fn relative_point(point: Vec3, origin: Vec3) -> [f32; 4] {
    (point.as_dvec3() - origin.as_dvec3())
        .as_vec3()
        .extend(0.)
        .to_array()
}

/// Preserves priority ordering while preventing one view's many probes from starving another
/// lit view on the same target when storage buffer capacity truncates the list.
fn select_irradiance_probes(probes: &[IrradianceProbe], max_count: usize) -> Vec<usize> {
    if probes.len() <= max_count {
        return (0..probes.len()).collect();
    }
    if max_count == 0 {
        return Vec::new();
    }
    let mut selected = Vec::with_capacity(max_count);
    let mut chosen = vec![false; probes.len()];
    let mut covered_views = 0u32;
    for (index, probe) in probes.iter().enumerate() {
        let uncovered = probe.views() & !covered_views;
        if uncovered != 0 {
            selected.push(index);
            chosen[index] = true;
            covered_views |= probe.views();
            if selected.len() == max_count {
                break;
            }
        }
    }
    if selected.len() < max_count {
        for (index, &picked) in chosen.iter().enumerate() {
            if !picked {
                selected.push(index);
                if selected.len() == max_count {
                    break;
                }
            }
        }
    }
    selected.sort_unstable();
    selected
}

fn baked_slot(
    cache: &mut IblCache,
    frame: &RenderFramePacket,
    source: IblSource<'_>,
) -> GpuResult<u32> {
    cache
        .slot(frame, source)
        .required("3D environment must be baked before shading")
}

#[derive(Clone)]
pub(in crate::gpu) struct Probe {
    data: ReflectionProbeData,
    bounds: BoundingSphere,
    image: ProbeImage,
}

#[cfg(test)]
#[path = "../../../tests/unit/gpu/passes/reflections.rs"]
mod tests;

#[cfg(all(test, not(target_family = "wasm")))]
pub(crate) use tests::capture_cache_restarts_both_modes_on_a_domain_change_and_retries;

#[derive(Clone)]
enum ProbeImage {
    Hdr(RadianceMap),
    Ldr(ImageAsset),
    Capture(ProbeCapture),
}

type RuntimeProbeQuery = (
    EntityRef<'static>,
    &'static GlobalTransform,
    &'static ReflectionProbe3d,
);
type CookedProbeQuery = (
    EntityRef<'static>,
    &'static GlobalTransform,
    &'static ReflectionProbe3dSource,
);

#[derive(Default)]
pub(in crate::gpu) struct ReflectionExtractor {
    runtime: CachedQuery<RuntimeProbeQuery>,
    cooked: CachedQuery<CookedProbeQuery>,
    capture_domains: CaptureDomains,
}

impl ReflectionExtractor {
    /// Select probe LOD origins across all targets before planning any individual view.
    pub(in crate::gpu) fn capture_lods(
        &mut self,
        world: &World,
        frames: &[&RenderFramePacket],
        mut ibl: Option<&mut IblRenderer>,
        lods: &mut Vec<(CaptureRequest, Vec3)>,
    ) {
        // Even invisible probes must lose pending and completed cubes on a domain change.
        self.capture_domains.sync(
            world,
            ibl.as_deref_mut().map(|renderer| &mut renderer.cache),
        );
        if world.component_id::<ReflectionCapture3d>().is_none() {
            return;
        }
        let views = frames
            .iter()
            .flat_map(|frame| frame.views())
            .filter_map(|view| {
                let camera = crate::gpu::scene::ViewGeometry::new(view.mapping_3d()?)?;
                let position = world
                    .get::<GlobalTransform>(view.camera_entity)
                    .map(GlobalTransform::translation);
                let jitter = world
                    .get::<crate::TemporalJitter3d>(view.camera_entity)
                    .copied();
                let frustum = crate::gpu::batch::RelativeViewCull::new(
                    camera,
                    view.viewport,
                    position,
                    jitter,
                )?;
                let layers = RenderLayers::from_mask(view.view_layers);
                // This pass plans captures across all targets and only needs their combined admission.
                Some((1, layers, frustum))
            });
        let mut probes = Vec::new();
        self.capture(world, views, &mut probes);
        lods.extend(
            IblRenderer::planned_captures(ibl.as_deref(), probes.iter())
                .map(|(request, origin, _)| (request, origin)),
        );
    }

    pub(in crate::gpu) fn capture(
        &mut self,
        world: &World,
        views: impl Iterator<Item = (u32, RenderLayers, crate::gpu::batch::RelativeViewCull)> + Clone,
        probes: &mut Vec<Probe>,
    ) {
        let mut candidates = Vec::new();
        for (entity, transform, probe) in self.runtime.iter(world) {
            if let Some(value) = Probe::new(
                world,
                (entity, transform),
                (probe.half_extents, probe.edge_blend),
                views.clone(),
                || {
                    let map = probe.environment.as_ref()?;
                    map.radiance()
                        .cloned()
                        .map(ProbeImage::Hdr)
                        .or_else(|| map.image(world).cloned().map(ProbeImage::Ldr))
                },
            ) {
                candidates.push((probe.priority, entity.id(), value));
            }
        }
        for (entity, transform, probe) in self.cooked.iter(world) {
            if !entity.contains::<ReflectionProbe3d>()
                && let Some(value) = Probe::new(
                    world,
                    (entity, transform),
                    (probe.half_extents, probe.edge_blend),
                    views.clone(),
                    || {
                        resolve_image_product(world, probe.image)
                            .filter(|image| crate::EnvironmentMap::is_valid_image(image))
                            .cloned()
                            .map(ProbeImage::Ldr)
                    },
                )
            {
                candidates.push((probe.priority, entity.id(), value));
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
    fn new(
        world: &World,
        (entity, transform): (EntityRef<'_>, &GlobalTransform),
        (extents, blend): (Vec3, f32),
        views: impl Iterator<Item = (u32, RenderLayers, crate::gpu::batch::RelativeViewCull)>,
        static_image: impl FnOnce() -> Option<ProbeImage>,
    ) -> Option<Self> {
        if !blend.is_finite() || !visible(&entity) {
            return None;
        }
        let transform = GlobalTransform::from_affine(crate::gpu::presentation_pose(
            world,
            entity.id(),
            transform,
        ));
        let ProbeBox {
            world_to_box,
            bounds,
        } = ProbeBox::new(transform.matrix(), extents)?;
        let layers = entity.get::<RenderLayers>().copied().unwrap_or_default();
        let view_mask = views.fold(0, |mask, (bit, view_layers, frustum)| {
            if layers.intersects(view_layers) && frustum.intersects_sphere(bounds) {
                mask | bit
            } else {
                mask
            }
        });
        if view_mask == 0 {
            return None;
        }
        let image = ProbeCapture::new(
            world,
            entity.id(),
            transform.translation(),
            entity.get::<ReflectionCapture3d>(),
        )
        .map(ProbeImage::Capture)
        .or_else(static_image)?;
        Some(Self {
            data: ReflectionProbeData {
                world_to_box: world_to_box
                    .to_cols_array_2d()
                    .map(|[x, y, z]| [x, y, z, 0.0]),
                center_blend: bounds.center().extend(blend.clamp(0.0, 1.0)).to_array(),
                array_layer: [0, view_mask, 0, 0],
            },
            bounds,
            image,
        })
    }

    fn key(&self) -> CacheKey {
        match &self.image {
            ProbeImage::Hdr(map) => IblSource::Hdr(map).key(),
            ProbeImage::Ldr(image) => IblSource::Ldr(image).key(),
            ProbeImage::Capture(capture) => CacheKey::Capture(capture.request().key()),
        }
    }

    fn source(&self) -> Option<IblSource<'_>> {
        match &self.image {
            ProbeImage::Hdr(map) => Some(IblSource::Hdr(map)),
            ProbeImage::Ldr(image) => Some(IblSource::Ldr(image)),
            ProbeImage::Capture(_) => None,
        }
    }

    pub(in crate::gpu) fn capture_request(&self) -> Option<CaptureRequest> {
        self.dynamic_capture().map(ProbeCapture::request)
    }

    pub(super) fn dynamic_capture(&self) -> Option<ProbeCapture> {
        match self.image {
            ProbeImage::Capture(capture) => Some(capture),
            _ => None,
        }
    }

    pub(in crate::gpu) const fn bounds(&self) -> (Vec3, f32) {
        (self.bounds.center(), self.bounds.radius())
    }

    pub(in crate::gpu) const fn views(&self) -> u32 {
        self.data.array_layer[1]
    }

    fn data(&self, array_layer: u32) -> ReflectionProbeData {
        let mut data = self.data;
        data.array_layer[0] = array_layer;
        data
    }

    fn captured_data(
        &self,
        array_layer: u32,
        capture: ProbeCapture,
        captured_origin: [f64; 3],
    ) -> ReflectionProbeData {
        let mut data = self.data(array_layer);
        let current_origin = capture.request().absolute_origin();
        for ((column, captured), current) in data
            .world_to_box
            .iter_mut()
            .zip(captured_origin)
            .zip(current_origin)
        {
            column[3] = (captured - current) as f32;
        }
        data
    }
}

struct ProbeBox {
    world_to_box: Mat3,
    bounds: BoundingSphere,
}

impl ProbeBox {
    fn new(transform: Mat4, extents: Vec3) -> Option<Self> {
        if !extents.is_finite() || extents.min_element() <= 0.0 {
            return None;
        }
        let box_to_world = transform * Mat4::from_scale(extents);
        let center = box_to_world.w_axis.truncate();
        let axes = Mat3::from_mat4(box_to_world);
        let world_to_box = crate::ObbInverseAxes::new(axes)?.0;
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
            world_to_box,
            bounds: BoundingSphere::new(center, rounded)?,
        })
    }
}
