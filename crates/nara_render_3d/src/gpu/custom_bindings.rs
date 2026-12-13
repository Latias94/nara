use std::{
    collections::{HashMap, hash_map::Entry},
    sync::Arc,
};

use nara_asset::{Handle, RenderImage2d, image::SamplerDescriptor};
use nara_pbr_shader::{Material3dBindingKind, Material3dResourceLayout};
use nara_render_core::gpu::{RenderPassContext, WgpuRenderError};

use crate::{
    Material3d, MaterialBindingError,
    material::{CustomResource, binding_kind_name},
};

use super::{
    DeviceData,
    instances::{Draw, Material},
    material::ImageBindings,
    pipeline::{DrawPipeline, PassPipeline},
};

pub(super) type SceneColorViews<'a> =
    (Option<&'a wgpu::TextureView>, Option<&'a wgpu::TextureView>);

impl DeviceData {
    pub(super) fn material_pipeline(
        &mut self,
        context: &mut RenderPassContext<'_>,
        kind: PassPipeline,
        draw: &Draw,
        material: &Material,
        (snapshot, mips): SceneColorViews<'_>,
        frame: u64,
    ) -> Result<(DrawPipeline, Option<wgpu::BindGroup>), WgpuRenderError> {
        if draw.route.stock_transmission
            && matches!(kind, PassPipeline::Mesh(..))
            && let Some(mips) = mips
        {
            let prepared = self.pipelines.transmission(kind, frame)?;
            let group = prepared.layout.as_ref().map(|layout| {
                self.custom_bindings.cached_group(
                    context.device,
                    layout,
                    vec![(2, BoundResource::Texture(mips.clone()))],
                    frame,
                )
            });
            return Ok((prepared, group));
        }
        let prepared = self.pipelines.draw(
            kind,
            draw.entity,
            (material.tier(), material.custom.is_some()),
            frame,
        )?;
        let group = self
            .pipelines
            .selected_resources(draw.entity)
            .zip(prepared.layout.as_ref())
            .map(|(resources, layout)| {
                self.custom_bindings
                    .group(context, layout, resources, snapshot, frame)
            });
        Ok((prepared, group))
    }
}

/// Group 3 resource identity shared by shaders with the same layout and contents.
#[derive(PartialEq, Eq, Hash)]
pub(super) struct PreparedResourceKey {
    layout: Material3dResourceLayout,
    uniform: Option<Arc<[u8]>>,
    resources: [u8; 32],
}

impl PreparedResourceKey {
    pub(super) fn new(material: &Material3d) -> Self {
        Self {
            layout: material.resource_layout().clone(),
            uniform: material.uniform_data().cloned(),
            resources: material.resource_digest(),
        }
    }
}

/// Immutable resources retained by an admitted material, including during cache eviction.
pub(super) struct PreparedResources {
    key: Arc<PreparedResourceKey>,
    entries: Vec<(u32, BoundResource)>,
    scene_color_slot: Option<usize>,
    frame_images: Vec<(usize, Handle<RenderImage2d>)>,
}

impl PreparedResources {
    pub(super) fn key(&self) -> &Arc<PreparedResourceKey> {
        &self.key
    }

    pub(super) fn matches(&self, layout: &Material3dResourceLayout, material: &Material3d) -> bool {
        self.key.layout == *layout
            && self.key.uniform.as_ref() == material.uniform_data()
            && self.key.resources == material.resource_digest()
    }

    pub(super) fn prepare(
        context: &mut RenderPassContext<'_>,
        images: &mut ImageBindings,
        material: &Material3d,
        key: Arc<PreparedResourceKey>,
        frame: u64,
    ) -> Result<Self, WgpuRenderError> {
        material.validate_resources()?;
        let limits = context.device.limits();
        let mut entries = Vec::with_capacity(material.resource_layout().bindings().len());
        let mut scene_color_slot = None;
        let mut frame_images = Vec::new();
        for entry in material.resource_layout().bindings() {
            let binding = entry.binding;
            let missing = || MaterialBindingError::Missing {
                binding,
                kind: binding_kind_name(entry.kind),
            };
            let resource = match entry.kind {
                Material3dBindingKind::Uniform { .. } => {
                    let bytes = material.uniform_data().ok_or_else(missing)?;
                    let size = bytes.len() as u64;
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
                    let buffer = context.create_buffer(&wgpu::BufferDescriptor {
                        label: Some("nara_3d_material_uniform"),
                        size,
                        usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
                        mapped_at_creation: false,
                    });
                    context.write_buffer(&buffer, 0, bytes);
                    BoundResource::Buffer(buffer)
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
                            BoundResource::Texture(images.view(context, Some(image))?)
                        }
                    },
                    CustomResource::ImageArray(layers) => {
                        BoundResource::Texture(context.sampled_image_array(layers)?)
                    }
                    CustomResource::Sampler(sampler) => {
                        BoundResource::Sampler(context.image_sampler(*sampler))
                    }
                    CustomResource::Uniform(_) => return Err(missing().into()),
                },
            };
            entries.push((binding, resource));
        }
        Ok(Self {
            key,
            entries,
            scene_color_slot,
            frame_images,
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
    groups: HashMap<GroupKey, (wgpu::BindGroup, u64)>,
    #[cfg(test)]
    pub(super) creations: usize,
}

#[derive(PartialEq, Eq, Hash)]
struct GroupKey {
    layout: wgpu::BindGroupLayout,
    resources: Vec<(u32, BoundResource)>,
}

impl CustomBindings {
    pub(super) fn begin_frame(&mut self, frame: u64) {
        self.groups
            .retain(|_, (_, used)| frame.saturating_sub(*used) <= 3);
    }

    pub(super) fn group(
        &mut self,
        context: &RenderPassContext<'_>,
        layout: &wgpu::BindGroupLayout,
        resources: &PreparedResources,
        scene_color: Option<&wgpu::TextureView>,
        frame: u64,
    ) -> wgpu::BindGroup {
        let mut entries = resources.entries.clone();
        if let (Some(slot), Some(view)) = (resources.scene_color_slot, scene_color) {
            entries[slot].1 = BoundResource::Texture(view.clone());
        }
        for &(slot, image) in &resources.frame_images {
            if let Some(view) = context
                .frame_image_output(image)
                .and_then(|output| output.native_view())
            {
                entries[slot].1 = BoundResource::Texture(view.clone());
            }
        }
        self.cached_group(context.device, layout, entries, frame)
    }

    fn cached_group(
        &mut self,
        device: &wgpu::Device,
        layout: &wgpu::BindGroupLayout,
        entries: Vec<(u32, BoundResource)>,
        frame: u64,
    ) -> wgpu::BindGroup {
        const CAPACITY: usize = 1024;
        let key = GroupKey {
            layout: layout.clone(),
            resources: entries,
        };
        let has_space = self.groups.len() < CAPACITY;
        match self.groups.entry(key) {
            Entry::Occupied(mut entry) => {
                let (group, used) = entry.get_mut();
                *used = frame;
                group.clone()
            }
            Entry::Vacant(entry) => {
                let entries = entry
                    .key()
                    .resources
                    .iter()
                    .map(|(binding, resource)| resource.entry(*binding))
                    .collect::<Vec<_>>();
                let group = device.create_bind_group(&wgpu::BindGroupDescriptor {
                    label: Some("nara_3d_material_custom"),
                    layout,
                    entries: &entries,
                });
                #[cfg(test)]
                {
                    self.creations += 1;
                }
                if has_space {
                    entry.insert((group.clone(), frame));
                }
                group
            }
        }
    }
}
