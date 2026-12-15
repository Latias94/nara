use std::collections::HashMap;

use nara_asset::model::{MeshAsset, MorphDelta3d};
use nara_core::{Aabb3d, Vec3};

use nara_render_core::gpu::mesh_asset::MeshKey;

/// One storage binding with an immutable mesh prefix and compact per-target weights.
/// The CPU weight list never contains vertex deltas.
#[derive(Default)]
pub(super) struct MorphFrame {
    meshes: HashMap<MeshKey, Option<MorphMesh>>,
    pub(super) words: Vec<u32>,
    current_words: usize,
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
        let packed = self
            .meshes
            .entry(mesh.clone())
            .or_insert_with(|| MorphMesh::pack(mesh_asset));
        let Some((draw, bounds)) = packed.as_mut().and_then(|packed| {
            let mesh_offset = match packed.frame_offset {
                Some(offset) => offset,
                None => {
                    let offset = self.static_words;
                    self.static_words =
                        offset.checked_add(u32::try_from(packed.words.len()).ok()?)?;
                    packed.frame_offset = Some(offset);
                    offset
                }
            };
            if weights.clone().all(|weight| weight == 0.) {
                return Some(([0; 4], Some(mesh_asset.bounds())));
            }
            let count = packed.displacement.len();
            let weight_offset =
                append_words(&mut self.words, weights.clone().map(f32::to_bits), count)?;
            let bounds = displaced_bounds(mesh_asset.bounds(), &packed.displacement, weights);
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

struct MorphMesh {
    words: Vec<u32>,
    displacement: Vec<Option<Aabb3d>>,
    frame_offset: Option<u32>,
}

// Every target has three (offset, count) pairs, for position, normal, and tangent deltas.
// Sparse payloads put the source vertex index before its three float words.
const WORDS_PER_TARGET: usize = 6;
const SPARSE: u32 = 1 << 31;

impl MorphMesh {
    fn pack(mesh: &MeshAsset) -> Option<Self> {
        let targets = mesh.morph_targets();
        let mut words = vec![0; targets.len().checked_mul(WORDS_PER_TARGET)?];
        let mut displacement = Vec::with_capacity(targets.len());
        for (target_index, target) in targets.iter().enumerate() {
            displacement.push(target.positions.as_ref().and_then(delta_bounds));
            let streams = [&target.positions, &target.normals, &target.tangents];
            for (stream_index, stream) in streams.into_iter().enumerate() {
                let Some(stream) = stream else { continue };
                let header = target_index * WORDS_PER_TARGET + stream_index * 2;
                let (offset, tagged_count) = append_stream(&mut words, stream)?;
                words[header] = offset;
                words[header + 1] = tagged_count;
            }
        }
        Some(Self {
            words,
            displacement,
            frame_offset: None,
        })
    }
}

fn append_stream(words: &mut Vec<u32>, stream: &MorphDelta3d) -> Option<(u32, u32)> {
    let (len, sparse) = match stream {
        MorphDelta3d::Dense(values) => (values.len(), false),
        MorphDelta3d::Sparse { values, .. } => (values.len(), true),
    };
    let count = u32::try_from(len).ok().filter(|&count| count < SPARSE)?;
    let offset = match stream {
        MorphDelta3d::Dense(values) => append_words(
            words,
            values
                .iter()
                .flat_map(|value| value.to_array().map(f32::to_bits)),
            len.checked_mul(3)?,
        ),
        MorphDelta3d::Sparse { indices, values } => append_words(
            words,
            indices.iter().zip(values).flat_map(|(&index, value)| {
                let [x, y, z] = value.to_array().map(f32::to_bits);
                [index, x, y, z]
            }),
            len.checked_mul(4)?,
        ),
    }?;
    Some((offset, count | if sparse { SPARSE } else { 0 }))
}

fn append_words(
    words: &mut Vec<u32>,
    values: impl Iterator<Item = u32>,
    count: usize,
) -> Option<u32> {
    let offset = u32::try_from(words.len()).ok()?;
    offset.checked_add(u32::try_from(count).ok()?)?;
    words.extend(values);
    Some(offset)
}

fn delta_bounds(stream: &MorphDelta3d) -> Option<Aabb3d> {
    let (values, initial) = match stream {
        MorphDelta3d::Dense(values) => (values, *values.first()?),
        MorphDelta3d::Sparse { values, .. } => (values, Vec3::ZERO),
    };
    let (min, max) = values
        .iter()
        .fold((initial, initial), |(min, max), &value| {
            (min.min(value), max.max(value))
        });
    Aabb3d::new(min, max)
}

fn displaced_bounds(
    base: Aabb3d,
    displacement: &[Option<Aabb3d>],
    weights: impl Iterator<Item = f32>,
) -> Option<Aabb3d> {
    let (mut low, mut high) = (base.min(), base.max());
    for (bounds, weight) in displacement.iter().zip(weights) {
        if let Some(bounds) = bounds
            && weight != 0.0
        {
            let first = bounds.min() * weight;
            let last = bounds.max() * weight;
            // Round each product and accumulation outward, including the GPU's fused form.
            low = rounded(
                low + rounded(first.min(last), f32::next_down),
                f32::next_down,
            );
            high = rounded(high + rounded(first.max(last), f32::next_up), f32::next_up);
        }
    }
    Aabb3d::new(low, high)
}

fn rounded(value: Vec3, outward: fn(f32) -> f32) -> Vec3 {
    Vec3::from_array(value.to_array().map(outward))
}

use nara_render_core::gpu::{RenderPassContext, WgpuRenderError};
use std::sync::{Arc, Weak};

#[derive(Default)]
pub(super) struct MorphArena {
    buffer: Option<wgpu::Buffer>,
    // Weak identity prevents pointer reuse without pinning asset generations.
    resident: HashMap<u32, Weak<MeshAsset>>,
    pub(super) pending_copy: bool,
}
impl MorphArena {
    pub(super) fn prepare(
        &mut self,
        context: &mut RenderPassContext<'_>,
        frame: &MorphFrame,
        staging: &wgpu::Buffer,
        offset: u64,
    ) -> Result<Option<wgpu::Buffer>, WgpuRenderError> {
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
        let bytes = frame.words.len() as u64 * 4;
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
            let buffer = context.create_buffer(&wgpu::BufferDescriptor {
                label: Some("nara_3d_morph_arena"),
                size: size.next_power_of_two().min(max),
                usage: wgpu::BufferUsages::STORAGE
                    | wgpu::BufferUsages::COPY_DST
                    | wgpu::BufferUsages::COPY_SRC,
                mapped_at_creation: false,
            });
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
                        mesh.words.len() as u64 * 4,
                    );
                    self.pending_copy = true;
                } else {
                    let data = bytemuck::cast_slice(&mesh.words);
                    context.write_buffer(&buffer, dst, data);
                    context.record_static_morph_upload(data.len());
                }
                resident.insert(at, Arc::downgrade(&key.0));
            }
            self.resident = resident;
            self.buffer = Some(buffer);
        }
        if bytes != 0 {
            context.encoder.copy_buffer_to_buffer(
                staging,
                offset,
                self.buffer.as_ref().expect("resident morph buffer"),
                start,
                bytes,
            );
        }
        Ok(self.buffer.clone())
    }
}
