use super::*;
use anyhow::{Context, Result, ensure};
use nara_asset::{
    AssetPathScope, ImportContext, ImportDependencyIo, ImporterRegistry, NpakEntryKind,
    model::{Material3dAsset, MeshAsset, MeshTopology, ModelAsset, MorphDelta3d, SkeletonAsset},
    source::ProjectAssetSource,
};
use nara_core::{Aabb3d, Affine3A, Mat4, Vec3};
use nara_editor_core::{ColliderProduct, EditorProject, ModelProducts, ModelRequirement};
use nara_render_3d::SkinnedMesh;
use nara_scene::spatial::Transform;

mod surfaces;
pub(crate) use surfaces::Surfaces;

pub(crate) struct PreparedModel {
    record: AssetRecord,
    scope: AssetPathScope,
    pub skins: Vec<Option<SkinnedMesh>>,
    digest: blake3::Hash,
    companions: Option<Vec<Companion>>,
    pub model: ModelAsset,
    pub transforms: Vec<Transform>,
    pub meshes: HashMap<AssetProductRef, MeshAsset>,
    convex_hulls: Vec<AssetProductRef>,
    pub materials: HashMap<AssetProductRef, Material3dAsset>,
    pub images: HashMap<AssetProductRef, ImageAsset>,
    pub bounds: Aabb3d,
    pub triangles: Arc<[[Vec3; 3]]>,
}

struct Companion {
    path: AssetSourcePath,
    id: AssetId,
    meta: blake3::Hash,
    content: Option<blake3::Hash>,
}

impl Companion {
    fn unchanged(&self, project: &ProjectAssetSource<'_>, db: &ProjectAssetDatabase) -> bool {
        let Some(record) = db.record_for_path(&self.path) else {
            return false;
        };
        record.stable_id() == self.id
            && record
                .meta()
                .is_some_and(|meta| blake3::hash(meta.as_ron().as_bytes()) == self.meta)
            && self.content.is_none_or(|expected| {
                project
                    .open_verified_asset(self.id)
                    .and_then(|mut file| {
                        nara_core::vfs::read_bounded(&mut file, ImportDependencyIo::MAX_FILE_BYTES)
                    })
                    .is_ok_and(|bytes| blake3::hash(&bytes) == expected)
            })
    }
}

/// A per-project LRU for assignments and diagnostics, including sources which
/// have no visible model instance. PreparedModel checks source, meta and sidecars.
#[derive(Default)]
pub struct CollisionModels(
    std::sync::Mutex<std::collections::VecDeque<(AssetProductRef, Arc<PreparedModel>)>>,
);

impl CollisionModels {
    fn load(&self, project: &EditorProject, id: AssetId) -> Result<Arc<PreparedModel>> {
        ensure!(
            project.asset_importer(id) == Some(nara_asset::MODEL_IMPORTER),
            "Select a model containing collision geometry"
        );
        let reference = AssetProductRef::primary(id);
        let root = AssetSourcePath::new(project.manifest().paths.assets.as_str())?;
        let previous = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .find(|(key, _)| *key == reference)
            .map(|(_, v)| Arc::clone(v));
        let model = PreparedModel::load(
            reference,
            &DirAssetSource::new(project.directory())?,
            project.asset_database(),
            &AssetPathScope::under(root),
            previous.as_ref(),
        )?;
        let mut evicted = Vec::new();
        {
            let mut cache = self
                .0
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let mut index = 0;
            while index < cache.len() {
                if cache[index].0 == reference {
                    if let Some((_, old)) = cache.remove(index) {
                        evicted.push(old);
                    }
                } else {
                    index += 1;
                }
            }
            cache.push_front((reference, Arc::clone(&model)));
            while cache.len() > 4 {
                if let Some((_, old)) = cache.pop_back() {
                    evicted.push(old);
                }
            }
        }
        drop(evicted);
        Ok(model)
    }
}

