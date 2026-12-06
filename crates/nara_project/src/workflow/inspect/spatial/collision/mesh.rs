use std::{collections::BTreeMap, sync::Arc};

use nara_asset::{
    AssetProductRef,
    model::{MeshAsset, ModelAsset},
};
#[cfg(feature = "baozi-importer")]
use nara_asset::{ImportedBundle, NpakEntryKind};
#[cfg(feature = "baozi-importer")]
use nara_core::AssetId;

use crate::workflow::inspect::Inspection;

pub(in super::super) struct MeshSources<'a> {
    index: &'a Inspection,
    meshes: BTreeMap<AssetProductRef, Result<Arc<MeshAsset>, String>>,
    models: BTreeMap<AssetProductRef, Result<Arc<ModelAsset>, String>>,
    #[cfg(feature = "baozi-importer")]
    bundles: BTreeMap<AssetId, Result<ImportedBundle, String>>,
}

impl<'a> MeshSources<'a> {
    pub(in super::super) fn new(index: &'a Inspection) -> Self {
        Self {
            index,
            meshes: BTreeMap::new(),
            models: BTreeMap::new(),
            #[cfg(feature = "baozi-importer")]
            bundles: BTreeMap::new(),
        }
    }

    pub(in super::super) fn mesh(
        &mut self,
        reference: AssetProductRef,
    ) -> Result<Arc<MeshAsset>, String> {
        if let Some(mesh) = self.meshes.get(&reference) {
            return mesh.clone();
        }
        #[cfg(feature = "baozi-importer")]
        let asset = self
            .bytes(reference, NpakEntryKind::Mesh)
            .and_then(|bytes| MeshAsset::from_cooked(bytes).map_err(|error| error.to_string()))
            .map(Arc::new);
        #[cfg(not(feature = "baozi-importer"))]
        let asset = self.missing_importer(reference);
        self.meshes.insert(reference, asset.clone());
        asset
    }

    pub(in super::super) fn model(
        &mut self,
        reference: AssetProductRef,
    ) -> Result<Arc<ModelAsset>, String> {
        if let Some(model) = self.models.get(&reference) {
            return model.clone();
        }
        #[cfg(feature = "baozi-importer")]
        let asset = self
            .bytes(reference, NpakEntryKind::Model)
            .and_then(|bytes| ModelAsset::from_cooked(bytes).map_err(|error| error.to_string()))
            .map(Arc::new);
        #[cfg(not(feature = "baozi-importer"))]
        let asset = self.missing_importer(reference);
        self.models.insert(reference, asset.clone());
        asset
    }

    #[cfg(not(feature = "baozi-importer"))]
    fn missing_importer<T>(&self, reference: AssetProductRef) -> Result<T, String> {
        let id = reference.source_id();
        let reason = self.index.record_for_id(id).map_or_else(
            || format!("Source asset {id} is unavailable."),
            |asset| {
                format!(
                    "Source {} requires the baozi-importer feature to resolve model products.",
                    asset.path()
                )
            },
        );
        Err(reason)
    }

    #[cfg(feature = "baozi-importer")]
    fn bytes(&mut self, reference: AssetProductRef, kind: NpakEntryKind) -> Result<&[u8], String> {
        let id = reference.source_id();
        let index = self.index;
        let bundle = self.bundles.entry(id).or_insert_with(|| {
            let asset = index
                .record_for_id(id)
                .and_then(|record| index.indexed_asset(record))
                .ok_or_else(|| format!("Source asset {id} is unavailable."))?;
            if asset.meta.importer() != nara_asset::MODEL_IMPORTER {
                return Err(format!(
                    "Source {} does not expose model products to inspection.",
                    asset.path()
                ));
            }
            crate::workflow::inspect::model::import(&index.source(), &index.asset_root, asset)
                .map(|report| report.bundle)
                .map_err(|error| error.to_string())
        });
        let product = bundle
            .as_ref()
            .map_err(|error| error.to_owned())?
            .get(reference)
            .filter(|product| product.kind == kind)
            .ok_or_else(|| format!("Source asset {id} has no {kind:?} product {reference}."))?;
        Ok(&product.bytes)
    }
}
