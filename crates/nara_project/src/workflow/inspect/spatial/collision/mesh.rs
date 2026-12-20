use std::{collections::BTreeMap, sync::Arc};

use nara_asset::{
    AssetProductRef,
    convex_hull::ConvexHullSetAsset,
    model::{MeshAsset, ModelAsset},
};
#[cfg(feature = "baozi-importer")]
use nara_asset::{ImportedBundle, NpakEntryKind};
use nara_core::AssetId;

use crate::workflow::inspect::{Diagnostic, Inspection};

#[derive(Clone, Debug, thiserror::Error)]
pub(in super::super) enum MeshSourceError {
    #[error("{0}")]
    Unavailable(String),
    #[error("{}", .0.message)]
    Import(Arc<Diagnostic>),
}

pub(in super::super) struct MeshSources<'a> {
    index: &'a Inspection,
    meshes: BTreeMap<AssetProductRef, Result<Arc<MeshAsset>, MeshSourceError>>,
    models: BTreeMap<AssetProductRef, Result<Arc<ModelAsset>, MeshSourceError>>,
    hull_sets: BTreeMap<AssetProductRef, Result<Arc<ConvexHullSetAsset>, MeshSourceError>>,
    digests: BTreeMap<AssetId, String>,
    #[cfg(feature = "baozi-importer")]
    bundles: BTreeMap<AssetId, Result<ImportedBundle, MeshSourceError>>,
}

impl<'a> MeshSources<'a> {
    pub(in super::super) fn new(index: &'a Inspection) -> Self {
        Self {
            index,
            meshes: BTreeMap::new(),
            models: BTreeMap::new(),
            hull_sets: BTreeMap::new(),
            digests: BTreeMap::new(),
            #[cfg(feature = "baozi-importer")]
            bundles: BTreeMap::new(),
        }
    }

    pub(super) fn hull_set(
        &mut self,
        reference: AssetProductRef,
    ) -> Result<Arc<ConvexHullSetAsset>, MeshSourceError> {
        if let Some(set) = self.hull_sets.get(&reference) {
            return set.clone();
        }
        #[cfg(feature = "baozi-importer")]
        let asset = self
            .bytes(reference, nara_asset::convex_hull::convex_collision_kind())
            .and_then(|bytes| {
                ConvexHullSetAsset::from_cooked(bytes)
                    .map_err(|error| MeshSourceError::Unavailable(error.to_string()))
            })
            .map(Arc::new);
        #[cfg(not(feature = "baozi-importer"))]
        let asset = self.missing_importer(reference);
        self.hull_sets.insert(reference, asset.clone());
        asset
    }

    pub(in super::super) fn into_digests(self) -> BTreeMap<AssetId, String> {
        self.digests
    }

    pub(in super::super) fn mesh(
        &mut self,
        reference: AssetProductRef,
    ) -> Result<Arc<MeshAsset>, MeshSourceError> {
        if let Some(mesh) = self.meshes.get(&reference) {
            return mesh.clone();
        }
        #[cfg(feature = "baozi-importer")]
        let asset = self
            .bytes(reference, NpakEntryKind::Mesh)
            .and_then(|bytes| {
                MeshAsset::from_cooked(bytes)
                    .map_err(|error| MeshSourceError::Unavailable(error.to_string()))
            })
            .map(Arc::new);
        #[cfg(not(feature = "baozi-importer"))]
        let asset = self.missing_importer(reference);
        self.meshes.insert(reference, asset.clone());
        asset
    }

    pub(in super::super) fn model(
        &mut self,
        reference: AssetProductRef,
    ) -> Result<Arc<ModelAsset>, MeshSourceError> {
        if let Some(model) = self.models.get(&reference) {
            return model.clone();
        }
        #[cfg(feature = "baozi-importer")]
        let asset = self
            .bytes(reference, NpakEntryKind::Model)
            .and_then(|bytes| {
                ModelAsset::from_cooked(bytes)
                    .map_err(|error| MeshSourceError::Unavailable(error.to_string()))
            })
            .map(Arc::new);
        #[cfg(not(feature = "baozi-importer"))]
        let asset = self.missing_importer(reference);
        self.models.insert(reference, asset.clone());
        asset
    }

