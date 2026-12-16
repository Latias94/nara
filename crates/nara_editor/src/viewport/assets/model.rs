use super::*;
use anyhow::{Context, Result, ensure};
use nara_asset::{
    AssetPathScope, ImportContext, ImportDependencyIo, ImporterRegistry, NpakEntryKind,
    model::{Material3dAsset, MeshAsset, ModelAsset, MorphDelta3d, SkeletonAsset},
    source::ProjectAssetSource,
};
use nara_core::{Aabb3d, Affine3A, Mat4, Vec3};
use nara_render_3d::SkinnedMesh;
use nara_scene::spatial::Transform3d;

pub(in crate::viewport) struct PreparedModel {
    record: AssetRecord,
    scope: AssetPathScope,
    pub skins: Vec<Option<SkinnedMesh>>,
    digest: blake3::Hash,
    companions: Option<Vec<Companion>>,
    pub model: ModelAsset,
    pub transforms: Vec<Transform3d>,
    pub meshes: HashMap<AssetProductRef, MeshAsset>,
    convex_hulls: Vec<AssetProductRef>,
    pub materials: HashMap<AssetProductRef, Material3dAsset>,
    pub images: HashMap<AssetProductRef, ImageAsset>,
    pub bounds: Aabb3d,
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

impl PreviewAssets {
    /// A model's primary product cannot be used as a physics mesh. Choose the
    /// first drawable primitive in source order and verify the imported product.
    pub(crate) fn collider_product(
        &self,
        project: &nara_editor_core::EditorProject,
        id: AssetId,
        kind: nara_editor_core::ColliderProduct,
    ) -> Result<AssetProductRef> {
        ensure!(
            project.asset_importer(id) == Some(nara_asset::MODEL_IMPORTER),
            "Select a model containing collision geometry"
        );
        let reference = AssetProductRef::primary(id);
        let root = AssetSourcePath::new(project.manifest().paths.assets.as_str())?;
        let model = PreparedModel::load(
            reference,
            &DirAssetSource::new(project.directory())?,
            project.asset_database(),
            &AssetPathScope::under(root),
            self.models.get(&reference),
        )?;
        let nodes = model.model.nodes();
        match kind {
            nara_editor_core::ColliderProduct::Mesh => nodes
                .iter()
                .flat_map(|node| &node.primitives)
                .map(|p| p.mesh)
                .find(|key| model.meshes.contains_key(key))
                .context("Selected model has no mesh"),
            nara_editor_core::ColliderProduct::ConvexHullSet => nodes
                .iter()
                .filter_map(|node| node.convex_hull_product())
                .find(|key| model.convex_hulls.contains(key))
                .context(
                    "Selected model has no convex hull set. Import it with convex decomposition.",
                ),
        }
    }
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
                Transform3d::try_from_affine(n.local_transform).context("invalid model transform")
            })
            .collect::<Result<_>>()?;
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
        let mut bounds: Option<Aabb3d> = None;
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
            bounds: bounds.context("model has no mesh geometry")?,
        }))
    }
}

fn posed_bounds(
    mesh: &MeshAsset,
    transform: Affine3A,
    weights: &[f32],
    skin: Option<&SkinnedMesh>,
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
    Aabb3d::from_points(positions.iter().map(|p| transform.transform_point3(*p)))
        .context("invalid posed bounds")
}

/// One product table for the entire preview. A product is retired only when the
/// last path from an entity, a primitive or a material disappears.
#[derive(Clone, Default)]
pub(in crate::viewport) struct Surfaces {
    pub materials: HashMap<AssetProductRef, Material3dAsset>,
    pub images: HashMap<AssetProductRef, ImageAsset>,
    hashes: HashMap<AssetProductRef, [u8; 32]>,
}

impl Surfaces {
    pub fn same_content(&self, other: &Self) -> bool {
        self.hashes == other.hashes && self.materials.len() == other.materials.len()
    }

    pub fn unchanged(&self, other: &Self, key: &AssetProductRef) -> bool {
        self.hashes
            .get(key)
            .is_some_and(|v| other.hashes.get(key) == Some(v))
    }
}

struct SurfaceSources<'a> {
    project: ProjectAssetSource<'a>,
    database: &'a ProjectAssetDatabase,
    scope: &'a AssetPathScope,
    models: &'a HashMap<AssetProductRef, Arc<PreparedModel>>,
    bundles: HashMap<AssetId, nara_asset::ImportedBundle>,
}

