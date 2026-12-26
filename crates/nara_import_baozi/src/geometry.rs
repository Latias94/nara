use std::collections::{HashMap, HashSet, hash_map::Entry};

use baozi::{
    Scene, SceneSpace,
    formats::gltf::{mesh_source_index, node_source_index, skin_source_index},
    postprocess::{
        BakeEulerRotations, ConvertSpace, GenerateNormals, NormalMode, NormalizeVrm,
        OptimizeMeshes, PassContext, PostProcessPass, ReorderSkinPalette, SanitizeAnimations,
        Severity as PostProcessSeverity, Triangulate,
    },
    scene::{AlphaMode, Material, MeshId, MorphMode, NodeId, TopologyKind},
};
use nara_asset::{
    AssetProductRef, ImportContext, ImportError, ImportedProduct, NpakEntryKind,
    model::{
        MeshAsset, MeshTopology, ModelNode, ModelPrimitive, ModelPrimitiveLod, ModelSkin,
        named_mesh_product, named_node_child_id, named_node_id, named_skeleton_product,
        named_skinned_mesh_product,
    },
};
use nara_core::{Affine3A, AssetId, EntityUuid, Mat4};

use super::{
    BaoziImportSettings, GeometryOptimizationSettings, GeometryRepairKind, ModelImportWarning,
    name_counts,
};
use crate::optimize::{
    ConvexHullSetAsset, GeometryOptimizationError, convex_collision_kind, convex_collision_product,
    lod_mesh_product, mesh_triangles, optimize_mesh_vertex_cache_with_reorder,
    qem::simplify_with_error, vhacd_decompose_triangles,
};

mod attachment;
mod hygiene;
mod mesh;
pub(super) use mesh::weights;
mod skin;
#[cfg(test)]
mod tests;

pub(super) struct PreparedScene {
    pub(super) scene: Scene,
    /// Number of logical meshes decoded before `ReorderSkinPalette` splits shared meshes.
    pub(super) authored_mesh_count: usize,
    /// Pre-reorder source ordinals preserved for meshes whose `source_index` was cleared
    /// when `ReorderSkinPalette` split a shared mesh across diverging skin permutations.
    pub(super) split_mesh_ordinals: HashMap<MeshId, u32>,
    /// Distinct skin joint nodes present before `ReorderSkinPalette` promoted intermediates.
    pub(super) authored_joints: HashSet<NodeId>,
}

impl PreparedScene {
    pub(super) fn diagnostic_mesh_ordinal(&self, id: MeshId) -> usize {
        mesh_source_index(&self.scene, id)
            .or_else(|| self.split_mesh_ordinals.get(&id).copied())
            .map_or(id.index(), |index| index as usize)
    }
}

fn forward_pass_diagnostics(pass: PassContext<'_>, warnings: &mut Vec<ModelImportWarning>) {
    for diagnostic in pass.into_diagnostics() {
        if matches!(
            diagnostic.severity,
            PostProcessSeverity::Warning | PostProcessSeverity::Error
        ) {
            warnings.push(ModelImportWarning::PostProcess {
                pass: diagnostic.pass,
                code: diagnostic.code,
                message: diagnostic.message,
            });
        }
    }
}