fn triangles(mesh: &MeshAsset) -> bool {
    if mesh.topology() != MeshTopology::TriangleList {
        return false;
    }
    let mut indices = mesh.indices().iter();
    let mut valid = false;
    while let (Some(a), Some(b), Some(c)) = (indices.next(), indices.next(), indices.next()) {
        let [a, b, c] = [a, b, c].map(|i| mesh.positions()[i as usize]);
        let area = (b - a).cross(c - a).length_squared();
        if !area.is_finite() {
            return false;
        }
        valid |= area > 0.;
    }
    valid
}

fn select_mesh<'a, K>(
    mut meshes: impl Iterator<Item = (K, &'a MeshAsset)>,
    strict: bool,
) -> Result<K, String> {
    meshes
        .find(|(_, mesh)| !strict || triangles(mesh))
        .map(|(key, _)| key)
        .ok_or_else(|| {
            if strict {
                "mesh_trimesh requires a TriangleList mesh with non-degenerate triangles".into()
            } else {
                "Selected model has no mesh".into()
            }
        })
}

impl ModelProducts for CollisionModels {
    fn select(
        &self,
        project: &EditorProject,
        id: AssetId,
        kind: ColliderProduct,
    ) -> Result<AssetProductRef, String> {
        let model = self.load(project, id).map_err(|e| format!("{e:#}"))?;
        let nodes = model.model.nodes();
        match kind {
            ColliderProduct::MeshBounds | ColliderProduct::MeshTrimesh => select_mesh(
                nodes
                    .iter()
                    .flat_map(|n| &n.primitives)
                    .filter_map(|p| Some((p.mesh, model.meshes.get(&p.mesh)?))),
                kind == ColliderProduct::MeshTrimesh,
            ),
            ColliderProduct::ConvexHullSet => nodes
                .iter()
                .filter_map(|n| n.convex_hull_product())
                .find(|key| model.convex_hulls.contains(key))
                .ok_or_else(|| {
                    "Selected model has no convex hull set. Import it with convex decomposition."
                        .into()
                }),
        }
    }
    fn check(
        &self,
        project: &EditorProject,
        key: AssetProductRef,
        requirement: ModelRequirement,
    ) -> Result<(), String> {
        let model = self
            .load(project, key.source_id())
            .map_err(|e| format!("{e:#}"))?;
        match requirement {
            ModelRequirement::Collider(ColliderProduct::ConvexHullSet) => {
                if !model.convex_hulls.contains(&key) {
                    return Err("missing NCVX convex hull product or wrong product kind".into());
                }
            }
            ModelRequirement::Collider(kind) => {
                let mesh = model
                    .meshes
                    .get(&key)
                    .ok_or("missing mesh product or wrong product kind")?;
                select_mesh(
                    std::iter::once(((), mesh)),
                    kind == ColliderProduct::MeshTrimesh,
                )?;
            }
            ModelRequirement::Model {
                convex_hulls,
                triangles: require_triangles,
            } if convex_hulls || require_triangles => {
                let mut found = false;
                for node in model.model.nodes() {
                    if node
                        .primitives
                        .iter()
                        .any(|p| model.meshes.get(&p.mesh).is_some_and(triangles))
                    {
                        found = true;
                        if convex_hulls
                            && !node
                                .convex_hull_product()
                                .is_some_and(|k| model.convex_hulls.contains(&k))
                        {
                            return Err(
                                "missing NCVX convex hull product for a triangle mesh node".into(),
                            );
                        }
                    }
                }
                if !found {
                    return Err(
                        "model collision requires a non-degenerate TriangleList mesh".into(),
                    );
                }
            }
            _ => {}
        }
        Ok(())
    }
}

fn global_poses(model: &ModelAsset, transforms: &[Transform]) -> Vec<Option<Affine3A>> {
    let nodes = model.nodes();
    // Validated forests permit parents after children. Resolve each chain once without
    // recursing, then transform the actual vertices to avoid inflating rotated bounds.
    let mut globals = vec![None; nodes.len()];
    let mut chain = Vec::new();
    for index in 0..nodes.len() {
        let mut cursor = Some(index);
        let mut transform = Affine3A::IDENTITY;
        while let Some(i) = cursor {
            if let Some(parent) = globals[i] {
                transform = parent;
                break;
            }
            chain.push(i);
            cursor = nodes[i].parent.map(|p| p as usize);
        }
        while let Some(i) = chain.pop() {
            transform *= transforms[i].affine();
            globals[i] = Some(transform);
        }
    }
    globals
}

