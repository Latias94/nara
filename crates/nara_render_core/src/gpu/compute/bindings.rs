use super::{
    ComputeBuffer, ComputeShader, Dispatch, GpuContext, WgpuImageOutput, WgpuRenderError,
    check_epoch, core_limits, invalid,
};
use crate::{ComputeBindingKind, ComputeStorageAccess};
use std::{
    collections::{BTreeMap, btree_map::Entry},
    ops::Range,
};

/// A resource in a compute bind group. Slice offsets and sizes are bytes. An omitted size extends to the end.
#[derive(Debug, Clone, Copy)]
pub enum ComputeBinding<'a> {
    StorageBuffer {
        binding: u32,
        buffer: &'a ComputeBuffer,
        read_only: bool,
    },
    UniformBuffer {
        binding: u32,
        buffer: &'a ComputeBuffer,
    },
    StorageBufferSlice {
        binding: u32,
        buffer: &'a ComputeBuffer,
        offset: u64,
        size: Option<u64>,
        read_only: bool,
    },
    UniformBufferSlice {
        binding: u32,
        buffer: &'a ComputeBuffer,
        offset: u64,
        size: Option<u64>,
    },
    /// Caller-owned view. The caller must retain any pool lease through GPU completion.
    /// Use [`Self::ImageOutput`] for a pooled render output. When binding multiple views of
    /// a mipmapped or array texture with a writable binding, use [`Self::Texture`] so the graph
    /// can check the subresources before recording.
    TextureView {
        binding: u32,
        view: &'a wgpu::TextureView,
        storage: bool,
    },
    /// Creates a view with a known subresource range for dispatch hazard validation.
    /// The caller owns the texture and any external lease. Access comes from the shader.
    Texture {
        binding: u32,
        texture: &'a wgpu::Texture,
        view: &'a wgpu::TextureViewDescriptor<'a>,
    },
    /// Samples a submitted, same-epoch render output. The graph owns the lease.
    ImageOutput {
        binding: u32,
        image: &'a WgpuImageOutput,
    },
    Sampler {
        binding: u32,
        sampler: &'a wgpu::Sampler,
    },
}

impl<'a> ComputeBinding<'a> {
    fn index(self) -> u32 {
        match self {
            Self::StorageBuffer { binding, .. }
            | Self::StorageBufferSlice { binding, .. }
            | Self::UniformBufferSlice { binding, .. }
            | Self::UniformBuffer { binding, .. }
            | Self::TextureView { binding, .. }
            | Self::Texture { binding, .. }
            | Self::ImageOutput { binding, .. }
            | Self::Sampler { binding, .. } => binding,
        }
    }

    pub(super) fn buffer(self) -> Option<(&'a ComputeBuffer, wgpu::BufferBindingType)> {
        match self {
            Self::StorageBuffer {
                buffer, read_only, ..
            }
            | Self::StorageBufferSlice {
                buffer, read_only, ..
            } => Some((buffer, wgpu::BufferBindingType::Storage { read_only })),
            Self::UniformBuffer { buffer, .. } | Self::UniformBufferSlice { buffer, .. } => {
                Some((buffer, wgpu::BufferBindingType::Uniform))
            }
            _ => None,
        }
    }

