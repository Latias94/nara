use std::collections::HashMap;

use nara_asset::model::{MeshAsset, MorphDelta3d};
use nara_core::{Aabb3d, Vec3};

use nara_render_core::gpu::mesh_asset::MeshKey;

/// Packs one copy of each active mesh's morph streams and a weight slice per draw.
/// Indices, float bits, and stream headers share a storage binding in the frame ring.
#[derive(Default)]
pub(super) struct MorphFrame {
    meshes: HashMap<MeshKey, Option<MorphMesh>>,
    pub(super) words: Vec<u32>,
    current_words: usize,
    pub(super) capacity_exceeded: bool,
}

impl MorphFrame {
    pub(super) fn clear(&mut self) {
        self.words.clear();
        self.current_words = 0;
        self.capacity_exceeded = false;
        for data in self.meshes.values_mut().flatten() {
            data.frame_offset = None;
        }
    }

    pub(super) fn reset_previous(&mut self) {
        if self.words.len() == self.current_words {
            return;
        }
        self.words.truncate(self.current_words);
        for data in self.meshes.values_mut().flatten() {
            if data
                .frame_offset
                .is_some_and(|offset| offset as usize >= self.current_words)
            {
                data.frame_offset = None;
            }
        }
    }

    pub(super) fn retain_meshes(&mut self, mut active: impl FnMut(&MeshKey) -> bool) {
        self.meshes.retain(|mesh, _| active(mesh));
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
        if weights.clone().all(|value| value == 0.0) {
            return ([0; 4], Some(mesh_asset.bounds()));
        }
        let packed = self
            .meshes
            .entry(mesh.clone())
            .or_insert_with(|| MorphMesh::pack(mesh_asset));
        let Some((draw, bounds)) = packed.as_mut().and_then(|packed| {
            let mesh_offset = packed.frame_offset(&mut self.words)?;
            let count = packed.displacement.len();
            let weight_offset =
                append_words(&mut self.words, weights.clone().map(f32::to_bits), count)?;
            let bounds = displaced_bounds(mesh_asset.bounds(), &packed.displacement, weights);
            Some((
                [mesh_offset, weight_offset, u32::try_from(count).ok()?, 0],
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
        let mesh = self
            .meshes
            .entry(mesh.clone())
            .or_insert_with(|| MorphMesh::pack(&mesh.0))
            .as_mut()?;
        let mesh_offset = mesh.frame_offset(&mut self.words)?;
        let weight_offset = append_words(&mut self.words, weights.iter().copied(), weights.len())?;
        Some([
            mesh_offset,
            weight_offset,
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
    fn frame_offset(&mut self, words: &mut Vec<u32>) -> Option<u32> {
        if let Some(offset) = self.frame_offset {
            return Some(offset);
        }
        let offset = append_words(words, self.words.iter().copied(), self.words.len())?;
        self.frame_offset = Some(offset);
        Some(offset)
    }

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
