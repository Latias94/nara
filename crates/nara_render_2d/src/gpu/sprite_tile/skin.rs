use std::collections::HashMap;

use bytemuck::{Pod, Zeroable};
use nara_core::Affine2;
use nara_ecs::Entity;
use nara_render_core::gpu::{RenderPassContext, WgpuRenderError};

use crate::mesh2d::{Mesh2dAsset, SkinWeight2d};

use super::Projection;
use super::meshes::{MeshInstance, Vertex};
use super::view_uniform::VIEW_UNIFORM_BYTES;
use crate::gpu::frame_cache::FrameCache;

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

const JOINT_BYTES: u64 = size_of::<[[f32; 4]; 2]>() as u64;

/// Geometry requirements apply before either custom or stock pipeline selection.
#[derive(Clone, Copy)]
pub(super) struct SkinningLimits {
    vertex_storage: bool,
    palette_bytes: u64,
}

impl SkinningLimits {
    pub(super) fn new(flags: wgpu::DownlevelFlags, limits: &wgpu::Limits) -> Self {
        Self {
            vertex_storage: flags.contains(wgpu::DownlevelFlags::VERTEX_STORAGE)
                && limits.max_storage_buffers_per_shader_stage > 0,
            palette_bytes: limits
                .max_storage_buffer_binding_size
                .min(limits.max_buffer_size),
        }
    }

    pub(super) fn projection(
        self,
        palette: Option<&[Affine2]>,
    ) -> Result<Projection, WgpuRenderError> {
        let Some(palette) = palette else {
            return Ok(Projection::Mesh);
        };
        if !self.vertex_storage {
            return Err(WgpuRenderError::Validation(
                "SkinnedMesh requires vertex-stage storage buffers (VERTEX_STORAGE)".into(),
            ));
        }
        if palette.is_empty() || palette.len() as u64 > self.palette_bytes / JOINT_BYTES {
            return Err(WgpuRenderError::Capacity("2D bone palette"));
        }
        Ok(Projection::SkinnedMesh)
    }
}

pub(super) fn layout(device: &wgpu::Device, custom: bool) -> wgpu::BindGroupLayout {
    device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
        label: Some("nara_skin_2d_palette"),
        entries: &skin_entries(custom),
    })
}

#[derive(Default)]
pub(super) struct PaletteBuffers {
    palettes: HashMap<Entity, PaletteBuffer>,
    bindings: FrameCache<(wgpu::Buffer, Option<(wgpu::Buffer, u64)>), wgpu::BindGroup, 128, 4096>,
    rows: Vec<[[f32; 4]; 2]>,
}

struct PaletteBuffer {
    buffer: wgpu::Buffer,
    uploaded_at: Option<u64>,
}

impl PaletteBuffers {
    pub(super) fn prune(&mut self, frame: u64) {
        self.bindings.prune(frame, 2);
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
        view: Option<(&wgpu::Buffer, u64)>,
        frame: u64,
    ) -> Result<wgpu::BindGroup, WgpuRenderError> {
        let bytes = palette.len() as u64 * JOINT_BYTES;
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
                    size: bytes.next_power_of_two().min(limit - limit % JOINT_BYTES),
                    usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
                    mapped_at_creation: false,
                });
                entry
                    .insert_entry(PaletteBuffer {
                        buffer,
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
        // Stock palettes are shared across views. A custom draw also binds the
        // view slice, which can vary between cameras and upload ring buffers.
        let key = (
            entry.buffer.clone(),
            view.map(|(buffer, offset)| (buffer.clone(), offset)),
        );
        if let Some(group) = self.bindings.get_mut(&key, frame) {
            return Ok(group.clone());
        }
        let mut entries = vec![wgpu::BindGroupEntry {
            binding: 1,
            resource: entry.buffer.as_entire_binding(),
        }];
        if let Some((buffer, offset)) = view {
            entries.push(wgpu::BindGroupEntry {
                binding: 0,
                resource: wgpu::BindingResource::Buffer(wgpu::BufferBinding {
                    buffer,
                    offset,
                    size: wgpu::BufferSize::new(VIEW_UNIFORM_BYTES),
                }),
            });
        }
        let group = nara_render_core::gpu::GpuContext::create_bind_group(
            ctx.device,
            &wgpu::BindGroupDescriptor {
                label: Some("nara_skin_2d_palette"),
                layout,
                entries: &entries,
            },
        );
        self.bindings.insert(key, group.clone(), frame);
        Ok(group)
    }
}

pub(super) fn skin_entries(custom: bool) -> Vec<wgpu::BindGroupLayoutEntry> {
    let mut entries = vec![wgpu::BindGroupLayoutEntry {
        binding: 1,
        visibility: wgpu::ShaderStages::VERTEX,
        ty: wgpu::BindingType::Buffer {
            ty: wgpu::BufferBindingType::Storage { read_only: true },
            has_dynamic_offset: false,
            min_binding_size: wgpu::BufferSize::new(JOINT_BYTES),
        },
        count: None,
    }];
    if custom {
        entries.push(super::pipeline::uniform_layout_entry(
            VIEW_UNIFORM_BYTES,
            wgpu::ShaderStages::VERTEX_FRAGMENT,
            false,
        ));
    }
    entries
}

#[test]
fn downlevel_skinning_rejects_invalid_geometry_before_material_selection() {
    let palette = [Affine2::IDENTITY; 2];
    let flags = wgpu::DownlevelFlags::VERTEX_STORAGE;
    let mut limits = wgpu::Limits::default();
    let check = |flags, limits: &wgpu::Limits| {
        let device = SkinningLimits::new(flags, limits);
        assert_eq!(device.projection(None).unwrap(), Projection::Mesh);
        device.projection(Some(&palette))
    };
    assert!(matches!(
        check(wgpu::DownlevelFlags::empty(), &limits),
        Err(WgpuRenderError::Validation(_))
    ));
    limits.max_storage_buffers_per_shader_stage = 0;
    assert!(matches!(
        check(flags, &limits),
        Err(WgpuRenderError::Validation(_))
    ));
    limits.max_storage_buffers_per_shader_stage = 1;
    limits.max_storage_buffer_binding_size = 63;
    assert!(matches!(
        check(flags, &limits),
        Err(WgpuRenderError::Capacity(_))
    ));
    limits.max_storage_buffer_binding_size = 64;
    limits.max_buffer_size = 63;
    assert!(matches!(
        check(flags, &limits),
        Err(WgpuRenderError::Capacity(_))
    ));
    limits.max_buffer_size = 64;
    assert_eq!(check(flags, &limits).unwrap(), Projection::SkinnedMesh);
}