/// Use the same scoped Baozi adapter as the viewport. Decode only mesh products,
/// and sample at most 12,288 indexed positions across all instances.
pub fn model_thumbnail(
    project: &EditorProject,
    id: AssetId,
    bytes: &[u8],
) -> Result<nara_editor_core::AssetThumbnail> {
    use nara_asset::model::Indices;
    const MAX_FACES: usize = 4096;
    ensure!(
        !bytes.is_empty() && bytes.len() <= 4 * 1024 * 1024,
        "model preview size"
    );
    let database = project.asset_database();
    let meta = database
        .record_for_stable_id(id)
        .and_then(AssetRecord::meta)
        .context("missing model metadata")?;
    let directory = DirAssetSource::new(project.directory())?;
    let source = ProjectAssetSource::new(&directory, database);
    let root = AssetSourcePath::new(project.manifest().paths.assets.as_str())?;
    let target = nara_asset::cook::host_import_target();
    let context =
        ImportContext::new(meta, &target).with_project_source(&source, AssetPathScope::under(root));
    let bundle = nara_import_baozi::import_with_report(bytes, &context)?.bundle;
    ensure!(
        bundle.primary().bytes.len() <= 2 * 1024 * 1024,
        "model preview nodes"
    );
    let model = ModelAsset::from_cooked(&bundle.primary().bytes)?;
    ensure!(model.nodes().len() <= 4096, "model preview node count");
    let mut meshes = HashMap::new();
    let mut budget = 16 * 1024 * 1024usize;
    for product in bundle.subproducts() {
        if product.kind != NpakEntryKind::Mesh {
            continue;
        }
        budget = budget
            .checked_sub(product.bytes.len())
            .context("mesh preview size")?;
        let mesh = MeshAsset::from_cooked(&product.bytes)?;
        if mesh.topology() == MeshTopology::TriangleList {
            meshes.insert(product.reference, mesh);
        }
    }
    let transforms = model
        .nodes()
        .iter()
        .map(|node| {
            Transform::try_from_affine(node.local_transform).context("invalid model transform")
        })
        .collect::<Result<Vec<_>>>()?;
    let globals = global_poses(&model, &transforms);
    let mut parts = Vec::new();
    let mut total = 0usize;
    for (node, transform) in model.nodes().iter().zip(globals) {
        let pose = transform.context("missing mesh pose")?;
        for primitive in &node.primitives {
            if let Some(mesh) = meshes.get(&primitive.mesh) {
                parts.push((total, pose, mesh));
                total = total
                    .checked_add(mesh.indices().len() / 3)
                    .context("triangle count")?;
            }
        }
    }
    let count = total.min(MAX_FACES);
    let mut faces = Vec::with_capacity(count);
    for i in 0..count {
        let triangle = (i as u64 * total as u64 / count as u64) as usize;
        let part = parts.partition_point(|(start, _, _)| *start <= triangle) - 1;
        let (start, pose, mesh) = parts[part];
        let first = (triangle - start) * 3;
        faces.push([first, first + 1, first + 2].map(|i| {
            let index = match mesh.indices() {
                Indices::U16(values) => values[i] as usize,
                Indices::U32(values) => values[i] as usize,
            };
            pose.transform_point3(mesh.positions()[index])
        }));
    }
    Ok(nara_editor_core::AssetThumbnail::model(&faces, total))
}

