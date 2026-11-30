use std::collections::{HashMap, hash_map::Entry};

use baozi::{
    Scene, SceneSpace,
    formats::gltf::{mesh_source_index, node_source_index, skin_source_index},
    postprocess::{
        ConvertSpace, GenerateNormals, NormalMode, OptimizeMeshes, PassContext, PostProcessPass,
        Triangulate,
    },
    scene::{Material, MaterialId, MorphMode, NodeId},
};
use nara_asset::{
    AssetProductRef, ImportContext, ImportError, ImportedProduct, NpakEntryKind,
    model::{ModelNode, ModelPrimitive, ModelSkin},
};
use nara_core::{Affine3A, EntityUuid, Mat4};

mod attachment;
mod mesh;
mod skin;
#[cfg(test)]
mod tests;

pub(super) fn prepare(mut scene: Scene, format: &str) -> Result<Scene, ImportError> {
    let mut pass = PassContext::new(None);
    Triangulate
        .run(&mut scene, &mut pass)
        .map_err(ImportError::adapter)?;
    if let Some(diagnostic) = pass.diagnostics().first() {
        return Err(invalid(&diagnostic.message));
    }
    if format == "obj" {
        // Baozi batches OBJ triangles and polygons separately. Keep compatible adjacent draws
        // together after both have been lowered to triangle lists.
        OptimizeMeshes::default()
            .run(&mut scene, &mut pass)
            .map_err(ImportError::adapter)?;
    }
    ConvertSpace::wgpu()
        .run(&mut scene, &mut pass)
        .map_err(ImportError::adapter)?;

    let mode = if format == "gltf" {
        if scene
            .meshes
            .iter()
            .flat_map(|mesh| &mesh.primitives)
            .any(|primitive| primitive.material.is_none())
        {
            let default = scene.add_material(Material::pbr_metallic_roughness(Default::default()));
            for primitive in scene
                .meshes
                .iter_mut()
                .flat_map(|mesh| &mut mesh.primitives)
            {
                primitive.material.get_or_insert(default);
            }
        }
        // The importer's glTF policy discards tangents on primitives without authored normals.
        NormalMode::Flat
    } else {
        NormalMode::Smooth {
            max_angle_radians: std::f32::consts::PI,
        }
    };
    GenerateNormals::new(mode)
        .run(&mut scene, &mut pass)
        .map_err(ImportError::adapter)?;
    mesh::prepare_tangents(&mut scene)?;
    scene.validate().map_err(ImportError::adapter)?;
    debug_assert_eq!(scene.space, SceneSpace::WGPU);
    Ok(scene)
}

#[derive(Debug)]
pub(super) struct EncodedGeometry {
    pub(super) nodes: Vec<ModelNode>,
    pub(super) instance_nodes: Vec<usize>,
}