    fn resource(
        self,
        gpu: &GpuContext,
        kind: ComputeBindingKind,
        textures: &mut Vec<TextureAccess<'a>>,
    ) -> Result<PassResource<'a>, WgpuRenderError> {
        use wgpu::BindingResource as Resource;
        let expected_buffer = match kind {
            ComputeBindingKind::UniformBuffer { min_size } => {
                Some((wgpu::BufferBindingType::Uniform, min_size))
            }
            ComputeBindingKind::StorageBuffer {
                read_only,
                min_size,
            } => Some((wgpu::BufferBindingType::Storage { read_only }, min_size)),
            _ => None,
        };
        if let Some((ty, min_size)) = expected_buffer
            && let Some((buffer, binding_type)) = self.buffer()
            && ty == binding_type
        {
            let usage = if ty == wgpu::BufferBindingType::Uniform {
                wgpu::BufferUsages::UNIFORM
            } else {
                wgpu::BufferUsages::STORAGE
            };
            check_epoch(gpu, buffer.epoch())?;
            buffer.require_usage(usage)?;
            let (offset, size) = match self {
                Self::StorageBufferSlice { offset, size, .. }
                | Self::UniformBufferSlice { offset, size, .. } => (offset, size),
                _ => (0, None),
            };
            let limits = gpu.device().limits();
            let core = core_limits(&limits);
            let (alignment, maximum) = if usage == wgpu::BufferUsages::UNIFORM {
                (
                    limits.min_uniform_buffer_offset_alignment,
                    core.max_uniform_buffer_binding_size,
                )
            } else {
                (
                    limits.min_storage_buffer_offset_alignment,
                    core.max_storage_buffer_binding_size,
                )
            };
            let remaining = buffer
                .buffer()
                .size()
                .checked_sub(offset)
                .ok_or_else(|| invalid("compute binding offset out of bounds"))?;
            let size = size.unwrap_or(remaining);
            if size > maximum {
                return Err(WgpuRenderError::Capacity("compute buffer binding size"));
            }
            if !offset.is_multiple_of(u64::from(alignment))
                || size == 0
                || size > remaining
                || !size.is_multiple_of(4)
                || size < u64::from(min_size)
            {
                return Err(invalid(format!(
                    "compute binding requires aligned in-bounds range of at least {min_size} bytes"
                )));
            }
            return Ok(PassResource::Borrowed(Resource::Buffer(
                wgpu::BufferBinding {
                    buffer: buffer.buffer(),
                    offset,
                    size: wgpu::BufferSize::new(size),
                },
            )));
        }
        let resource = match (self, kind) {
            (
                Self::TextureView {
                    view,
                    storage: false,
                    ..
                },
                ComputeBindingKind::SampledTexture,
            )
            | (
                Self::TextureView {
                    view,
                    storage: true,
                    ..
                },
                ComputeBindingKind::StorageTexture(_),
            ) => Resource::TextureView(view),
            (
                Self::Texture { texture, view, .. },
                ComputeBindingKind::SampledTexture | ComputeBindingKind::StorageTexture(_),
            ) => {
                TextureAccess {
                    texture,
                    opaque_view: None,
                    range: Some(view_range(texture, view)?),
                    aspect: view.aspect,
                    writable: texture_writable(kind),
                }
                .register(textures)?;
                return Ok(PassResource::CreatedView(texture.create_view(view)));
            }
            (Self::ImageOutput { image, .. }, ComputeBindingKind::SampledTexture) => {
                image.texture_for_submission(gpu)?;
                Resource::TextureView(image.0.target().view)
            }
            (Self::Sampler { sampler, .. }, ComputeBindingKind::Sampler) => {
                Resource::Sampler(sampler)
            }
            _ => {
                return Err(invalid(format!(
                    "compute binding {} does not match the shader's resource type or access",
                    self.index()
                )));
            }
        };
        if let Resource::TextureView(view) = &resource {
            let view = *view;
            let texture = view.texture();
            // A pooled image output views the sole mip, layer, and color aspect.
            let format = texture.format();
            let single_subresource = texture.mip_level_count() == 1
                && array_layers(texture) == 1
                && !format.is_combined_depth_stencil_format()
                && !format.is_multi_planar_format();
            TextureAccess {
                texture,
                opaque_view: Some(view),
                range: single_subresource.then_some((0..1, 0..1)),
                aspect: wgpu::TextureAspect::All,
                writable: texture_writable(kind),
            }
            .register(textures)?;
        }
        Ok(PassResource::Borrowed(resource))
    }
}

enum PassResource<'a> {
    Borrowed(wgpu::BindingResource<'a>),
    CreatedView(wgpu::TextureView),
}

fn texture_writable(kind: ComputeBindingKind) -> bool {
    matches!(
        kind,
        ComputeBindingKind::StorageTexture(
            ComputeStorageAccess::WriteOnly | ComputeStorageAccess::ReadWrite
        )
    )
}

struct TextureAccess<'a> {
    texture: &'a wgpu::Texture,
    opaque_view: Option<&'a wgpu::TextureView>,
    range: Option<(Range<u32>, Range<u32>)>,
    aspect: wgpu::TextureAspect,
    writable: bool,
}

impl<'a> TextureAccess<'a> {
    fn register(self, textures: &mut Vec<Self>) -> Result<(), WgpuRenderError> {
        for prior in textures.iter() {
            self.validate_pair(prior)?;
        }
        textures.push(self);
        Ok(())
    }

    fn validate_pair(&self, other: &Self) -> Result<(), WgpuRenderError> {
        use wgpu::TextureAspect::All;
        if self.texture != other.texture
            || !(self.writable || other.writable)
            || self.aspect != other.aspect && self.aspect != All && other.aspect != All
        {
            return Ok(());
        }
        let overlaps = match (&self.range, &other.range) {
            (Some((mips, layers)), Some((other_mips, other_layers))) => {
                mips.start < other_mips.end
                    && other_mips.start < mips.end
                    && layers.start < other_layers.end
                    && other_layers.start < layers.end
            }
            _ if self.opaque_view.is_some() && self.opaque_view == other.opaque_view => true,
            // WGPU does not expose the ranges of opaque views.
            _ => {
                return Err(invalid(
                    "compute bindings sharing a writable texture require explicit view descriptors",
                ));
            }
        };
        if !overlaps {
            return Ok(());
        }
        Err(invalid(
            "compute pass aliases a writable texture subresource",
        ))
    }
}

fn array_layers(texture: &wgpu::Texture) -> u32 {
    match texture.dimension() {
        wgpu::TextureDimension::D2 => texture.depth_or_array_layers(),
        _ => 1,
    }
}

