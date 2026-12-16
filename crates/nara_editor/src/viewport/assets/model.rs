use super::*;
use anyhow::{Context, Result, ensure};
use nara_asset::{
    AssetPathScope, ImportContext, ImportDependencyIo, ImporterRegistry, NpakEntryKind,
    model::{Material3dAsset, MeshAsset, ModelAsset},
    source::ProjectAssetSource,
};
use nara_core::{Aabb3d, Affine3A};
use nara_scene::spatial::Transform3d;

pub(in crate::viewport) struct PreparedModel {
    record: AssetRecord,
    digest: blake3::Hash,
    companions: Option<Vec<Companion>>,
    pub model: ModelAsset,
    pub transforms: Vec<Transform3d>,
    pub meshes: HashMap<AssetProductRef, MeshAsset>,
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

impl PreparedModel {
    pub(super) fn load(
        reference: AssetProductRef,
        directory: &DirAssetSource,
        database: &ProjectAssetDatabase,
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
            ImportContext::new(meta, &target).with_project_source(&project, AssetPathScope::ROOT);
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
        let mut meshes = HashMap::new();
        let mut materials = HashMap::new();
        let mut images = HashMap::new();
        for product in bundle.subproducts() {
            let key = product.reference;
            match product.kind {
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
        let transforms = nodes
            .iter()
            .map(|n| {
                Transform3d::try_from_affine(n.local_transform).context("invalid model transform")
            })
            .collect::<Result<_>>()?;
        // Validated forests permit parents after children. Resolve each chain once without
        // recursing, then transform the actual vertices to avoid inflating rotated bounds.
        let mut globals = vec![None; nodes.len()];
        let mut chain = Vec::new();
        let mut bounds: Option<Aabb3d> = None;
        for (index, node) in nodes.iter().enumerate() {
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
                transform *= nodes[i].local_transform;
                globals[i] = Some(transform);
            }
            for primitive in &node.primitives {
                let mesh = meshes
                    .get(&primitive.mesh)
                    .context("missing mesh product")?;
                let part = Aabb3d::from_points(
                    mesh.positions()
                        .iter()
                        .map(|p| transform.transform_point3(*p)),
                )
                .context("invalid mesh bounds")?;
                bounds = Some(match bounds {
                    Some(b) => b.union(part),
                    None => part,
                });
            }
        }
        Ok(Arc::new(Self {
            record: record.clone(),
            digest,
            companions,
            model,
            transforms,
            meshes,
            materials,
            images,
            bounds: bounds.context("model has no mesh geometry")?,
        }))
    }
}