pub(super) fn encode(
    scene: &Scene,
    format: &str,
    ctx: &ImportContext<'_>,
    materials: &HashMap<MaterialId, AssetProductRef>,
    products: &mut Vec<ImportedProduct>,
) -> Result<EncodedGeometry, ImportError> {
    let mut nodes = Vec::with_capacity(scene.nodes.len());
    for (index, node) in scene.nodes_iter() {
        nodes.push(ModelNode {
            id: node_id(scene, format, ctx, index)?,
            name: node.name.clone().unwrap_or_default(),
            parent: node.parent.map(|parent| parent.0),
            local_transform: affine(node.transform.to_matrix())?,
            primitives: Vec::new(),
            skin: None,
            morph_weights: None,
            camera: attachment::camera(scene, &node.cameras)?,
            light: attachment::light(scene, &node.lights)?,
        });
    }

    let mut staged = Vec::new();
    let mut skins = HashMap::new();
    let mut shortest_palettes = HashMap::new();
    for instance in &scene.mesh_instances {
        let Some(id) = instance.skin else { continue };
        let source = &scene[id];
        let skin = match skins.entry(id) {
            Entry::Occupied(entry) => entry.into_mut(),
            Entry::Vacant(entry) => entry.insert(skin::encode(
                source,
                &source_key("skeleton", format, skin_source_index(scene, id), id.index()),
                &nodes,
                ctx,
                &mut staged,
            )?),
        };
        // Validating against the shortest palette checks every numeric joint slot for all
        // skinned placements of the same mesh.
        match shortest_palettes.entry(instance.mesh) {
            Entry::Vacant(entry) => {
                entry.insert((id, skin.asset.joints().len()));
            }
            Entry::Occupied(mut entry) if skin.asset.joints().len() < entry.get().1 => {
                entry.insert((id, skin.asset.joints().len()));
            }
            Entry::Occupied(_) => {}
        }
    }

    let mut meshes = HashMap::new();
    let mut instance_nodes = Vec::with_capacity(scene.mesh_instances.len());
    for instance in &scene.mesh_instances {
        if instance.instance_transforms.is_some() {
            return Err(ImportError::adapter(UnsupportedGeometry(
                "GPU mesh instancing",
            )));
        }
        let index = instance.node.index();
        let skin = instance.skin.map(|id| &skins[&id]);
        let mesh = &scene[instance.mesh];
        let source_index = mesh_source_index(scene, instance.mesh);
        let mesh_index = source_index.map_or(instance.mesh.index(), |source| source as usize);
        let primitives = match meshes.entry((instance.mesh, skin.is_some())) {
            Entry::Occupied(entry) => entry.into_mut(),
            Entry::Vacant(entry) => {
                if mesh
                    .morph_targets
                    .iter()
                    .any(|target| target.mode != MorphMode::Relative)
                {
                    return Err(ImportError::adapter(UnsupportedGeometry(
                        "absolute morph targets",
                    )));
                }
                let skeleton = skin.map(|_| &skins[&shortest_palettes[&instance.mesh].0].asset);
                let key = source_key("mesh", format, source_index, instance.mesh.index());
                let mut primitives = Vec::with_capacity(mesh.primitives.len());
                for (index, primitive) in mesh.primitives.iter().enumerate() {
                    let asset = mesh::convert(primitive, &mesh.default_morph_weights, skeleton)
                        .map_err(|source| MeshProductError {
                            mesh: mesh_index,
                            primitive: index,
                            source,
                        })
                        .map_err(ImportError::adapter)?;
                    let variant = if skeleton.is_some() { ":skinned" } else { "" };
                    let reference = ctx.named_subproduct(&format!("{key}:{index}{variant}"))?;
                    let material =
                        primitive
                            .material
                            .map(|id| {
                                materials.get(&id).copied().ok_or_else(|| invalid(format!(
                            "mesh {mesh_index}, primitive {index} has no encoded material"
                        )))
                            })
                            .transpose()?;
                    staged.push(ImportedProduct::new(
                        reference,
                        NpakEntryKind::Mesh,
                        asset.encode_cooked().map_err(ImportError::adapter)?,
                        Vec::new(),
                    ));
                    primitives.push(ModelPrimitive {
                        mesh: reference,
                        material,
                    });
                }
                if primitives.is_empty() {
                    return Err(invalid(format!(
                        "mesh {mesh_index} has no drawable primitives"
                    )));
                }
                entry.insert(primitives)
            }
        };
        let skin = skin.map(|skin| ModelSkin {
            skeleton: skin.reference,
            joints: skin.joints.clone(),
        });
        if nodes[index].primitives.is_empty() {
            nodes[index].primitives.clone_from(primitives);
            nodes[index].skin = skin;
            nodes[index]
                .morph_weights
                .clone_from(&instance.morph_weights);
            instance_nodes.push(index);
        } else {
            // An additional placement has a palette and morph weights in its own model row.
            instance_nodes.push(nodes.len());
            nodes.push(ModelNode {
                id: super::node_id(ctx, &source_key("node", format, None, nodes.len()))?,
                name: mesh.name.clone().unwrap_or_default(),
                parent: Some(instance.node.0),
                local_transform: Affine3A::IDENTITY,
                primitives: primitives.clone(),
                skin,
                morph_weights: instance.morph_weights.clone(),
                camera: None,
                light: None,
            });
        }
    }
    products.extend(staged);
    Ok(EncodedGeometry {
        nodes,
        instance_nodes,
    })
}

fn source_key(kind: &str, format: &str, source: Option<u32>, row: usize) -> String {
    match (source, format) {
        // glTF ordinals and the new OBJ object-based rows can both differ from the old rows.
        (Some(index), _) => format!("{kind}:gltf:{index}"),
        (None, "gltf") => format!("{kind}:gltf:generated:{row}"),
        (None, "obj") => format!("{kind}:obj:{row}"),
        (None, _) => format!("{kind}:{row}"),
    }
}

fn node_id(
    scene: &Scene,
    format: &str,
    ctx: &ImportContext<'_>,
    id: NodeId,
) -> Result<EntityUuid, ImportError> {
    super::node_id(
        ctx,
        &source_key("node", format, node_source_index(scene, id), id.index()),
    )
}

#[derive(Debug, thiserror::Error)]
#[error("mesh {mesh}, primitive {primitive}: {source}")]
struct MeshProductError {
    mesh: usize,
    primitive: usize,
    source: ImportError,
}

#[derive(Debug, thiserror::Error)]
#[error("Nara model products do not support {0}")]
struct UnsupportedGeometry(&'static str);

fn node_index(index: usize) -> Result<u32, ImportError> {
    u32::try_from(index).map_err(ImportError::adapter)
}

fn affine(matrix: baozi::Mat4) -> Result<Affine3A, ImportError> {
    if !matrix.is_finite() || !matrix.is_affine() {
        return Err(invalid("model transform must be finite and affine"));
    }
    Ok(Affine3A::from_mat4(Mat4::from_cols_array_2d(
        &matrix.columns,
    )))
}

fn narrow(value: f64, field: &str) -> Result<f32, ImportError> {
    let narrowed = value as f32;
    if !narrowed.is_finite() {
        return Err(invalid(format!(
            "{field} component {value} is outside Nara's f32 range"
        )));
    }
    Ok(narrowed)
}

fn invalid(message: impl Into<String>) -> ImportError {
    ImportError::adapter(message.into())
}