pub(super) fn prepare(
    mut scene: Scene,
    format: &str,
    warnings: &mut Vec<ModelImportWarning>,
) -> Result<PreparedScene, ImportError> {
    {
        let mut pass = PassContext::new();
        Triangulate
            .run(&mut scene, &mut pass)
            .map_err(ImportError::adapter)?;
        if let Some(diagnostic) = pass.diagnostics().first() {
            return Err(invalid(&diagnostic.message));
        }
    }
    if format == "obj" {
        // Baozi batches OBJ triangles and polygons separately. Keep compatible adjacent draws
        // together after both have been lowered to triangle lists.
        let mut pass = PassContext::new();
        OptimizeMeshes::default()
            .run(&mut scene, &mut pass)
            .map_err(ImportError::adapter)?;
        forward_pass_diagnostics(pass, warnings);
    }
    // Upgrade VRM 0.x facing and SpringBone leaves before space conversion.
    {
        let mut pass = PassContext::new();
        NormalizeVrm::default()
            .run(&mut scene, &mut pass)
            .map_err(ImportError::adapter)?;
        forward_pass_diagnostics(pass, warnings);
    }
    {
        let mut pass = PassContext::new();
        ConvertSpace::wgpu()
            .run(&mut scene, &mut pass)
            .map_err(ImportError::adapter)?;
        forward_pass_diagnostics(pass, warnings);
    }
    {
        let mut pass = PassContext::new();
        SanitizeAnimations::for_character()
            .with_min_key_interval_sec(1e-9)
            .run(&mut scene, &mut pass)
            .map_err(ImportError::adapter)?;
        forward_pass_diagnostics(pass, warnings);
    }
    {
        let mut pass = PassContext::new();
        BakeEulerRotations::default()
            .run(&mut scene, &mut pass)
            .map_err(ImportError::adapter)?;
        forward_pass_diagnostics(pass, warnings);
    }

    let authored_mesh_count = scene.meshes.len();
    let pre_reorder_mesh_sources: HashMap<MeshId, Option<u32>> = scene
        .meshes_iter()
        .map(|(id, _)| (id, mesh_source_index(&scene, id)))
        .collect();
    let pre_reorder_instance_meshes: Vec<MeshId> = scene
        .mesh_instances
        .iter()
        .map(|instance| instance.mesh)
        .collect();
    let authored_joints: HashSet<NodeId> = scene
        .skins
        .iter()
        .flat_map(|skin| skin.joints.iter().copied())
        .collect();
    {
        let mut pass = PassContext::new();
        ReorderSkinPalette::default()
            .run(&mut scene, &mut pass)
            .map_err(ImportError::adapter)?;
        forward_pass_diagnostics(pass, warnings);
    }
    let mut split_mesh_ordinals = HashMap::new();
    for (&orig_mesh, &orig_source) in &pre_reorder_mesh_sources {
        if let Some(ordinal) = orig_source
            && mesh_source_index(&scene, orig_mesh).is_none()
        {
            split_mesh_ordinals.insert(orig_mesh, ordinal);
        }
    }
    for (orig_mesh, instance) in pre_reorder_instance_meshes
        .into_iter()
        .zip(&scene.mesh_instances)
    {
        if mesh_source_index(&scene, instance.mesh).is_none()
            && let Some(&Some(ordinal)) = pre_reorder_mesh_sources.get(&orig_mesh)
        {
            split_mesh_ordinals.insert(instance.mesh, ordinal);
        }
    }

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
    let missing_normals: Vec<_> = scene
        .meshes_iter()
        .flat_map(|(id, mesh)| {
            mesh.primitives
                .iter()
                .enumerate()
                .filter_map(move |(index, primitive)| {
                    (primitive.topology == TopologyKind::Triangles && primitive.normals.is_none())
                        .then_some((id, index))
                })
        })
        .collect();
    let kind = match mode {
        NormalMode::Flat => GeometryRepairKind::SynthesizedFlatNormals,
        _ => GeometryRepairKind::SynthesizedSmoothNormals,
    };
    {
        let mut pass = PassContext::new();
        GenerateNormals::new(mode)
            .run(&mut scene, &mut pass)
            .map_err(ImportError::adapter)?;
        forward_pass_diagnostics(pass, warnings);
    }
    for (id, primitive) in missing_normals {
        if scene[id].primitives[primitive].normals.is_some() {
            warnings.push(ModelImportWarning::GeometryRepair {
                mesh_ordinal: mesh_source_index(&scene, id)
                    .or_else(|| split_mesh_ordinals.get(&id).copied())
                    .map_or(id.index(), |index| index as usize),
                primitive,
                kind,
            });
        }
    }
    mesh::prepare_tangents(&mut scene, &split_mesh_ordinals, warnings)?;
    scene.validate().map_err(ImportError::adapter)?;
    debug_assert_eq!(scene.space, SceneSpace::WGPU);
    Ok(PreparedScene {
        scene,
        authored_mesh_count,
        split_mesh_ordinals,
        authored_joints,
    })
}

