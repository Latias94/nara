use crate::gpu::GpuResult;
use crate::gpu::bindings;
use std::collections::HashMap;

use nara_asset::model::MeshAsset;
use nara_core::Aabb3d;

use nara_render_core::gpu::mesh_asset::MeshKey;

struct CachedMorph {
    packed: MorphMesh,
    frame_offset: Option<u32>,
}

/// One storage binding with an immutable mesh prefix and compact per-target weights.
/// The CPU weight list never contains vertex deltas.
#[derive(Default)]
pub(super) struct MorphFrame {
    meshes: HashMap<MeshKey, Option<CachedMorph>>,
    pub(super) words: Vec<u32>,
    pub(super) current_words: usize,
    static_words: u32,
    weight_base: u32,
    pub(super) capacity_exceeded: bool,
}
impl MorphFrame {
    pub(super) fn clear(&mut self) {
        self.words.clear();
        self.current_words = 0;
        self.static_words = 0;
        self.capacity_exceeded = false;
        for mesh in self.meshes.values_mut().flatten() {
            mesh.frame_offset = None;
        }
    }
    pub(super) fn reset_previous(&mut self) {
        self.words.truncate(self.current_words);
    }
    pub(super) fn weight_index(&self, offset: u32) -> usize {
        (offset - self.weight_base) as usize
    }
    pub(super) fn finish(
        &mut self,
        data: &mut [super::instances::DrawData],
        dirty: &mut std::collections::BTreeSet<usize>,
    ) -> Result<(), &'static str> {
        self.meshes
            .retain(|_, mesh| mesh.as_ref().is_some_and(|m| m.frame_offset.is_some()));
        // Only membership changes can move the weight region. Keep draw slots clean during animation.
        if self.weight_base != self.static_words {
            for (slot, draw) in data.iter_mut().enumerate() {
                if draw.morph[2] != 0 {
                    draw.morph[1] = self
                        .static_words
                        .checked_add(draw.morph[1] - self.weight_base)
                        .ok_or("3D morph weights")?;
                    dirty.insert(slot);
                }
            }
            self.weight_base = self.static_words;
        }
        Ok(())
    }
    pub(super) fn append(&mut self, mesh: &MeshKey, weights: &[f32]) -> ([u32; 4], Option<Aabb3d>) {
        let mesh_asset = &mesh.0;
        let weights =
            mesh_asset
                .default_morph_weights()
                .iter()
                .enumerate()
                .map(|(index, &default)| {
                    weights
                        .get(index)
                        .copied()
                        .filter(|value| value.is_finite())
                        .unwrap_or(default)
                });
        if mesh_asset.morph_targets().is_empty() {
            return ([0; 4], Some(mesh_asset.bounds()));
        }
        let packed = self.meshes.entry(mesh.clone()).or_insert_with(|| {
            MorphMesh::pack(mesh_asset).map(|packed| CachedMorph {
                packed,
                frame_offset: None,
            })
        });
        let Some((draw, bounds)) = packed.as_mut().and_then(|mesh| {
            let mesh_offset = match mesh.frame_offset {
                Some(offset) => offset,
                None => {
                    let offset = self.static_words;
                    self.static_words =
                        offset.checked_add(u32::try_from(mesh.packed.words.len()).ok()?)?;
                    mesh.frame_offset = Some(offset);
                    offset
                }
            };
            if weights.clone().all(|weight| weight == 0.) {
                return Some(([0; 4], Some(mesh_asset.bounds())));
            }
            let count = mesh.packed.displacement.len();
            let weight_offset =
                append_words(&mut self.words, weights.clone().map(f32::to_bits), count)?;
            let bounds = displaced_bounds(mesh_asset.bounds(), &mesh.packed.displacement, weights);
            Some((
                [
                    mesh_offset,
                    self.weight_base.checked_add(weight_offset)?,
                    u32::try_from(count).ok()?,
                    0,
                ],
                bounds,
            ))
        }) else {
            self.capacity_exceeded = true;
            return ([0; 4], None);
        };
        self.current_words = self.words.len();
        (draw, bounds)
    }

    /// Shares the mesh's delta streams with the current pose, even if its weights are now zero.
    pub(super) fn append_previous(&mut self, mesh: &MeshKey, weights: &[u32]) -> Option<[u32; 4]> {
        let mesh = self.meshes.get(mesh)?.as_ref()?;
        let mesh_offset = mesh.frame_offset?;
        let weight_offset = append_words(&mut self.words, weights.iter().copied(), weights.len())?;
        Some([
            mesh_offset,
            self.weight_base.checked_add(weight_offset)?,
            u32::try_from(weights.len()).ok()?,
            0,
        ])
    }
}