    #[cfg(not(feature = "baozi-importer"))]
    fn missing_importer<T>(&self, reference: AssetProductRef) -> Result<T, MeshSourceError> {
        let id = reference.source_id();
        let asset = self
            .index
            .record_for_id(id)
            .and_then(|record| self.index.indexed_asset(record))
            .ok_or_else(|| {
                MeshSourceError::Unavailable(format!("Source asset {id} is unavailable."))
            })?;
        if asset.meta().importer() != nara_asset::MODEL_IMPORTER {
            return Err(MeshSourceError::Unavailable(format!(
                "Source {} does not expose model products to inspection.",
                asset.path(),
            )));
        }
        Err(MeshSourceError::Import(Arc::new(asset.locate(
            Diagnostic::error(
                "nara.import.baozi_unavailable",
                "import",
                "Build nara with --features baozi-importer to read collision mesh products.",
            ),
        ))))
    }

    #[cfg(feature = "baozi-importer")]
    fn bytes(
        &mut self,
        reference: AssetProductRef,
        kind: NpakEntryKind,
    ) -> Result<&[u8], MeshSourceError> {
        let id = reference.source_id();
        let index = self.index;
        let digests = &mut self.digests;
        let bundle = self.bundles.entry(id).or_insert_with(|| {
            let asset = index
                .record_for_id(id)
                .and_then(|record| index.indexed_asset(record))
                .ok_or_else(|| {
                    MeshSourceError::Unavailable(format!("Source asset {id} is unavailable."))
                })?;
            if asset.meta().importer() != nara_asset::MODEL_IMPORTER {
                return Err(MeshSourceError::Unavailable(format!(
                    "Source {} does not expose model products to inspection.",
                    asset.path()
                )));
            }
            nara_cook::source::import_model(&index.source(), index.asset_root(), asset, |bytes| {
                digests.insert(id, blake3::hash(bytes).to_hex().to_string());
            })
            .map(|report| report.bundle)
            .map_err(|error| MeshSourceError::Import(Arc::new(error.diagnostics()[0].clone())))
        });
        let product = bundle
            .as_ref()
            .map_err(Clone::clone)?
            .get(reference)
            .filter(|product| product.kind == kind)
            .ok_or_else(|| {
                MeshSourceError::Unavailable(format!(
                    "Source asset {id} has no {kind:?} product {reference}."
                ))
            })?;
        Ok(&product.bytes)
    }
}

#[cfg(feature = "delivery")]
impl MeshSources<'_> {
    fn nav_error(
        &self,
        reference: AssetProductRef,
        error: MeshSourceError,
    ) -> nara_nav::bake::NavSceneAssetError {
        let indexed_path = self
            .index
            .record_for_id(reference.source_id())
            .map(|record| record.path().as_str().to_owned());
        match error {
            MeshSourceError::Unavailable(reason) => nara_nav::bake::NavSceneAssetError {
                source_path: indexed_path,
                reason,
            },
            MeshSourceError::Import(diagnostic) => nara_nav::bake::NavSceneAssetError {
                source_path: diagnostic.path.clone().or(indexed_path),
                reason: diagnostic.message.clone(),
            },
        }
    }
}

#[cfg(feature = "delivery")]
impl nara_nav::bake::NavSceneGeometryResolver for MeshSources<'_> {
    fn resolve_model(
        &mut self,
        reference: AssetProductRef,
    ) -> Result<Arc<ModelAsset>, nara_nav::bake::NavSceneAssetError> {
        self.model(reference)
            .map_err(|error| self.nav_error(reference, error))
    }

    fn resolve_mesh(
        &mut self,
        reference: AssetProductRef,
    ) -> Result<Arc<MeshAsset>, nara_nav::bake::NavSceneAssetError> {
        self.mesh(reference)
            .map_err(|error| self.nav_error(reference, error))
    }

    fn resolve_convex_hull_set(
        &mut self,
        reference: AssetProductRef,
    ) -> Result<Arc<ConvexHullSetAsset>, nara_nav::bake::NavSceneAssetError> {
        self.hull_set(reference)
            .map_err(|error| self.nav_error(reference, error))
    }
}
