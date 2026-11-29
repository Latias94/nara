use std::collections::{HashMap, HashSet, hash_map::Entry};

use baozi::{
    AttributeSemanticRef, MaterialId, PrimitiveRef, SourceObjectKind, SourceObjectLocatorRef,
    TargetSpace, TopologyKind, UvOrigin, ValidatedScene,
    postprocess::{
        NormalMode, NormalOptions, NormalOrientation, PostProcessControl, PostProcessRunFailure,
        PostProcessRunOutcome, SpaceConversionOptions, TangentPolicy, TrianglePreparationOptions,
        convert_scene_space, prepare_triangles,
    },
};
use nara_asset::{
    AssetProductRef, ImportContext, ImportError, ImportedProduct, NpakEntryKind,
    model::{ModelNode, ModelPrimitive, ModelSkin},
};
use nara_core::{Affine3A, Mat4};

mod mesh;
mod skin;
#[cfg(test)]
mod tests;

pub(super) fn prepare(mut scene: ValidatedScene) -> Result<ValidatedScene, ImportError> {
    if scene.meshes().any(|mesh| mesh.morph_target_count() != 0) {
        return Err(invalid("Nara mesh products cannot represent morph targets"));
    }
    let format = source_format(&scene);
    let target = TargetSpace::STANDARD;
    let source_assumptions = match format {
        Some("org.baozi.obj" | "org.baozi.ply" | "org.baozi.stl") => {
            let source = scene.space();
            // Preserve declared facts and assume Nara axes, winding, and meters where absent.
            Some(
                TargetSpace::try_new(
                    if source.handedness.is_unknown() {
                        target.handedness()
                    } else {
                        source.handedness
                    },
                    if source.up_axis.is_unknown() {
                        target.up_axis()
                    } else {
                        source.up_axis
                    },
                    if source.front_axis.is_unknown() {
                        target.front_axis()
                    } else {
                        source.front_axis
                    },
                    source
                        .unit_scale_to_meters
                        .unwrap_or(target.unit_scale_to_meters()),
                    if source.front_face_winding.is_unknown() {
                        target.front_face_winding()
                    } else {
                        source.front_face_winding
                    },
                )
                .map_err(ImportError::adapter)?,
            )
        }
        _ => None,
    };
    let options = TrianglePreparationOptions {
        orientation: NormalOrientation::SceneFrontFace {
            assume_unknown: source_assumptions.map(TargetSpace::front_face_winding),
        },
        ..Default::default()
    };
    if format == Some("org.baozi.gltf") {
        // glTF defines a flat normal and ignores authored tangents when NORMAL is absent.
        scene = prepare_faces(
            scene,
            |primitive| {
                !primitive
                    .attributes()
                    .any(|attribute| attribute.semantic() == AttributeSemanticRef::Normal)
            },
            TrianglePreparationOptions {
                normals: Some(NormalOptions {
                    mode: NormalMode::Flat,
                    ..NormalOptions::default()
                }),
                tangents: TangentPolicy::Remove,
                ..options
            },
        )?;
        scene = prepare_faces(
            scene,
            |primitive| primitive.topology() != TopologyKind::TriangleList,
            options,
        )?;
    } else {
        scene = prepare_faces(
            scene,
            |_| true,
            TrianglePreparationOptions {
                normals: Some(NormalOptions::default()),
                ..options
            },
        )?;
    }
    let scene = postprocess_scene(convert_scene_space(
        scene,
        SpaceConversionOptions {
            target,
            source_assumptions,
        },
        PostProcessControl::default(),
    ))?;
    mesh::prepare_tangents(scene)
}