use nara_render_core::gpu::{RenderPassContext, WgpuRenderError};
use nara_render_data_3d::morph_packing::{MorphMesh, append_words, displaced_bounds};
use std::sync::{Arc, Weak};

pub(super) struct MorphSource<'a> {
    pub(super) buffer: &'a wgpu::Buffer,
    pub(super) binding: super::frame::Binding,
    pub(super) current_only: bool,
}

#[derive(Default)]
pub(super) struct MorphArena {
    buffer: Option<wgpu::Buffer>,
    // Weak identity prevents pointer reuse without pinning asset generations.
    resident: HashMap<u32, Weak<MeshAsset>>,
    pub(super) pending_copy: bool,
    pub(super) copied_current_morph: bool,
}
impl MorphArena {
    pub(super) fn prepare(
        &mut self,
        context: &mut RenderPassContext<'_>,
        frame: &MorphFrame,
        source: MorphSource<'_>,
    ) -> GpuResult<Option<wgpu::Buffer>> {
        if frame.capacity_exceeded {
            return Err(WgpuRenderError::Capacity("3D morph streams"));
        }
        if frame.static_words == 0 {
            *self = Self::default();
            return Ok(None);
        }
        let limits = context.device.limits();
        let max = limits
            .max_storage_buffer_binding_size
            .min(limits.max_buffer_size);
        let start = u64::from(frame.static_words) * 4;
        let bytes = source.binding.size.get();
        let size = start + bytes;
        if size > max {
            return Err(WgpuRenderError::Capacity("3D morph arena"));
        }
        // Queue writes precede encoded commands. Never overwrite the static region of
        // another destination already recorded against a different mesh layout.
        if self.buffer.as_ref().is_none_or(|b| b.size() < size)
            || self.resident.len() != frame.meshes.len()
            || frame.meshes.iter().any(|(key, m)| {
                m.as_ref()
                    .and_then(|m| m.frame_offset)
                    .and_then(|at| self.resident.get(&at))
                    .is_none_or(|weak| weak.as_ptr() != Arc::as_ptr(&key.0))
            })
        {
            let buffer = bindings::buffer(
                context,
                "nara_3d_morph_arena",
                size.next_power_of_two().min(max),
                bindings::STORAGE_UPLOAD | wgpu::BufferUsages::COPY_SRC,
            );
            // Repack existing ranges on the GPU. Keep the weak references alive until
            // all pointer comparisons are complete, including on asset replacement.
            let previous: HashMap<_, _> = self
                .resident
                .iter()
                .map(|(&at, mesh)| (mesh.as_ptr(), at))
                .collect();
            let mut resident = HashMap::with_capacity(frame.meshes.len());
            for (key, mesh) in &frame.meshes {
                let mesh = mesh
                    .as_ref()
                    .ok_or(WgpuRenderError::Capacity("3D morph streams"))?;
                let at = mesh.frame_offset.expect("active morph stream");
                let dst = u64::from(at) * 4;
                if let Some(&src) = previous.get(&Arc::as_ptr(&key.0)) {
                    context.encoder.copy_buffer_to_buffer(
                        self.buffer.as_ref().expect("resident morph buffer"),
                        u64::from(src) * 4,
                        &buffer,
                        dst,
                        mesh.packed.words.len() as u64 * 4,
                    );
                    self.pending_copy = true;
                } else {
                    let data = bytemuck::cast_slice(&mesh.packed.words);
                    context.write_buffer(&buffer, dst, data);
                    context.record_static_morph_upload(data.len());
                }
                resident.insert(at, Arc::downgrade(&key.0));
            }
            self.resident = resident;
            self.buffer = Some(buffer);
            self.copied_current_morph = false;
        }
        // A history copy also populates the same current prefix.
        if !source.current_only || !self.copied_current_morph {
            context.encoder.copy_buffer_to_buffer(
                source.buffer,
                source.binding.offset,
                self.buffer.as_ref().expect("resident morph buffer"),
                start,
                bytes,
            );
            self.copied_current_morph = true;
        }
        Ok(self.buffer.clone())
    }
}
