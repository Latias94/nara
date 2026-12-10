use std::{
    collections::HashMap,
    hash::{Hash, Hasher},
};

use nara_asset::model::{MeshAsset, MorphDelta3d};
use nara_core::Vec3;

use super::morphs::streams;

type SparseCorner = (usize, [u32; 3]);

pub(super) fn weld_indices(mesh: &MeshAsset, indices: &mut [u32]) {
    let mut dense = Vec::new();
    let mut sparse = HashMap::<u32, Vec<SparseCorner>>::new();
    for (stream, delta) in mesh
        .morph_targets()
        .iter()
        .flat_map(streams)
        .flatten()
        .enumerate()
    {
        match delta {
            MorphDelta3d::Dense(values) => dense.push(values.as_slice()),
            MorphDelta3d::Sparse { indices, values } => {
                for (&vertex, &delta) in indices.iter().zip(values) {
                    if delta != Vec3::ZERO {
                        sparse
                            .entry(vertex)
                            .or_default()
                            .push((stream, key(delta.to_array())));
                    }
                }
            }
        }
    }

    let mut canonical = HashMap::new();
    let mut remap = vec![u32::MAX; mesh.positions().len()];
    for index in indices {
        let representative = &mut remap[*index as usize];
        if *representative == u32::MAX {
            let corner = Corner {
                mesh,
                vertex: *index as usize,
                dense: &dense,
                sparse: sparse.get(index).map_or(&[], Vec::as_slice),
            };
            *representative = *canonical.entry(corner).or_insert(*index);
        }
        *index = *representative;
    }
}

struct Corner<'corner, 'mesh> {
    mesh: &'mesh MeshAsset,
    vertex: usize,
    dense: &'corner [&'mesh [Vec3]],
    sparse: &'corner [SparseCorner],
}

#[derive(PartialEq, Eq, Hash)]
struct AttributeKey {
    position: [u32; 3],
    normal: Option<[u32; 3]>,
    tangent: Option<[u32; 4]>,
    uv0: Option<[u32; 2]>,
    uv1: Option<[u32; 2]>,
    color: Option<[u32; 4]>,
    skin: Option<([u16; 4], [u32; 4])>,
}

impl Corner<'_, '_> {
    fn attributes(&self) -> AttributeKey {
        let index = self.vertex;
        let attrs = self.mesh.attributes();
        AttributeKey {
            position: key(self.mesh.positions()[index].to_array()),
            normal: attrs
                .normals
                .as_ref()
                .map(|values| key(values[index].to_array())),
            tangent: attrs
                .tangents
                .as_ref()
                .map(|values| key(values[index].to_array())),
            uv0: attrs
                .tex_coords_0
                .as_ref()
                .map(|values| key(values[index].to_array())),
            uv1: attrs
                .tex_coords_1
                .as_ref()
                .map(|values| key(values[index].to_array())),
            color: attrs
                .colors
                .as_ref()
                .map(|values| key(values[index].to_array())),
            skin: attrs
                .skin
                .as_ref()
                .map(|values| (values[index].joints, key(values[index].weights))),
        }
    }

    fn dense_values(&self) -> impl Iterator<Item = [u32; 3]> + '_ {
        self.dense
            .iter()
            .map(|values| key(values[self.vertex].to_array()))
    }
}

impl PartialEq for Corner<'_, '_> {
    fn eq(&self, other: &Self) -> bool {
        self.attributes() == other.attributes()
            && self.sparse == other.sparse
            && self.dense_values().eq(other.dense_values())
    }
}

impl Eq for Corner<'_, '_> {}

impl Hash for Corner<'_, '_> {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.attributes().hash(state);
        self.sparse.hash(state);
        self.dense.len().hash(state);
        for delta in self.dense_values() {
            delta.hash(state);
        }
    }
}

fn key<const N: usize>(values: [f32; N]) -> [u32; N] {
    values.map(|value| (value + 0.0).to_bits())
}