fn view_range(
    texture: &wgpu::Texture,
    view: &wgpu::TextureViewDescriptor<'_>,
) -> Result<(Range<u32>, Range<u32>), WgpuRenderError> {
    use wgpu::TextureViewDimension as View;

    if texture
        .format()
        .aspect_specific_format(view.aspect)
        .is_none()
    {
        return Err(invalid(
            "compute texture view aspect is invalid for its format",
        ));
    }
    let layers = array_layers(texture);
    let default_layers = match view.dimension {
        Some(View::Cube) => 6,
        Some(View::D2Array | View::CubeArray) | None => {
            layers.saturating_sub(view.base_array_layer)
        }
        _ => 1,
    };
    let mips = subresources(
        view.base_mip_level,
        view.mip_level_count,
        texture.mip_level_count(),
    )?;
    let layers = subresources(
        view.base_array_layer,
        Some(view.array_layer_count.unwrap_or(default_layers)),
        layers,
    )?;
    Ok((mips, layers))
}

fn subresources(base: u32, count: Option<u32>, total: u32) -> Result<Range<u32>, WgpuRenderError> {
    let end = count.map_or(Some(total), |count| base.checked_add(count));
    match end {
        Some(end) if base < end && end <= total => Ok(base..end),
        _ => Err(invalid(
            "compute texture view subresource range is out of bounds",
        )),
    }
}

#[derive(Debug, Clone, Copy)]
pub struct ComputeBindGroup<'a> {
    pub group: u32,
    pub bindings: &'a [ComputeBinding<'a>],
}

/// One dispatch. Every group and binding used by the entry point must appear exactly once.
#[derive(Debug, Clone, Copy)]
pub struct ComputePassSpec<'a> {
    pub label: &'a str,
    pub pipeline: &'a ComputeShader,
    pub bind_groups: &'a [ComputeBindGroup<'a>],
    pub workgroups: [u32; 3],
}

impl ComputePassSpec<'_> {
    pub fn validate_dispatch(
        workgroups: [u32; 3],
        limits: &wgpu::Limits,
    ) -> Result<(), WgpuRenderError> {
        let max = core_limits(limits).max_compute_workgroups_per_dimension;
        if workgroups.into_iter().any(|size| size == 0 || size > max) {
            return Err(invalid(format!(
                "compute dispatch {workgroups:?} requires dimensions in 1..={max}"
            )));
        }
        Ok(())
    }

    pub(super) fn create_groups(
        &self,
        gpu: &GpuContext,
        dispatch: &mut Dispatch,
    ) -> Result<(), WgpuRenderError> {
        if self.bind_groups.len() != self.pipeline.groups.len() {
            return Err(invalid("missing or extra compute bind groups"));
        }
        let mut buffers = Vec::new();
        let mut textures = Vec::new();
        for group in self.bind_groups {
            if dispatch
                .groups
                .iter()
                .any(|(index, _)| *index == group.group)
            {
                return Err(invalid(format!(
                    "duplicate compute bind group {}",
                    group.group
                )));
            }
            let reflected =
                self.pipeline.groups.get(&group.group).ok_or_else(|| {
                    invalid(format!("unexpected compute bind group {}", group.group))
                })?;
            let mut entries = BTreeMap::new();
            for &binding in group.bindings {
                let index = binding.index();
                let Entry::Vacant(entry) = entries.entry(index) else {
                    return Err(invalid(format!(
                        "duplicate compute binding {}:{index}",
                        group.group
                    )));
                };
                let kind = *reflected.bindings.get(&index).ok_or_else(|| {
                    invalid(format!(
                        "unexpected compute binding {}:{index}",
                        group.group
                    ))
                })?;
                entry.insert(binding.resource(gpu, kind, &mut textures)?);
                if let Some((buffer, ty)) = binding.buffer() {
                    let writable = ty == (wgpu::BufferBindingType::Storage { read_only: false });
                    if buffers
                        .iter()
                        .any(|&(other, prior)| other == buffer.buffer() && (prior || writable))
                    {
                        return Err(invalid("compute pass aliases a writable buffer"));
                    }
                    buffers.push((buffer.buffer(), writable));
                } else if let ComputeBinding::ImageOutput { image, .. } = binding {
                    dispatch.images.push(image.clone());
                }
            }
            if entries.len() != reflected.bindings.len() {
                return Err(invalid(format!(
                    "missing bindings for compute group {}",
                    group.group
                )));
            }
            let bindings: Vec<_> = entries
                .iter()
                .map(|(&binding, resource)| wgpu::BindGroupEntry {
                    binding,
                    resource: match resource {
                        PassResource::Borrowed(resource) => resource.clone(),
                        PassResource::CreatedView(view) => wgpu::BindingResource::TextureView(view),
                    },
                })
                .collect();
            let binding =
                crate::gpu::bind_group(gpu.device(), self.label, &reflected.layout, &bindings);
            dispatch.groups.push((group.group, binding));
        }
        Ok(())
    }
}
