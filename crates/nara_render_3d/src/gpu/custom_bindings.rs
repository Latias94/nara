use crate::gpu::bindings;
use crate::gpu::{GpuResult, Required};
use std::{
    collections::{HashMap, hash_map::Entry},
    sync::Arc,
};

use super::instances::MaterialId;
use nara_asset::{Handle, RenderImage2d, image::SamplerDescriptor};
use nara_pbr_shader::{Material3dBindingKind, Material3dResourceLayout};
use nara_render_core::{
    RenderTarget, RenderViewId,
    gpu::{GpuAllocationId, GraphTexture, PhysicalImageRevision, RenderPassContext},
};

use crate::{
    MaterialBindingError, ShaderMaterial3d,
    material::{CustomResource, binding_kind_name},
};

use super::{
    DeviceData,
    instances::{Draw, Material},
    material::ImageBindings,
    pipeline::{DrawPipeline, PassPipeline},
};

pub(super) type SceneColorViews<'a> = (Option<GraphTexture<'a>>, Option<GraphTexture<'a>>);

impl DeviceData {
    pub(super) fn material_pipeline(
        &mut self,
        context: &mut RenderPassContext<'_>,
        kind: PassPipeline,
        draw: &Draw,
        (material, bindless): (&Material, bool),
        (snapshot, mips): SceneColorViews<'_>,
        frame: u64,
    ) -> GpuResult<(DrawPipeline, Option<wgpu::BindGroup>)> {
        // Resolve the layout before selecting either shader or bindings. FullPbr requires
        // a compute-packed scalar array, even for an otherwise empty material.
        let (tier, custom) = material_layout(
            material.tier(),
            material.custom.is_some(),
            context
                .gpu_context()
                .capabilities()
                .supports_compute_storage_textures(),
        );
        if tier == nara_pbr_shader::MaterialLayoutTier::FullPbr
            && draw.route.stock_transmission
            && matches!(kind, PassPipeline::Mesh(..))
            && let Some(mips) = mips
        {
            let prepared = self.pipelines.transmission(kind, frame)?;
            let target = context.frame.temporal_target();
            let group = prepared.layout.as_ref().map(|layout| {
                self.custom_bindings.cached_group(
                    context,
                    layout,
                    vec![(2, BoundResource::Texture(mips.target.view.clone()))],
                    frame,
                    true,
                    GroupDependencies {
                        owner: Some(target),
                        scene_color: mips.allocation_id,
                        images: Vec::new(),
                        sampled_images: Vec::new(),
                    },
                )
            });
            return Ok((prepared, group));
        }
        let prepared =
            self.pipelines
                .draw(kind, &draw.material_id, (tier, custom, bindless), frame)?;
        let group = self
            .pipelines
            .selected_resources(&draw.material_id)
            .zip(prepared.layout.as_ref())
            .map(|(resources, layout)| {
                self.custom_bindings.group(
                    context,
                    layout,
                    resources,
                    snapshot,
                    &draw.material_id,
                    self.pipelines.selected_parameters(&draw.material_id),
                    prepared.previous_parameters,
                    frame,
                )
            })
            .transpose()?;
        Ok((prepared, group))
    }
}

/// Group 3 binding identity. Parameter values belong to persistent draw slots.
#[derive(PartialEq, Eq, Hash)]
pub(super) struct PreparedResourceKey {
    layout: Material3dResourceLayout,
    uniform_size: Option<u64>,
    resources: [u8; 32],
}

impl PreparedResourceKey {
    pub(super) fn new(material: &ShaderMaterial3d) -> Self {
        Self {
            layout: material.resource_layout().clone(),
            uniform_size: uniform_size(material.resource_layout(), material),
            resources: material.resource_digest(),
        }
    }
}

fn uniform_size(layout: &Material3dResourceLayout, material: &ShaderMaterial3d) -> Option<u64> {
    layout.uniform_size()?;
    material.uniform_data().map(|bytes| bytes.len() as u64)
}

