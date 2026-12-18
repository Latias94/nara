use std::collections::HashMap;

use bytemuck::{Pod, Zeroable};
use nara_core::Affine2;
use nara_ecs::Entity;
use nara_render_core::gpu::{RenderPassContext, WgpuRenderError};

use crate::mesh2d::{Mesh2dAsset, SkinWeight2d};

use super::meshes::{MeshInstance, Vertex};

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
pub(super) struct SkinnedVertex {
    vertex: Vertex,
    joints: [u16; 4],
    weights: [f32; 4],
}

pub(super) const VERTEX_BUFFERS: [Option<wgpu::VertexBufferLayout<'static>>; 2] = [
    Some(wgpu::VertexBufferLayout {
        array_stride: size_of::<SkinnedVertex>() as u64,
        step_mode: wgpu::VertexStepMode::Vertex,
        attributes: &wgpu::vertex_attr_array![
            0 => Float32x2, 1 => Float32x2, 2 => Float32x4,
            7 => Uint16x4, 8 => Float32x4
        ],
    }),
    Some(wgpu::VertexBufferLayout {
        array_stride: size_of::<MeshInstance>() as u64,
        step_mode: wgpu::VertexStepMode::Instance,
        attributes: &wgpu::vertex_attr_array![
            3 => Float32x2, 4 => Float32x2, 5 => Float32x2, 6 => Float32x4,
            10 => Float32x4, 11 => Float32, 12 => Uint32
        ],
    }),
];

impl SkinnedVertex {
    pub(super) fn pack(mesh: &Mesh2dAsset, weights: &[SkinWeight2d]) -> Vec<Self> {
        mesh.vertices()
            .iter()
            .copied()
            .zip(weights)
            .map(|(vertex, skin)| Self {
                vertex: vertex.into(),
                joints: skin.joints,
                weights: skin.weights,
            })
            .collect()
    }
}

pub(super) fn layout(device: &wgpu::Device) -> wgpu::BindGroupLayout {
    device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
        label: Some("nara_skin_2d_palette"),
        entries: &skin_entries(),
    })
}

#[derive(Default)]
pub(super) struct PaletteBuffers {
    palettes: HashMap<Entity, PaletteBuffer>,
    rows: Vec<[[f32; 4]; 2]>,
}

struct PaletteBuffer {
    buffer: wgpu::Buffer,
    binding: wgpu::BindGroup,
    uploaded_at: Option<u64>,
}

impl PaletteBuffers {
    pub(super) fn prune(&mut self, frame: u64) {
        self.palettes.retain(|_, entry| {
            entry
                .uploaded_at
                .is_some_and(|used| frame.saturating_sub(used) <= 3)
        });
    }

    pub(super) fn bind(
        &mut self,
        ctx: &mut RenderPassContext<'_>,
        layout: &wgpu::BindGroupLayout,
        entity: Entity,
        palette: &[Affine2],
        frame: u64,
    ) -> Result<wgpu::BindGroup, WgpuRenderError> {
        let bytes = palette.len() as u64 * 32;
        let entry = self.palettes.entry(entity);
        let entry = match entry {
            std::collections::hash_map::Entry::Occupied(entry)
                if entry.get().buffer.size() >= bytes =>
            {
                entry.into_mut()
            }
            entry => {
                let limits = ctx.device.limits();
                let limit = limits
                    .max_storage_buffer_binding_size
                    .min(limits.max_buffer_size);
                if bytes > limit {
                    return Err(WgpuRenderError::Capacity("2D bone palette"));
                }
                let buffer = ctx.create_buffer(&wgpu::BufferDescriptor {
                    label: Some("nara_skin_2d_palette"),
                    size: bytes.next_power_of_two().min(limit - limit % 32),
                    usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
                    mapped_at_creation: false,
                });
                let binding = nara_render_core::gpu::GpuContext::create_bind_group(
                    ctx.device,
                    &wgpu::BindGroupDescriptor {
                        label: Some("nara_skin_2d_palette"),
                        layout,
                        entries: &[wgpu::BindGroupEntry {
                            binding: 0,
                            resource: buffer.as_entire_binding(),
                        }],
                    },
                );
                entry
                    .insert_entry(PaletteBuffer {
                        buffer,
                        binding,
                        uploaded_at: None,
                    })
                    .into_mut()
            }
        };
        if entry.uploaded_at != Some(frame) {
            self.rows.clear();
            self.rows.extend(palette.iter().map(|transform| {
                let [a, b, c, d, tx, ty] = transform.to_cols_array();
                [[a, c, tx, 0.0], [b, d, ty, 0.0]]
            }));
            ctx.write_buffer(&entry.buffer, 0, bytemuck::cast_slice(&self.rows));
            entry.uploaded_at = Some(frame);
        }
        Ok(entry.binding.clone())
    }
}

pub(super) fn skin_entries() -> [wgpu::BindGroupLayoutEntry; 1] {
    [wgpu::BindGroupLayoutEntry {
        binding: 0,
        visibility: wgpu::ShaderStages::VERTEX,
        ty: wgpu::BindingType::Buffer {
            ty: wgpu::BufferBindingType::Storage { read_only: true },
            has_dynamic_offset: false,
            min_binding_size: wgpu::BufferSize::new(32),
        },
        count: None,
    }]
}