impl PreparedModel {
    pub(super) fn load(
        reference: AssetProductRef,
        directory: &DirAssetSource,
        database: &ProjectAssetDatabase,
        scope: &AssetPathScope,
        previous: Option<&Arc<Self>>,
    ) -> Result<Arc<Self>> {
        let id = reference.source_id();
        ensure!(reference.is_primary(), "expected a primary model product");
        let record = database
            .record_for_stable_id(id)
            .context("model source is missing")?;
        let meta = record.meta().context("model metadata is missing")?;
        let project = ProjectAssetSource::new(directory, database);
        let bytes = nara_core::vfs::read_bounded(
            &mut project.open_verified_asset(id)?,
            ImportDependencyIo::MAX_FILE_BYTES,
        )?;
        let digest = blake3::hash(&bytes);
        if let Some(cached) = previous
            && cached.scope == *scope
            && cached.record == *record
            && cached.digest == digest
            && cached
                .companions
                .as_ref()
                .is_some_and(|files| files.iter().all(|file| file.unchanged(&project, database)))
        {
            return Ok(Arc::clone(cached));
        }
        let target = nara_asset::cook::host_import_target();
        let context =
            ImportContext::new(meta, &target).with_project_source(&project, scope.clone());
        // The registered adapter calls nara_import_baozi::import_with_report. Recording
        // its companion reads catches edits to external buffers and textures as well.
        let mut registry = ImporterRegistry::new();
        nara_import_baozi::register(&mut registry)?;
        let (bundle, manifest) = registry.import_with_dependencies(&bytes, &context)?;
        let companions = manifest
            .filter(|m| m.stem_resolutions().next().is_none())
            .map(|m| {
                m.files()
                    .iter()
                    .map(|(path, file)| Companion {
                        path: path.clone(),
                        id: file.id,
                        meta: file.meta,
                        content: file.content.map(|content| content.hash),
                    })
                    .collect()
            });
        let model = ModelAsset::from_cooked(&bundle.primary().bytes)?;
        let mut skeletons = HashMap::new();
        let mut meshes = HashMap::new();
        let mut convex_hulls = Vec::new();
        let mut materials = HashMap::new();
        let mut images = HashMap::new();
        for product in bundle.subproducts() {
            let key = product.reference;
            match product.kind {
                kind if kind == nara_asset::convex_hull::convex_collision_kind() => {
                    nara_asset::convex_hull::ConvexHullSetAsset::from_cooked(&product.bytes)?;
                    convex_hulls.push(key)
                }
                NpakEntryKind::Skeleton => {
                    skeletons.insert(key, SkeletonAsset::from_cooked(&product.bytes)?);
                }
                NpakEntryKind::Mesh => {
                    meshes.insert(key, MeshAsset::from_cooked(&product.bytes)?);
                }
                NpakEntryKind::Material3d => {
                    materials.insert(key, Material3dAsset::from_cooked(&product.bytes)?);
                }
                NpakEntryKind::Image => {
                    images.insert(key, ImageAsset::from_cooked(&product.bytes)?);
                }
                _ => {}
            }
        }
        let nodes = model.nodes();
        let transforms: Vec<_> = nodes
            .iter()
            .map(|n| {
                Transform::try_from_affine(n.local_transform).context("invalid model transform")
            })
            .collect::<Result<_>>()?;
        let globals = global_poses(&model, &transforms);
        let mut bounds: Option<Aabb3d> = None;
        let mut pick_triangles = Vec::new();
        let mut skins = Vec::with_capacity(nodes.len());
        for (node, global) in nodes.iter().zip(&globals) {
            let transform = global.context("missing node pose")?;
            // Match the runtime mesh-local palette. Resolve the complete forest first,
            // since the joints can follow the mesh or belong to a different root.
            let skin = if let Some(binding) = &node.skin {
                let skeleton = skeletons
                    .get(&binding.skeleton)
                    .context("missing skeleton product")?;
                ensure!(
                    binding.joints.len() == skeleton.joints().len(),
                    "skin joint count mismatch"
                );
                ensure!(
                    transform.matrix3.determinant() != 0.,
                    "singular skinned node transform"
                );
                let inverse = transform.inverse();
                let palette = binding
                    .joints
                    .iter()
                    .zip(skeleton.joints())
                    .map(|(&i, joint)| {
                        let pose = globals[i as usize].context("missing joint pose")?;
                        Ok(Mat4::from(inverse * pose * joint.inverse_bind))
                    })
                    .collect::<Result<Vec<_>>>()?;
                Some((skeleton, SkinnedMesh::new(palette)?))
            } else {
                None
            };
            for primitive in &node.primitives {
                let mesh = meshes
                    .get(&primitive.mesh)
                    .context("missing mesh product")?;
                if let Some((skeleton, _)) = &skin {
                    mesh.validate_skin(skeleton)?;
                }
                let weights = node
                    .morph_weights
                    .as_deref()
                    .unwrap_or(mesh.default_morph_weights());
                ensure!(
                    weights.len() == mesh.morph_targets().len(),
                    "morph weight count mismatch"
                );
                let part = posed_bounds(
                    mesh,
                    transform,
                    weights,
                    skin.as_ref().map(|(_, pose)| pose),
                    &mut pick_triangles,
                )?;
                bounds = Some(bounds.map_or(part, |b| b.union(part)));
            }
            skins.push(skin.map(|(_, pose)| pose));
        }
        Ok(Arc::new(Self {
            record: record.clone(),
            scope: scope.clone(),
            skins,
            digest,
            companions,
            model,
            transforms,
            meshes,
            convex_hulls,
            materials,
            images,
            triangles: pick_triangles.into(),
            bounds: bounds.context("model has no mesh geometry")?,
        }))
    }