/// Immutable resources retained by an admitted material, including during cache eviction.
pub(super) struct PreparedResources {
    key: Arc<PreparedResourceKey>,
    entries: Vec<(u32, BoundResource)>,
    scene_color_slot: Option<usize>,
    frame_images: Vec<(usize, Handle<RenderImage2d>)>,
    sampled_images: Vec<(GpuAllocationId, PhysicalImageRevision)>,
}

impl PreparedResources {
    pub(super) fn hash_shadow_resources(&self, state: &mut impl std::hash::Hasher) {
        use std::hash::Hash;
        self.key.hash(state);
        self.sampled_images.hash(state);
    }

    pub(super) fn key(&self) -> &Arc<PreparedResourceKey> {
        &self.key
    }

    pub(super) fn is_live(&self) -> bool {
        self.sampled_images.iter().all(|(id, _)| id.is_live())
    }

    pub(super) fn keep_alive(
        &self,
        context: &mut RenderPassContext<'_>,
        images: &mut ImageBindings,
        material: &ShaderMaterial3d,
        frame: u64,
    ) {
        if !self.is_live() {
            return;
        }
        for entry in material.resource_layout().bindings() {
            let Some(resource) = material.resource(entry.binding) else {
                continue;
            };
            match resource {
                CustomResource::Storage { digest, .. } => {
                    images.touch_custom_storage(*digest, frame);
                }
                CustomResource::Texture {
                    source: nara_asset::TextureRef::Image(slot),
                    resident,
                } => {
                    if let Some(image) = slot.inline_asset().map(Arc::as_ref).or(resident.as_ref())
                    {
                        let _ = images.view_with_residency(context, image);
                    }
                }
                CustomResource::ImageArray(layers) => {
                    let _ = context.sampled_image_array_with_residency(layers);
                }
                CustomResource::Texture {
                    source: nara_asset::TextureRef::RenderTarget(_),
                    ..
                }
                | CustomResource::Sampler(_) => {}
            }
        }
    }

    pub(super) fn matches(
        &self,
        layout: &Material3dResourceLayout,
        material: &ShaderMaterial3d,
    ) -> bool {
        self.is_live()
            && self.key.layout == *layout
            && self.key.uniform_size == uniform_size(layout, material)
            && self.key.resources == material.resource_digest()
    }

    pub(super) fn prepare(
        context: &mut RenderPassContext<'_>,
        images: &mut ImageBindings,
        material: &ShaderMaterial3d,
        key: Arc<PreparedResourceKey>,
        frame: u64,
    ) -> GpuResult<Self> {
        material.validate_resources()?;
        let limits = context.device.limits();
        let mut entries = Vec::with_capacity(material.resource_layout().bindings().len());
        let mut scene_color_slot = None;
        let mut frame_images = Vec::new();
        let mut sampled_images = Vec::new();
        for entry in material.resource_layout().bindings() {
            let binding = entry.binding;
            let missing = || MaterialBindingError::Missing {
                binding,
                kind: binding_kind_name(entry.kind),
            };
            let resource = match entry.kind {
                Material3dBindingKind::Uniform { min_size: size } => {
                    let limit = limits
                        .max_uniform_buffer_binding_size
                        .min(limits.max_buffer_size);
                    if size > limit {
                        return Err(MaterialBindingError::BufferLimit {
                            binding,
                            size,
                            limit,
                        }
                        .into());
                    }
                    continue;
                }
                Material3dBindingKind::SceneColorImage => {
                    // Depth and shadow coverage may run before the snapshot is available.
                    scene_color_slot = Some(entries.len());
                    BoundResource::Texture(context.white_image()?)
                }
                Material3dBindingKind::SceneColorSampler => {
                    BoundResource::Sampler(context.image_sampler(SamplerDescriptor::LINEAR_CLAMP))
                }
                _ => match material.resource(binding).ok_or_else(missing)? {
                    CustomResource::Storage { bytes, digest } => BoundResource::Buffer(
                        images.custom_storage(context, (bytes, *digest), frame)?,
                    ),
                    CustomResource::Texture { source, resident } => match source {
                        nara_asset::TextureRef::RenderTarget(target) => {
                            frame_images.push((entries.len(), *target));
                            BoundResource::Texture(context.white_image()?)
                        }
                        nara_asset::TextureRef::Image(slot) => {
                            let image = slot
                                .inline_asset()
                                .map(Arc::as_ref)
                                .or(resident.as_ref())
                                .ok_or_else(missing)?;
                            let extent = image.extent();
                            if extent.width.max(extent.height) > limits.max_texture_dimension_2d {
                                return Err(MaterialBindingError::TextureLimit {
                                    binding,
                                    width: extent.width,
                                    height: extent.height,
                                    layers: 1,
                                }
                                .into());
                            }
                            let (view, id, rev) = images.view_with_residency(context, image)?;
                            sampled_images.push((id, rev));
                            BoundResource::Texture(view)
                        }
                    },
                    CustomResource::ImageArray(layers) => {
                        let (view, id, rev) = context.sampled_image_array_with_residency(layers)?;
                        sampled_images.push((id, rev));
                        BoundResource::Texture(view)
                    }
                    CustomResource::Sampler(sampler) => {
                        BoundResource::Sampler(context.image_sampler(*sampler))
                    }
                },
            };
            entries.push((binding, resource));
        }
        Ok(Self {
            key,
            entries,
            scene_color_slot,
            frame_images,
            sampled_images,
        })
    }
}

