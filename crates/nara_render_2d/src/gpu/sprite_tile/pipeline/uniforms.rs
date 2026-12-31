//! Revision-aware uniform and material bindings.
use super::FrameCache;
use nara_render_core::gpu::{
    BindGroupKind, GpuAllocationId, PhysicalImageRevision, WgpuRenderError, bind_group_with_kind,
};
const MAX_CACHED_UNIFORM_BINDINGS: usize = 4_096;
#[derive(Clone)]
pub(in crate::gpu::sprite_tile) struct UniformBuffer(pub wgpu::Buffer, pub GpuAllocationId);

impl UniformBuffer {
    pub(in crate::gpu::sprite_tile) fn binding(&self, offset: u64, size: u64) -> UniformSlice<'_> {
        UniformSlice {
            buffer: self,
            offset,
            size: wgpu::BufferSize::new(size),
        }
    }
}

pub(in crate::gpu::sprite_tile) struct UniformSlice<'a> {
    buffer: &'a UniformBuffer,
    offset: u64,
    size: Option<wgpu::BufferSize>,
}

#[derive(Clone, PartialEq, Eq, Hash)]
pub(in crate::gpu::sprite_tile) struct TextureBinding {
    pub binding: u32,
    pub view: wgpu::TextureView,
    pub allocation: Option<GpuAllocationId>,
    pub revision: PhysicalImageRevision,
}

#[derive(Default)]
pub(in crate::gpu::sprite_tile) struct MaterialViews(
    [Option<TextureBinding>; crate::material::MAX_MATERIAL_TEXTURES],
);

impl MaterialViews {
    pub(in crate::gpu::sprite_tile) fn set(
        &mut self,
        texture: TextureBinding,
    ) -> Result<(), WgpuRenderError> {
        let index = texture.binding.wrapping_sub(1) as usize;
        let slot = self
            .0
            .get_mut(index)
            .ok_or(WgpuRenderError::Capacity("2D material texture slots"))?;
        *slot = Some(texture);
        Ok(())
    }

    pub(in crate::gpu::sprite_tile) fn as_slice(&self) -> &[Option<TextureBinding>] {
        &self.0
    }
}

#[derive(Clone, PartialEq, Eq, Hash)]
enum UniformResource {
    Buffer(
        wgpu::BindGroupLayout,
        wgpu::Buffer,
        GpuAllocationId,
        u64,
        Option<wgpu::BufferSize>,
    ),
    Texture(TextureBinding),
}

impl UniformResource {
    fn live(&self) -> bool {
        match self {
            Self::Buffer(_, _, id, ..) => id.is_live(),
            Self::Texture(texture) => texture.allocation.is_none_or(GpuAllocationId::is_live),
        }
    }
}

#[derive(Default)]
pub(in crate::gpu::sprite_tile) struct UniformBindings {
    entries: FrameCache<Vec<UniformResource>, wgpu::BindGroup, 512, MAX_CACHED_UNIFORM_BINDINGS>,
    lookup: Vec<UniformResource>,
}

impl UniformBindings {
    pub(in crate::gpu::sprite_tile) fn prune(&mut self, frame: u64) {
        self.entries.prune(frame, 2);
        self.entries
            .retain(|resources, _, _| resources.iter().all(UniformResource::live));
    }

    #[cfg(all(test, not(target_family = "wasm")))]
    pub(in crate::gpu::sprite_tile) fn len(&self) -> usize {
        self.entries.len()
    }

    pub(in crate::gpu::sprite_tile) fn bind(
        &mut self,
        device: &wgpu::Device,
        layout: &wgpu::BindGroupLayout,
        uniform: UniformSlice<'_>,
        textures: &[Option<TextureBinding>],
        frame: u64,
    ) -> wgpu::BindGroup {
        self.bind_with_kind(
            device,
            layout,
            uniform,
            textures,
            frame,
            BindGroupKind::Other,
        )
    }

    pub(in crate::gpu::sprite_tile) fn bind_with_kind(
        &mut self,
        device: &wgpu::Device,
        layout: &wgpu::BindGroupLayout,
        uniform: UniformSlice<'_>,
        textures: &[Option<TextureBinding>],
        frame: u64,
        kind: BindGroupKind,
    ) -> wgpu::BindGroup {
        let UniformSlice {
            buffer,
            offset,
            size,
        } = uniform;
        let key = &mut self.lookup;
        key.push(UniformResource::Buffer(
            layout.clone(),
            buffer.0.clone(),
            buffer.1,
            offset,
            size,
        ));
        key.extend(
            textures
                .iter()
                .flatten()
                .cloned()
                .map(UniformResource::Texture),
        );
        let group = if let Some(group) = self.entries.get_mut(key.as_slice(), frame) {
            group.clone()
        } else {
            let mut entries = Vec::with_capacity(key.len());
            entries.push(wgpu::BindGroupEntry {
                binding: 0,
                resource: wgpu::BindingResource::Buffer(wgpu::BufferBinding {
                    buffer: &buffer.0,
                    offset,
                    size,
                }),
            });
            entries.extend(
                textures
                    .iter()
                    .flatten()
                    .map(|texture| wgpu::BindGroupEntry {
                        binding: texture.binding,
                        resource: wgpu::BindingResource::TextureView(&texture.view),
                    }),
            );
            let group =
                bind_group_with_kind(device, kind, "nara.2d.scene_uniforms", layout, &entries);
            if self.entries.has_room(frame) && key.iter().all(UniformResource::live) {
                self.entries.insert(key.clone(), group.clone(), frame);
            }
            group
        };
        key.clear();
        group
    }
}