    #[cfg(test)]
    pub(crate) fn from_model_for_test(
        id: AssetId,
        model: ModelAsset,
        meshes: HashMap<AssetProductRef, MeshAsset>,
    ) -> Arc<Self> {
        let transforms: Vec<_> = model
            .nodes()
            .iter()
            .map(|node| Transform::try_from_affine(node.local_transform).unwrap())
            .collect();
        let skins = vec![None; model.nodes().len()];
        let bounds = Aabb3d::from_center_half_extents(Vec3::ZERO, Vec3::splat(0.5)).unwrap();
        Arc::new(Self {
            record: AssetRecord::new(
                id,
                AssetSourcePath::new("assets/test.glb").unwrap(),
                AssetSourceKind::Other(nara_asset::MODEL_IMPORTER.to_owned()),
            ),
            scope: AssetPathScope::under(AssetSourcePath::new("assets").unwrap()),
            skins,
            digest: blake3::hash(b"test-model"),
            companions: None,
            model,
            transforms,
            meshes,
            convex_hulls: Vec::new(),
            materials: HashMap::new(),
            images: HashMap::new(),
            bounds,
            triangles: Arc::from([]),
        })
    }
}

fn posed_bounds(
    mesh: &MeshAsset,
    transform: Affine3A,
    weights: &[f32],
    skin: Option<&SkinnedMesh>,
    triangles: &mut Vec<[Vec3; 3]>,
) -> Result<Aabb3d> {
    let mut positions = std::borrow::Cow::Borrowed(mesh.positions());
    for (target, &weight) in mesh.morph_targets().iter().zip(weights) {
        if weight == 0. {
            continue;
        }
        match &target.positions {
            Some(MorphDelta3d::Dense(values)) => {
                for (p, delta) in positions.to_mut().iter_mut().zip(values) {
                    *p += *delta * weight;
                }
            }
            Some(MorphDelta3d::Sparse { indices, values }) => {
                let points = positions.to_mut();
                for (&i, delta) in indices.iter().zip(values) {
                    points[i as usize] += *delta * weight;
                }
            }
            None => {}
        }
    }
    if let Some(skin) = skin {
        let influences = mesh
            .attributes()
            .skin
            .as_ref()
            .context("missing skin stream")?;
        for (p, vertex) in positions.to_mut().iter_mut().zip(influences) {
            *p = vertex.joints.iter().zip(vertex.weights).fold(
                Vec3::ZERO,
                |sum, (&joint, weight)| {
                    sum + skin.joint_matrices()[joint as usize].transform_point3(*p) * weight
                },
            );
        }
    }
    // Cache the same node, morph and skin pose used for the preview bounds.
    if mesh.topology() == MeshTopology::TriangleList {
        let mut indices = mesh.indices().iter();
        while let (Some(a), Some(b), Some(c)) = (indices.next(), indices.next(), indices.next()) {
            triangles
                .push([a, b, c].map(|index| transform.transform_point3(positions[index as usize])));
        }
    }
    Aabb3d::from_points(positions.iter().map(|p| transform.transform_point3(*p)))
        .context("invalid posed bounds")
}

#[cfg(test)]
mod tests;