pub(super) fn encode(
    scene: &ValidatedScene,
    ctx: &ImportContext<'_>,
    materials: &HashMap<MaterialId, AssetProductRef>,
    products: &mut Vec<ImportedProduct>,
) -> Result<Vec<ModelNode>, ImportError> {
    let mut node_rows = HashMap::new();
    let mut nodes = Vec::new();
    for (index, node) in scene.nodes().enumerate() {
        node_rows.insert(node.id(), node_index(index)?);
        if node.camera().is_some() || node.light().is_some() {
            return Err(invalid(format!(
                "model node {index} has a camera or light attachment unsupported by Nara model products"
            )));
        }
        nodes.push(ModelNode {
            id: super::node_id(ctx, index)?,
            name: node.name().unwrap_or_default().to_owned(),
            parent: None,
            local_transform: affine(node.authored_transform().local_matrix())?,
            primitives: Vec::new(),
            skin: None,
        });
    }
    for (index, node) in scene.nodes().enumerate() {
        for child in node.children() {
            nodes[node_rows[&child.id()] as usize].parent = Some(node_index(index)?);
        }
    }

    let mut staged = Vec::new();
    let used_skins: HashSet<_> = scene
        .mesh_instances()
        .filter_map(|instance| instance.skin().map(|skin| skin.id()))
        .collect();
    let mut skins = HashMap::new();
    for (index, skin) in scene.skins().enumerate() {
        if used_skins.contains(&skin.id()) {
            skins.insert(
                skin.id(),
                skin::encode(skin, index, &node_rows, &nodes, ctx, &mut staged)?,
            );
        }
    }

    // A logical mesh can be drawn under several palettes. Checking the shortest one checks
    // every numeric palette slot for all skinned placements of that logical mesh.
    let mut shortest_palettes = HashMap::new();
    for instance in scene.mesh_instances() {
        if let Some(skin) = instance.skin() {
            let asset = &skins[&skin.id()].asset;
            match shortest_palettes.entry(instance.mesh().id()) {
                Entry::Vacant(entry) => {
                    entry.insert(asset);
                }
                Entry::Occupied(mut entry) if asset.joints().len() < entry.get().joints().len() => {
                    entry.insert(asset);
                }
                Entry::Occupied(_) => {}
            }
        }
    }

    let flip_v = match scene.space().uv_origin {
        UvOrigin::LowerLeft => true,
        UvOrigin::UpperLeft => false,
        // Wavefront UVs are conventionally lower-left. Decode image rows top-to-bottom.
        UvOrigin::Unknown => source_format(scene) == Some("org.baozi.obj"),
    };
    let mesh_rows: HashMap<_, _> = scene
        .meshes()
        .enumerate()
        .map(|(index, mesh)| (mesh.id(), index))
        .collect();
    let mut meshes = HashMap::new();
    for instance in scene.mesh_instances() {
        let model_node = node_rows[&instance.node().id()];
        let skin = instance.skin().map(|skin| &skins[&skin.id()]);
        let mesh = instance.mesh();
        let mesh_index = mesh_rows[&mesh.id()];
        let primitives = match meshes.entry((mesh.id(), skin.is_some())) {
            Entry::Occupied(entry) => entry.into_mut(),
            Entry::Vacant(entry) => {
                let skeleton = skin.map(|_| shortest_palettes[&mesh.id()]);
                let mut primitives = Vec::new();
                for (index, primitive) in mesh.primitives().enumerate() {
                    let asset = mesh::convert(primitive, flip_v, skeleton).map_err(|error| {
                        invalid(format!("mesh {mesh_index}, primitive {index}: {error}"))
                    })?;
                    let variant = if skeleton.is_some() { ":skinned" } else { "" };
                    let reference =
                        ctx.named_subproduct(&format!("mesh:{mesh_index}:{index}{variant}"))?;
                    let material = primitive
                        .effective_material()
                        .map(|material| {
                            materials.get(&material.id()).copied().ok_or_else(|| {
                                invalid(format!(
                                    "mesh {mesh_index}, primitive {index} has no encoded material"
                                ))
                            })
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
        let node = &mut nodes[model_node as usize];
        if node.primitives.is_empty() {
            node.primitives.clone_from(primitives);
            node.skin = skin;
        } else {
            // Additional placements need independent palettes. Their local space is the owner node.
            nodes.push(ModelNode {
                id: super::node_id(ctx, nodes.len())?,
                name: mesh.name().unwrap_or_default().to_owned(),
                parent: Some(model_node),
                local_transform: Affine3A::IDENTITY,
                primitives: primitives.clone(),
                skin,
            });
        }
    }
    products.extend(staged);
    Ok(nodes)
}

fn primitives(scene: &ValidatedScene) -> impl Iterator<Item = PrimitiveRef<'_>> {
    scene.meshes().flat_map(|mesh| mesh.primitives())
}

fn prepare_faces(
    scene: ValidatedScene,
    select: impl Fn(PrimitiveRef<'_>) -> bool,
    options: TrianglePreparationOptions,
) -> Result<ValidatedScene, ImportError> {
    let triangles: Vec<_> = primitives(&scene)
        .filter(|&primitive| {
            matches!(
                primitive.topology(),
                TopologyKind::TriangleList
                    | TopologyKind::TriangleStrip
                    | TopologyKind::TriangleFan
                    | TopologyKind::Polygons
            ) && primitive.face_count() != 0
                && select(primitive)
        })
        .map(|primitive| primitive.id())
        .collect();
    if triangles.is_empty() {
        return Ok(scene);
    }
    postprocess_scene(prepare_triangles(
        scene,
        &triangles,
        options,
        PostProcessControl::default(),
    ))
}

fn source_format(scene: &ValidatedScene) -> Option<&str> {
    scene
        .source_identities()
        .find_map(|source| match source.locator() {
            SourceObjectLocatorRef::Indexed {
                kind: SourceObjectKind::Document,
                index: 0,
            } => Some(source.format()),
            SourceObjectLocatorRef::Namespaced {
                schema: "org.baozi.gltf:source-object",
                schema_version: 1,
                value,
            } if value.starts_with("kind=document;parent=-;index=0;") => Some(source.format()),
            _ => None,
        })
}

fn postprocess_scene(
    result: Result<PostProcessRunOutcome, PostProcessRunFailure>,
) -> Result<ValidatedScene, ImportError> {
    result
        .map(|outcome| outcome.into_parts().0)
        .map_err(|failure| invalid(failure.error().to_string()))
}

fn node_index(index: usize) -> Result<u32, ImportError> {
    u32::try_from(index).map_err(ImportError::adapter)
}

fn affine(matrix: baozi::Mat4) -> Result<Affine3A, ImportError> {
    if !matrix.is_finite() || !matrix.is_affine() {
        return Err(invalid("model transform must be finite and affine"));
    }
    Ok(Affine3A::from_mat4(Mat4::from_cols_array_2d(&matrix.cols)))
}

fn narrow(value: f64, field: &str) -> Result<f32, ImportError> {
    let narrowed = value as f32;
    if !narrowed.is_finite() || (value != 0.0 && narrowed == 0.0) {
        return Err(invalid(format!(
            "{field} component {value} is outside Nara's f32 range"
        )));
    }
    Ok(narrowed)
}

fn invalid(message: impl Into<String>) -> ImportError {
    ImportError::adapter(message.into())
}