#[derive(Clone, PartialEq, Eq, Hash)]
enum BoundResource {
    Buffer(wgpu::Buffer),
    Texture(wgpu::TextureView),
    Sampler(wgpu::Sampler),
}

impl BoundResource {
    fn entry(&self, binding: u32) -> wgpu::BindGroupEntry<'_> {
        let resource = match self {
            Self::Buffer(buffer) => buffer.as_entire_binding(),
            Self::Texture(view) => wgpu::BindingResource::TextureView(view),
            Self::Sampler(sampler) => wgpu::BindingResource::Sampler(sampler),
        };
        wgpu::BindGroupEntry { binding, resource }
    }
}

#[derive(Default)]
pub(super) struct CustomBindings {
    groups: HashMap<GroupKey, (wgpu::BindGroup, u64, bool)>,
    uniforms: HashMap<UniformKey, UniformSlot>,
    #[cfg(test)]
    pub(super) creations: usize,
}

#[derive(PartialEq, Eq, Hash)]
struct GroupKey {
    layout: wgpu::BindGroupLayout,
    resources: Vec<(u32, BoundResource)>,
    dependencies: GroupDependencies,
}

#[derive(Default, PartialEq, Eq, Hash)]
struct GroupDependencies {
    owner: Option<RenderTarget>,
    scene_color: Option<GpuAllocationId>,
    images: Vec<(Handle<RenderImage2d>, GpuAllocationId)>,
    sampled_images: Vec<(GpuAllocationId, PhysicalImageRevision)>,
}

impl GroupDependencies {
    fn is_live(&self) -> bool {
        self.scene_color.is_none_or(GpuAllocationId::is_live)
            && self.images.iter().all(|(_, id)| id.is_live())
            && self.sampled_images.iter().all(|(id, _)| id.is_live())
    }

    fn targets(&self) -> impl Iterator<Item = RenderTarget> + '_ {
        self.owner.into_iter().chain(
            self.images
                .iter()
                .map(|&(image, _)| RenderTarget::Image(image)),
        )
    }
}

#[derive(PartialEq, Eq, Hash)]
struct UniformKey {
    entity: MaterialId,
    // Queue writes run before the encoded passes. Keep different target captures and
    // per-view motion histories in separate slots throughout a submission.
    target: RenderTarget,
    previous_view: Option<RenderViewId>,
    size: usize,
}

