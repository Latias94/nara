use std::collections::{HashMap, VecDeque};

use nara_asset::convex_hull::ConvexHullError;
use nara_asset::model::{
    Indices, MeshAsset, MeshAssetError, MeshAttributes, MeshMorphTarget, MeshTopology,
    MorphDelta3d, SubMeshRange,
};
use nara_core::Vec3;

const CACHE_SIZE: usize = 32;

#[derive(Debug, thiserror::Error)]
pub enum GeometryOptimizationError {
    #[error("geometry optimization requires a triangle-list mesh")]
    UnsupportedTopology,
    #[error("invalid geometry optimization settings: {0}")]
    InvalidSettings(&'static str),
    #[error("invalid convex hull geometry or collision payload")]
    InvalidHull,
    #[error("mesh has no nondegenerate drawable triangles")]
    NoDrawableTriangles,
    #[error(transparent)]
    Mesh(#[from] MeshAssetError),
}

impl From<ConvexHullError> for GeometryOptimizationError {
    fn from(_: ConvexHullError) -> Self {
        Self::InvalidHull
    }
}

/// Returns the number of simulated post-transform misses per triangle.
#[must_use]
pub fn average_cache_miss_ratio(indices: &[u32], cache_size: usize) -> f32 {
    if indices.is_empty() {
        return 0.0;
    }
    let mut cache = VecDeque::with_capacity(cache_size.min(indices.len()));
    let mut misses = 0usize;
    for &index in indices {
        if let Some(position) = cache.iter().position(|&cached| cached == index) {
            cache.remove(position);
        } else {
            misses += 1;
        }
        cache.push_front(index);
        cache.truncate(cache_size);
    }
    misses as f32 / (indices.len() / 3).max(1) as f32
}

/// Reorders triangle faces with a Forsyth-style post-transform cache score, then compacts every
/// vertex stream in first-use order. Submesh index ranges and morph-target values are retained.
pub fn optimize_mesh_vertex_cache(
    mesh: &MeshAsset,
) -> Result<MeshAsset, GeometryOptimizationError> {
    optimize_mesh_vertex_cache_with_reorder(mesh, true)
}

/// Compacts vertex fetches and optionally optimizes the post-transform cache. Blended or
/// material-overridden primitives can preserve their authored triangle order exactly.
pub fn optimize_mesh_vertex_cache_with_reorder(
    mesh: &MeshAsset,
    allow_triangle_reorder: bool,
) -> Result<MeshAsset, GeometryOptimizationError> {
    if mesh.topology() != MeshTopology::TriangleList {
        return Err(GeometryOptimizationError::UnsupportedTopology);
    }
    let source: Vec<u32> = mesh.indices().iter().collect();
    if !allow_triangle_reorder {
        return compact_mesh(mesh, source);
    }
    let mut reordered = source.clone();
    let mut cursor = 0;
    for range in mesh.submeshes() {
        let start = range.first_index as usize;
        optimize_region(&source[cursor..start], &mut reordered[cursor..start]);
        let end = start + range.index_count as usize;
        optimize_region(&source[start..end], &mut reordered[start..end]);
        cursor = end;
    }
    optimize_region(&source[cursor..], &mut reordered[cursor..]);
    if average_cache_miss_ratio(&reordered, CACHE_SIZE)
        > average_cache_miss_ratio(&source, CACHE_SIZE)
    {
        reordered = source;
    }

    compact_mesh(mesh, reordered)
}

fn compact_mesh(
    mesh: &MeshAsset,
    reordered: Vec<u32>,
) -> Result<MeshAsset, GeometryOptimizationError> {
    compact_streams(
        mesh.positions(),
        mesh.attributes(),
        mesh.morph_targets(),
        mesh.default_morph_weights(),
        mesh.topology(),
        mesh.submeshes().to_vec(),
        reordered,
    )
}

pub(super) fn compact_streams(
    source_positions: &[Vec3],
    source_attributes: &MeshAttributes,
    source_targets: &[MeshMorphTarget],
    default_weights: &[f32],
    topology: MeshTopology,
    submeshes: Vec<SubMeshRange>,
    reordered: Vec<u32>,
) -> Result<MeshAsset, GeometryOptimizationError> {
    let mut remap = vec![u32::MAX; source_positions.len()];
    let mut vertex_order = Vec::new();
    let mut output_indices = Vec::with_capacity(reordered.len());
    for old in reordered {
        let old_index = old as usize;
        let new = if remap[old_index] == u32::MAX {
            let new = vertex_order.len() as u32;
            remap[old_index] = new;
            vertex_order.push(old_index);
            new
        } else {
            remap[old_index]
        };
        output_indices.push(new);
    }

    let positions = vertex_order
        .iter()
        .map(|&index| source_positions[index])
        .collect();
    let attributes = MeshAttributes {
        normals: remap_stream(&source_attributes.normals, &vertex_order),
        tangents: remap_stream(&source_attributes.tangents, &vertex_order),
        tex_coords_0: remap_stream(&source_attributes.tex_coords_0, &vertex_order),
        tex_coords_1: remap_stream(&source_attributes.tex_coords_1, &vertex_order),
        colors: remap_stream(&source_attributes.colors, &vertex_order),
        skin: remap_stream(&source_attributes.skin, &vertex_order),
    };
    let targets: Vec<_> = source_targets
        .iter()
        .map(|target| MeshMorphTarget {
            positions: remap_morph(&target.positions, &remap, &vertex_order),
            normals: remap_morph(&target.normals, &remap, &vertex_order),
            tangents: remap_morph(&target.tangents, &remap, &vertex_order),
        })
        .collect();
    let indices = if vertex_order.len() <= usize::from(u16::MAX) + 1 {
        Indices::U16(
            output_indices
                .into_iter()
                .map(|index| index as u16)
                .collect(),
        )
    } else {
        Indices::U32(output_indices)
    };
    Ok(
        MeshAsset::from_streams(positions, indices, attributes, topology, submeshes)?
            .with_morph_targets(targets, default_weights.to_vec())?,
    )
}

fn remap_stream<T: Copy>(source: &Option<Vec<T>>, vertex_order: &[usize]) -> Option<Vec<T>> {
    source
        .as_ref()
        .map(|values| vertex_order.iter().map(|&index| values[index]).collect())
}

fn remap_morph(
    source: &Option<MorphDelta3d>,
    remap: &[u32],
    vertex_order: &[usize],
) -> Option<MorphDelta3d> {
    source.as_ref().map(|delta| match delta {
        MorphDelta3d::Dense(values) => {
            MorphDelta3d::Dense(vertex_order.iter().map(|&index| values[index]).collect())
        }
        MorphDelta3d::Sparse { indices, values } => {
            let mut rows: Vec<_> = indices
                .iter()
                .copied()
                .zip(values.iter().copied())
                .filter_map(|(old, value)| {
                    let new = remap[old as usize];
                    (new != u32::MAX).then_some((new, value))
                })
                .collect();
            rows.sort_unstable_by_key(|(index, _)| *index);
            MorphDelta3d::Sparse {
                indices: rows.iter().map(|(index, _)| *index).collect(),
                values: rows.into_iter().map(|(_, value)| value).collect(),
            }
        }
    })
}

#[derive(Default)]
struct Adjacency {
    faces: Vec<(usize, usize)>,
    score: f32,
}

fn optimize_region(source: &[u32], output: &mut [u32]) {
    let (original, _) = source.as_chunks::<3>();
    if original.len() < 2 {
        return;
    }
    let mut remap = HashMap::new();
    let mut active: Vec<Adjacency> = Vec::new();
    let mut slots = vec![[0; 3]; original.len()];
    let mut faces = Vec::with_capacity(original.len());
    for (face, vertices) in original.iter().enumerate() {
        faces.push(std::array::from_fn::<_, 3, _>(|lane| {
            let vertex = *remap.entry(vertices[lane]).or_insert_with(|| {
                active.push(Adjacency::default());
                active.len() - 1
            });
            let neighbors = &mut active[vertex].faces;
            slots[face][lane] = neighbors.len();
            neighbors.push((face, lane));
            vertex
        }));
    }
    let locality: [f32; CACHE_SIZE + 1] = std::array::from_fn(|position| match position {
        ..3 => 0.75,
        CACHE_SIZE.. => 0.0,
        _ => (1.0 - (position - 3) as f32 / (CACHE_SIZE - 3) as f32).powf(1.5),
    });
    for vertex in &mut active {
        vertex.score = score_vertex(0.0, vertex.faces.len());
    }
    let mut live = vec![true; faces.len()];
    let mut cache = VecDeque::<usize>::with_capacity(CACHE_SIZE + 3);
    let mut visited = vec![usize::MAX; faces.len()];
    let mut cursor = 0;
    for (i, target) in output.as_chunks_mut::<3>().0.iter_mut().enumerate() {
        let mut best = None::<(f32, usize)>;
        for &vertex in &cache {
            // Bound the work at high-valence hubs. Regular meshes score the entire one-ring.
            for &(face, _) in active[vertex].faces.iter().take(CACHE_SIZE) {
                if visited[face] == i {
                    continue;
                }
                visited[face] = i;
                let score = faces[face].iter().map(|&v| active[v].score).sum::<f32>();
                if best.is_none_or(|(value, index)| score > value || score == value && face < index)
                {
                    best = Some((score, face));
                }
            }
        }
        let face = best.map_or_else(
            || {
                while !live[cursor] {
                    cursor += 1;
                }
                cursor
            },
            |(_, index)| index,
        );
        live[face] = false;
        *target = original[face];
        for (lane, vertex) in faces[face].into_iter().enumerate() {
            let neighbors = &mut active[vertex].faces;
            let slot = slots[face][lane];
            neighbors.swap_remove(slot);
            if let Some(&(moved, lane)) = neighbors.get(slot) {
                slots[moved][lane] = slot;
            }
            if let Some(position) = cache.iter().position(|&cached| cached == vertex) {
                cache.remove(position);
            }
            cache.push_front(vertex);
        }
        while cache.len() > CACHE_SIZE {
            if let Some(vertex) = cache.pop_back() {
                active[vertex].score = score_vertex(0.0, active[vertex].faces.len());
            }
        }
        for (position, &vertex) in cache.iter().enumerate() {
            active[vertex].score = score_vertex(locality[position], active[vertex].faces.len());
        }
    }
    if average_cache_miss_ratio(output, CACHE_SIZE) > average_cache_miss_ratio(source, CACHE_SIZE) {
        output.copy_from_slice(source);
    }
}

fn score_vertex(locality: f32, live_triangles: usize) -> f32 {
    if live_triangles == 0 {
        -1.0
    } else {
        locality + 2.0 / (live_triangles as f32).sqrt()
    }
}