#[derive(Debug)]
pub(super) struct EncodedGeometry {
    pub(super) mesh_bounds: HashMap<AssetProductRef, nara_core::Aabb3d>,
    pub(super) lods: Vec<Vec<ModelPrimitiveLod>>,
    pub(super) nodes: Vec<ModelNode>,
    /// Maps each source `baozi::scene::NodeId::index()` to its DFS preorder index in `nodes`.
    pub(super) node_to_model: Vec<u32>,
    pub(super) instance_nodes: Vec<usize>,
}

pub(super) fn encode(
    prepared: &PreparedScene,
    format: &str,
    ctx: &ImportContext<'_>,
    appearance: &crate::appearance::EncodedAppearance,
    settings: &BaoziImportSettings,
    products: &mut Vec<ImportedProduct>,
    warnings: &mut Vec<ModelImportWarning>,
) -> Result<EncodedGeometry, ImportError> {
    let scene = &prepared.scene;
    let (node_identities, mesh_names, skin_names) =
        if format == "gltf" {
            (
                node_identities(scene, ctx.source_id()),
                name_counts(scene.meshes_iter().filter_map(|(id, mesh)| {
                    mesh_source_index(scene, id).and(mesh.name.as_deref())
                })),
                name_counts(scene.skins_iter().filter_map(|(id, skin)| {
                    skin_source_index(scene, id).and(skin.name.as_deref())
                })),
            )
        } else {
            (Vec::new(), HashMap::new(), HashMap::new())
        };
    // Emit ModelNodes in exact `scene.nodes_preorder()` DFS order (matching `prepose-baozi` PCLIP
    // and `afterpose-baozi` NCHR v1 bone order 1-to-1, preserving non-ascending sibling order).
    // Any unreachable nodes are appended deterministically so no scene row is dropped.
    let mut ordered_nodes = scene.nodes_preorder();
    let mut node_to_model = vec![u32::MAX; scene.nodes.len()];
    for (model_idx, &orig_id) in ordered_nodes.iter().enumerate() {
        node_to_model[orig_id.index()] = node_index(model_idx)?;
    }
    if ordered_nodes.len() < scene.nodes.len() {
        for (orig_id, _) in scene.nodes_iter() {
            if node_to_model[orig_id.index()] == u32::MAX {
                let model_idx = ordered_nodes.len();
                node_to_model[orig_id.index()] = node_index(model_idx)?;
                ordered_nodes.push(orig_id);
            }
        }
    }

    let mut nodes = Vec::with_capacity(ordered_nodes.len());
    for &orig_id in &ordered_nodes {
        let node = &scene[orig_id];
        let identity = node_identities
            .get(orig_id.index())
            .copied()
            .unwrap_or_default();
        let id = match identity {
            NodeIdentity::Named(id) => id,
            _ => ordinal_node_id(scene, ctx, format, orig_id)?,
        };
        if let (Some(ordinal), Some(name)) = (node_source_index(scene, orig_id), node.name.as_ref())
        {
            match identity {
                NodeIdentity::Duplicate(count) => {
                    warnings.push(ModelImportWarning::DuplicateNodeName {
                        name: name.clone(),
                        count,
                        ordinal,
                        node: id,
                    });
                }
                NodeIdentity::Ancestor(ancestor) => {
                    warnings.push(ModelImportWarning::NodePathFallback {
                        name: name.clone(),
                        ordinal,
                        node: id,
                        ancestor: ordinal_node_id(scene, ctx, format, ancestor)?,
                    });
                }
                _ => {}
            }
        }
        nodes.push(ModelNode {
            id,
            name: node.name.clone().unwrap_or_default(),
            parent: node.parent.map(|parent| node_to_model[parent.index()]),
            local_transform: affine(node.transform.to_matrix())?,
            primitives: Vec::new(),
            skin: None,
            morph_weights: None,
            camera: attachment::camera(scene, &node.cameras)?,
            light: attachment::light(scene, &node.lights)?,
        });
    }

    let mut staged = Vec::new();
    let mut lods = Vec::new();
    let mut skins = HashMap::new();
    let mut shortest_palettes = HashMap::new();
    for instance in &scene.mesh_instances {
        let Some(id) = instance.skin else { continue };
        let skin = match skins.entry(id) {
            Entry::Occupied(entry) => entry.into_mut(),
            Entry::Vacant(entry) => {
                let source = &scene[id];
                let source_index = skin_source_index(scene, id);
                let reference = source_index
                    .and(source.name.as_deref())
                    .filter(|name| skin_names.get(name) == Some(&1))
                    .and_then(|name| named_skeleton_product(ctx.source_id(), name))
                    .map_or_else(
                        || {
                            ctx.named_subproduct(&source_key(
                                "skeleton",
                                format,
                                source_index,
                                id.index(),
                            ))
                        },
                        Ok,
                    )?;
                entry.insert(skin::encode(
                    scene,
                    source,
                    reference,
                    &nodes,
                    &node_to_model,
                    &mut staged,
                )?)
            }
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
    let mut mesh_bounds = HashMap::new();
    let mut audit = hygiene::Audit::default();
    let mut collision_payloads = HashMap::<MeshId, Option<Vec<u8>>>::new();
    let mut extra_placements = HashMap::new();
    let mut instance_nodes = Vec::with_capacity(scene.mesh_instances.len());
    for instance in &scene.mesh_instances {
        if instance.instance_transforms.is_some() {
            return Err(ImportError::adapter(UnsupportedGeometry(
                "GPU mesh instancing",
            )));
        }
        let model_node = node_to_model[instance.node.index()];
        let index = model_node as usize;
        let skin = instance.skin.map(|id| &skins[&id]);
        let mesh = &scene[instance.mesh];
        let source_index = mesh_source_index(scene, instance.mesh);
        let mesh_index = prepared.diagnostic_mesh_ordinal(instance.mesh);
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
                let name = source_index
                    .and(mesh.name.as_deref())
                    .filter(|name| mesh_names.get(name) == Some(&1));
                let variant = if skeleton.is_some() { ":skinned" } else { "" };
                let mut primitives = Vec::with_capacity(mesh.primitives.len());
                let collect_collision = settings.geometry.vhacd.is_some()
                    && !collision_payloads.contains_key(&instance.mesh);
                let mut collision_triangles = Vec::new();
                for (index, primitive) in mesh.primitives.iter().enumerate() {
                    let asset =
                        mesh::convert(primitive, &mesh.default_morph_weights, skeleton, format)
                            .map_err(|source| MeshProductError {
                                mesh: mesh_index,
                                primitive: index,
                                source,
                            })
                            .map_err(ImportError::adapter)?;
                    let reference = name
                        .and_then(|name| {
                            if skeleton.is_some() {
                                named_skinned_mesh_product(ctx.source_id(), name, index)
                            } else {
                                named_mesh_product(ctx.source_id(), name, index)
                            }
                        })
                        .map_or_else(
                            || ctx.named_subproduct(&format!("{key}:{index}{variant}")),
                            Ok,
                        )?;
                    let material = if primitive.material.is_some() {
                        Some(*appearance.materials.get(&(instance.mesh, index)).ok_or_else(|| {
                            invalid(format!(
                                "mesh {mesh_index}, primitive {index} has no encoded material"
                            ))
                        })?)
                    } else {
                        None
                    };
                    if collect_collision && asset.topology() == MeshTopology::TriangleList {
                        collision_triangles.extend(mesh_triangles(&asset));
                    }
                    mesh_bounds.insert(reference, asset.bounds());
                    if format == "gltf" && asset.topology() == MeshTopology::TriangleList {
                        audit.record(
                            mesh_index,
                            index,
                            &asset,
                            primitive.material.and_then(|id| {
                                Some((&scene[id], appearance.slot_by_material.get(&id)?.as_str()))
                            }),
                            warnings,
                        );
                    }
                    let allow_triangle_reorder = material
                        .is_some_and(|reference| reference.source_id() == ctx.source_id())
                        && primitive.material.is_some_and(|id| {
                            matches!(
                                scene[id].alpha_mode,
                                AlphaMode::Opaque | AlphaMode::Mask { .. }
                            )
                        });
                    let bands = mesh_products(
                        reference,
                        asset,
                        &settings.geometry,
                        allow_triangle_reorder,
                        &mut staged,
                    )?;
                    if skeleton.is_none() && bands.len() > 1 {
                        lods.push(bands);
                    }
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
                if let Some(spec) = settings.geometry.vhacd {
                    // Material primitives share one local-space collision volume and hull budget.
                    // Skinning variants change vertex streams, not the authored base triangles.
                    let bytes = match collision_payloads.entry(instance.mesh) {
                        Entry::Occupied(entry) => entry.into_mut(),
                        Entry::Vacant(entry) => {
                            let hulls = vhacd_decompose_triangles(collision_triangles, spec)
                                .map_err(ImportError::adapter)?;
                            let bytes = if hulls.is_empty() {
                                None
                            } else {
                                let set = ConvexHullSetAsset::new(hulls)
                                    .map_err(GeometryOptimizationError::from)
                                    .map_err(ImportError::adapter)?;
                                Some(set.encode_cooked())
                            };
                            entry.insert(bytes)
                        }
                    };
                    if let Some(bytes) = bytes {
                        staged.push(ImportedProduct::new(
                            convex_collision_product(primitives[0].mesh),
                            convex_collision_kind(),
                            bytes.clone(),
                            Vec::new(),
                        ));
                    }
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
            let key = if format == "gltf" {
                let ordinal = extra_placements.entry(instance.node).or_insert(0_usize);
                let key = format!("node:instance:{}:{ordinal}", nodes[index].id);
                *ordinal += 1;
                key
            } else {
                source_key("node", format, None, nodes.len())
            };
            instance_nodes.push(nodes.len());
            nodes.push(ModelNode {
                id: super::node_id(ctx, &key)?,
                name: mesh.name.clone().unwrap_or_default(),
                parent: Some(model_node),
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
        mesh_bounds,
        lods,
        nodes,
        node_to_model,
        instance_nodes,
    })
}

fn mesh_products(
    reference: AssetProductRef,
    mesh: MeshAsset,
    settings: &GeometryOptimizationSettings,
    allow_triangle_reorder: bool,
    products: &mut Vec<ImportedProduct>,
) -> Result<Vec<ModelPrimitiveLod>, ImportError> {
    let triangles = mesh.topology() == MeshTopology::TriangleList;
    let mut bands = Vec::new();
    let rigid = mesh.attributes().skin.is_none() && mesh.morph_targets().is_empty();
    let band = |product, asset: &MeshAsset, geometric_error| ModelPrimitiveLod {
        mesh: product,
        triangle_count: asset
            .draw_index_ranges()
            .map(|r| r.len() / 3)
            .sum::<usize>() as u32,
        geometric_error,
        bounds: Some(mesh.bounds().union(asset.bounds())),
        max_distance: None,
    };
    let encode_mesh = |mesh: MeshAsset| {
        let mesh = if settings.vertex_cache && triangles {
            optimize_mesh_vertex_cache_with_reorder(&mesh, allow_triangle_reorder)
                .map_err(ImportError::adapter)?
        } else {
            mesh
        };
        mesh.encode_cooked().map_err(ImportError::adapter)
    };
    if triangles {
        if rigid && !settings.auto_lod.is_empty() {
            bands.push(band(reference, &mesh, 0.0));
        }
        let mut lods = HashMap::<_, usize>::new();
        for (level, &spec) in settings.auto_lod.iter().enumerate() {
            // Reuse the simplification and encoding for equal specifications, while retaining
            // every ordinal product key for authored LOD references.
            let key = (
                spec.target_triangle_ratio.to_bits(),
                if spec.max_quadric_error == 0.0 {
                    0
                } else {
                    spec.max_quadric_error.to_bits()
                },
            );
            let bytes = match lods.entry(key) {
                Entry::Occupied(entry) => products[*entry.get()].bytes.clone(),
                Entry::Vacant(entry) => {
                    let (simplified, error) =
                        simplify_with_error(&mesh, spec).map_err(ImportError::adapter)?;
                    if rigid && error.is_finite() {
                        bands.push(band(lod_mesh_product(reference, level), &simplified, error));
                    }
                    entry.insert(products.len());
                    encode_mesh(simplified)?
                }
            };
            products.push(ImportedProduct::new(
                lod_mesh_product(reference, level),
                NpakEntryKind::Mesh,
                bytes,
                Vec::new(),
            ));
        }
    }
    // Preserve ordinal product keys even for duplicate or constrained simplifications.
    bands.sort_by_key(|band| std::cmp::Reverse(band.triangle_count));
    bands.dedup_by_key(|band| band.triangle_count);
    // Space switches by four mesh diagonals. Defer large-error levels until the
    // estimated local error is at most one percent of the view distance.
    let stride = (mesh.bounds().max() - mesh.bounds().min())
        .length()
        .max(0.001)
        * 4.0;
    let mut previous = 0.0_f32;
    for i in 1..bands.len() {
        let cutoff = (previous + stride).max(100.0 * bands[i].geometric_error);
        if !cutoff.is_finite() || cutoff <= previous {
            bands.truncate(i);
            break;
        }
        bands[i - 1].max_distance = Some(cutoff);
        previous = cutoff;
    }
    products.push(ImportedProduct::new(
        reference,
        NpakEntryKind::Mesh,
        encode_mesh(mesh)?,
        Vec::new(),
    ));
    Ok(bands)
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

fn ordinal_node_id(
    scene: &Scene,
    ctx: &ImportContext<'_>,
    format: &str,
    id: NodeId,
) -> Result<EntityUuid, ImportError> {
    super::node_id(
        ctx,
        &source_key("node", format, node_source_index(scene, id), id.index()),
    )
}

#[derive(Clone, Copy, Default)]
enum NodeIdentity {
    #[default]
    Ordinal,
    Named(EntityUuid),
    Duplicate(usize),
    Ancestor(NodeId),
}

fn node_identities(scene: &Scene, source: AssetId) -> Vec<NodeIdentity> {
    let mut identities = vec![NodeIdentity::Ordinal; scene.nodes.len()];
    let mut roots = Vec::new();
    let mut children = vec![Vec::new(); scene.nodes.len()];
    for (id, node) in scene.nodes_iter() {
        match node.parent {
            Some(parent) => {
                if let Some(siblings) = children.get_mut(parent.index()) {
                    siblings.push(id);
                }
            }
            None => roots.push(id),
        }
    }

    let mut pending = vec![(None, None, roots.as_slice())];
    while let Some((parent_id, ancestor, siblings)) = pending.pop() {
        let counts = name_counts(
            siblings
                .iter()
                .filter_map(|&id| scene.node(id)?.name.as_deref()),
        );
        for &id in siblings {
            let name = node_source_index(scene, id).and(scene[id].name.as_deref());
            let identity = match name.and_then(|name| counts.get(name).map(|&count| (name, count)))
            {
                Some((_, count @ 2..)) => NodeIdentity::Duplicate(count),
                Some((name, 1)) => match ancestor {
                    Some(ancestor) => NodeIdentity::Ancestor(ancestor),
                    None => parent_id
                        .map_or_else(
                            || named_node_id(source, &[name]),
                            |parent| named_node_child_id(parent, name),
                        )
                        .map_or(NodeIdentity::Ordinal, NodeIdentity::Named),
                },
                _ => NodeIdentity::Ordinal,
            };
            identities[id.index()] = identity;
            let children = &children[id.index()];
            if !children.is_empty() {
                let (parent_id, ancestor) = match identity {
                    NodeIdentity::Named(id) => (Some(id), None),
                    _ => (None, Some(ancestor.unwrap_or(id))),
                };
                pending.push((parent_id, ancestor, children));
            }
        }
    }
    identities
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