struct UniformSlot {
    buffer: wgpu::Buffer,
    bytes: Arc<[u8]>,
    used: u64,
}

impl UniformSlot {
    fn update(&mut self, context: &mut RenderPassContext<'_>, bytes: &Arc<[u8]>, frame: u64) {
        self.used = frame;
        if Arc::ptr_eq(&self.bytes, bytes) {
            return;
        }
        if let Some(range) = dirty_range(&self.bytes, bytes) {
            context.write_buffer(&self.buffer, range.start as u64, &bytes[range]);
        }
        self.bytes = Arc::clone(bytes);
    }
}

fn dirty_range(before: &[u8], after: &[u8]) -> Option<std::ops::Range<usize>> {
    let start = before
        .iter()
        .zip(after)
        .position(|(before, after)| before != after)?;
    let trailing = before
        .iter()
        .rev()
        .zip(after.iter().rev())
        .take_while(|(before, after)| before == after)
        .count();
    let alignment = wgpu::COPY_BUFFER_ALIGNMENT as usize;
    Some(start / alignment * alignment..(after.len() - trailing).next_multiple_of(alignment))
}

impl CustomBindings {
    pub(super) fn begin_frame(&mut self, world: &nara_ecs::World, frame: u64) {
        self.groups.retain(|key, (_, used, transient)| {
            let ttl = if *transient { 3 } else { 120 };
            frame.saturating_sub(*used) <= ttl && key.dependencies.is_live()
        });
        self.uniforms.retain(|key, slot| {
            let idle = frame.saturating_sub(slot.used);
            idle <= 3 || (idle <= 600 && world.get_entity(key.entity.0).is_ok())
        });
    }

    pub(super) fn retire_targets(&mut self, retired: impl Fn(RenderTarget) -> bool) {
        self.uniforms.retain(|key, _| !retired(key.target));
        self.groups
            .retain(|key, _| !key.dependencies.targets().any(&retired));
    }

    pub(super) fn prepare_previous(
        &mut self,
        context: &mut RenderPassContext<'_>,
        view: RenderViewId,
        parameters: &HashMap<MaterialId, Arc<[u8]>>,
        frame: u64,
    ) {
        for (entity, bytes) in parameters {
            let key = UniformKey {
                entity: entity.clone(),
                target: context.frame.temporal_target(),
                previous_view: Some(view),
                size: bytes.len(),
            };
            self.uniform_buffer(context, key, bytes, frame);
        }
    }

    fn uniform_buffer(
        &mut self,
        context: &mut RenderPassContext<'_>,
        key: UniformKey,
        bytes: &Arc<[u8]>,
        frame: u64,
    ) -> wgpu::Buffer {
        let slot = match self.uniforms.entry(key) {
            Entry::Occupied(entry) => {
                let slot = entry.into_mut();
                slot.update(context, bytes, frame);
                slot
            }
            Entry::Vacant(entry) => {
                let buffer = bindings::buffer(
                    context,
                    "nara_3d_material_uniform",
                    bytes.len() as u64,
                    bindings::UNIFORM_UPLOAD,
                );
                context.write_buffer(&buffer, 0, bytes);
                entry.insert(UniformSlot {
                    buffer,
                    bytes: Arc::clone(bytes),
                    used: frame,
                })
            }
        };
        slot.buffer.clone()
    }