impl SurfaceSources<'_> {
    fn read(&self, id: AssetId, limit: usize) -> Result<Vec<u8>> {
        Ok(nara_core::vfs::read_bounded(
            &mut self.project.open_verified_asset(id)?,
            limit,
        )?)
    }

    fn meta(&self, key: AssetProductRef, importer: &str) -> Result<&nara_asset::AssetMeta> {
        let meta = self
            .database
            .record_for_stable_id(key.source_id())
            .and_then(AssetRecord::meta)
            .context("override source or sidecar is missing")?;
        ensure!(
            meta.importer() == importer,
            "expected {importer} override, found {}",
            meta.importer()
        );
        Ok(meta)
    }

    fn subproduct(&mut self, key: AssetProductRef, expected: NpakEntryKind) -> Result<&[u8]> {
        let id = key.source_id();
        if !self.bundles.contains_key(&id) {
            let meta = self.meta(key, nara_asset::MODEL_IMPORTER)?;
            let data = self.read(id, ImportDependencyIo::MAX_FILE_BYTES)?;
            let target = nara_asset::cook::host_import_target();
            let context = ImportContext::new(meta, &target)
                .with_project_source(&self.project, self.scope.clone());
            let mut registry = ImporterRegistry::new();
            nara_import_baozi::register(&mut registry)?;
            let bundle = registry.import(&data, &context)?;
            self.bundles.insert(id, bundle);
        }
        let product = self.bundles[&id]
            .get(key)
            .context("missing override subproduct")?;
        ensure!(product.kind == expected, "wrong override product type");
        Ok(&product.bytes)
    }

    fn material(&mut self, key: AssetProductRef) -> Result<Material3dAsset> {
        if let Some(model) = self.models.get(&AssetProductRef::primary(key.source_id())) {
            return model
                .materials
                .get(&key)
                .cloned()
                .context("missing material product");
        }
        if key.is_primary() {
            self.meta(key, nara_asset::MATERIAL_3D_IMPORTER)?;
            let bytes = self.read(key.source_id(), MAX_MATERIAL_BYTES as usize)?;
            let descriptor = nara_asset::parse_authoring_ron(std::str::from_utf8(&bytes)?)?;
            return Ok(Material3dAsset::new(descriptor)?);
        }
        Ok(Material3dAsset::from_cooked(
            self.subproduct(key, NpakEntryKind::Material3d)?,
        )?)
    }

    fn image(&mut self, key: AssetProductRef) -> Result<ImageAsset> {
        if let Some(model) = self.models.get(&AssetProductRef::primary(key.source_id())) {
            return model
                .images
                .get(&key)
                .cloned()
                .context("missing image product");
        }
        if key.is_primary() {
            let meta = self.meta(key, nara_asset::IMAGE_IMPORTER)?;
            return Ok(decode_png_source(
                &self.read(key.source_id(), MAX_PNG_BYTES)?,
                meta,
            )?);
        }
        Ok(ImageAsset::from_cooked(
            self.subproduct(key, NpakEntryKind::Image)?,
        )?)
    }
}

impl PreviewAssets {
    pub(super) fn resolve_surfaces(
        &mut self,
        directory: &DirAssetSource,
        database: &ProjectAssetDatabase,
        scope: &AssetPathScope,
        previous: Option<&Self>,
        overrides: Vec<AssetProductRef>,
        sky_products: Vec<AssetProductRef>,
    ) {
        let mut sources = SurfaceSources {
            project: ProjectAssetSource::new(directory, database),
            database,
            scope,
            models: &self.models,
            bundles: HashMap::new(),
        };
        let materials = self
            .models
            .values()
            .flat_map(|model| model.model.dependencies())
            .filter_map(|(key, kind)| (kind == NpakEntryKind::Material3d).then_some(key))
            .chain(overrides)
            .collect::<std::collections::BTreeSet<_>>();
        let mut images = sky_products
            .into_iter()
            .collect::<std::collections::BTreeSet<_>>();
        for key in materials {
            let result = sources.material(key).and_then(|value| {
                let hash = *blake3::hash(&value.encode_cooked()?).as_bytes();
                Ok((value, hash))
            });
            let (value, hash) = match result {
                Ok(pair) => pair,
                Err(source) => {
                    self.errors.insert(
                        key,
                        Arc::new(ViewportError::Model {
                            model: key,
                            source: source.context("material override"),
                        }),
                    );
                    let Some(old) = previous
                        .map(|old| &old.surfaces)
                        .filter(|s| s.materials.contains_key(&key))
                    else {
                        continue;
                    };
                    (old.materials[&key].clone(), old.hashes[&key])
                }
            };
            images.extend(value.dependencies().map(|(id, _)| id));
            self.surfaces.hashes.insert(key, hash);
            self.surfaces.materials.insert(key, value);
        }
        for key in images {
            let existing = self
                .images
                .get(&key.source_id())
                .filter(|_| key.is_primary());
            let image = match existing.cloned().map_or_else(|| sources.image(key), Ok) {
                Ok(image) => image,
                Err(source) => {
                    self.errors.insert(
                        key,
                        Arc::new(ViewportError::Model {
                            model: key,
                            source: source.context("texture override"),
                        }),
                    );
                    let Some(old) = previous.and_then(|old| old.surfaces.images.get(&key)) else {
                        continue;
                    };
                    old.clone()
                }
            };
            self.surfaces
                .hashes
                .insert(key, image.content_hash().as_bytes());
            self.surfaces.images.insert(key, image);
        }
    }
}
