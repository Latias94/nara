use crate::ModelImportWarning as Warning;
use baozi::scene::{Material, ShadingModel, TextureRole};
use nara_asset::{model::MeshAsset, source::content_digest};
use std::collections::{HashMap, HashSet};

#[derive(Default)]
pub(super) struct Audit {
    visited: HashSet<(usize, usize)>,
    materials: HashSet<usize>,
    hashes: HashMap<[u8; 32], (usize, usize)>,
}

impl Audit {
    pub(super) fn record(
        &mut self,
        mesh_ordinal: usize,
        primitive: usize,
        mesh: &MeshAsset,
        material: Option<(&Material, &str)>,
        warnings: &mut Vec<Warning>,
    ) {
        if !self.visited.insert((mesh_ordinal, primitive)) {
            return;
        }
        let attrs = mesh.attributes();
        let channels = [&attrs.tex_coords_0, &attrs.tex_coords_1];
        if let Some((mat, slot)) = material
            && let Some(ordinal) = mat.source_index
            && mat.shading_model == ShadingModel::PbrMetallicRoughness
            && attrs.colors.is_none()
            && channels.iter().any(|uv| uv.is_some())
            && mat.binding(TextureRole::BaseColor).is_none()
            && self.materials.insert(ordinal as usize)
        {
            warnings.push(Warning::MissingBaseColorTexture {
                slot: slot.to_owned(),
                material_ordinal: ordinal as usize,
                material_name: mat.name.clone().unwrap_or_default(),
            });
        }
        let total_triangles = mesh.indices().len() / 3;
        let mut indices = mesh.indices().iter().map(|i| i as usize);
        let mut degenerate_count = 0;
        while let (Some(a), Some(b), Some(c)) = (indices.next(), indices.next(), indices.next()) {
            if channels.iter().filter_map(|uv| uv.as_ref()).any(|uv| {
                let [a, b, c] = [a, b, c].map(|i| uv[i].as_dvec2());
                (b - a).perp_dot(c - a).abs() * 0.5 < 1e-8
            }) {
                degenerate_count += 1;
            }
        }
        if degenerate_count > 0 {
            warnings.push(Warning::DegenerateUvTriangles {
                mesh_ordinal,
                primitive,
                degenerate_count,
                total_triangles,
            });
        }
        let hash = geometry_hash(mesh);
        let (primary_mesh_ordinal, primary_primitive) =
            *self.hashes.entry(hash).or_insert((mesh_ordinal, primitive));
        if (primary_mesh_ordinal, primary_primitive) != (mesh_ordinal, primitive) {
            use std::fmt::Write;
            let mut geometry_hash = String::with_capacity(64);
            for byte in hash {
                let _ = write!(geometry_hash, "{byte:02x}");
            }
            warnings.push(Warning::DuplicateGeometry {
                primary_mesh_ordinal,
                primary_primitive,
                duplicate_mesh_ordinal: mesh_ordinal,
                duplicate_primitive: primitive,
                geometry_hash,
            });
        }
    }
}

// Canonical cooked vertex streams, independent of index width, material and placement.
fn geometry_hash(mesh: &MeshAsset) -> [u8; 32] {
    let a = mesh.attributes();
    let mut bytes = Vec::new();
    bytes.extend((mesh.positions().len() as u64).to_le_bytes());
    for stream in [Some(mesh.positions()), a.normals.as_deref()] {
        bytes.push(u8::from(stream.is_some()));
        for v in stream.unwrap_or_default() {
            bytes.extend(
                v.to_array()
                    .into_iter()
                    .flat_map(|c| (c + 0.0).to_le_bytes()),
            );
        }
    }
    for stream in [&a.tex_coords_0, &a.tex_coords_1] {
        bytes.push(u8::from(stream.is_some()));
        for v in stream.iter().flatten() {
            bytes.extend(
                v.to_array()
                    .into_iter()
                    .flat_map(|c| (c + 0.0).to_le_bytes()),
            );
        }
    }
    bytes.extend(mesh.indices().iter().flat_map(u32::to_le_bytes));
    content_digest(&bytes)
}