    #[expect(clippy::too_many_arguments)]
    fn group(
        &mut self,
        context: &mut RenderPassContext<'_>,
        layout: &wgpu::BindGroupLayout,
        resources: &PreparedResources,
        scene_color: Option<GraphTexture<'_>>,
        entity: &MaterialId,
        parameters: Option<&Arc<[u8]>>,
        previous_binding: Option<u32>,
        frame: u64,
    ) -> GpuResult<wgpu::BindGroup> {
        let mut entries = resources.entries.clone();
        let transient = resources.scene_color_slot.is_some() || !resources.frame_images.is_empty();
        let target = context.frame.temporal_target();
        let mut dependencies = GroupDependencies {
            owner: (transient || resources.key.uniform_size.is_some()).then_some(target),
            sampled_images: resources.sampled_images.clone(),
            ..Default::default()
        };
        if let (Some(slot), Some(color)) = (resources.scene_color_slot, scene_color) {
            entries[slot].1 = BoundResource::Texture(color.target.view.clone());
            dependencies.scene_color = color.allocation_id;
        }
        for &(slot, image) in &resources.frame_images {
            if let Some(output) = context.frame_image_output(image)
                && let Some(view) = output.native_view()
            {
                entries[slot].1 = BoundResource::Texture(view.clone());
                dependencies.images.push((image, output.allocation_id()));
            }
        }
        if resources.key.uniform_size.is_some() {
            let bytes = parameters.ok_or(MaterialBindingError::Missing {
                binding: 0,
                kind: "material_parameters",
            })?;
            let key = UniformKey {
                entity: entity.clone(),
                target,
                previous_view: None,
                size: bytes.len(),
            };
            let current = self.uniform_buffer(context, key, bytes, frame);
            entries.push((0, BoundResource::Buffer(current)));
            if let Some(binding) = previous_binding {
                let view = context
                    .active_view_id()
                    .required("material parameter replay requires a view")?;
                let key = UniformKey {
                    entity: entity.clone(),
                    target,
                    previous_view: Some(view),
                    size: bytes.len(),
                };
                let previous = match self.uniforms.get(&key) {
                    Some(slot) if slot.used == frame => slot.buffer.clone(),
                    // A new or reset pose has no historical uniforms to replay.
                    _ => self.uniform_buffer(context, key, bytes, frame),
                };
                entries.push((binding, BoundResource::Buffer(previous)));
            }
        }
        Ok(self.cached_group(context, layout, entries, frame, transient, dependencies))
    }

    fn cached_group(
        &mut self,
        context: &mut RenderPassContext<'_>,
        layout: &wgpu::BindGroupLayout,
        entries: Vec<(u32, BoundResource)>,
        frame: u64,
        transient: bool,
        dependencies: GroupDependencies,
    ) -> wgpu::BindGroup {
        let key = GroupKey {
            layout: layout.clone(),
            resources: entries,
            dependencies,
        };
        match self.groups.entry(key) {
            Entry::Occupied(mut entry) => {
                let (group, used, is_transient) = entry.get_mut();
                *used = frame;
                *is_transient |= transient;
                group.clone()
            }
            Entry::Vacant(entry) => {
                let entries = entry
                    .key()
                    .resources
                    .iter()
                    .map(|(binding, resource)| resource.entry(*binding))
                    .collect::<Vec<_>>();
                let group = nara_render_core::gpu::bind_group_with_kind(
                    context.device,
                    nara_render_core::gpu::BindGroupKind::Geometry,
                    "nara_3d_material_custom",
                    layout,
                    &entries,
                );
                #[cfg(test)]
                {
                    self.creations += 1;
                }
                entry.insert((group.clone(), frame, transient));
                group
            }
        }
    }
}

fn material_layout(
    tier: nara_pbr_shader::MaterialLayoutTier,
    custom: bool,
    storage_compute: bool,
) -> (nara_pbr_shader::MaterialLayoutTier, bool) {
    use nara_pbr_shader::MaterialLayoutTier::*;
    if !storage_compute && tier == FullPbr {
        (LeanPbr, false)
    } else {
        (tier, custom)
    }
}

#[test]
fn downlevel_full_materials_use_the_stock_lean_layout() {
    use nara_pbr_shader::MaterialLayoutTier::*;
    for custom in [false, true] {
        assert_eq!(material_layout(FullPbr, custom, false), (LeanPbr, false));
        assert_eq!(material_layout(FullPbr, custom, true), (FullPbr, custom));
        assert_eq!(
            material_layout(UnlitCustom, custom, false),
            (UnlitCustom, custom)
        );
    }
}
