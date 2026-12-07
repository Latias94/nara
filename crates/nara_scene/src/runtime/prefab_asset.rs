use std::sync::Arc;

use nara_asset::{AssetLoadContext, AssetLoader, AssetProductRef, NpakEntryKind, RuntimeAssetMode};

use crate::cooked::{CookedPrefab, CookedSceneError};

#[cfg(feature = "cook")]
use super::SceneAssetLoader;
use super::{SceneAssetError, record_scene_dependencies};

/// Validated NPRF bytes and their immediate and deferred product dependencies.
#[derive(Clone, Debug)]
pub struct PrefabAsset {
    bytes: Arc<[u8]>,
    dependencies: Arc<[AssetProductRef]>,
    deferred_dependencies: Arc<[AssetProductRef]>,
}

impl PrefabAsset {
    pub fn from_cooked(bytes: impl Into<Arc<[u8]>>) -> Result<Self, CookedSceneError> {
        let bytes = bytes.into();
        let cooked = CookedPrefab::parse(&bytes)?;
        let dependencies = Arc::from(cooked.asset_dependencies());
        let deferred_dependencies = Arc::from(cooked.deferred_asset_dependencies());
        Ok(Self {
            bytes,
            dependencies,
            deferred_dependencies,
        })
    }

    #[must_use]
    pub fn bytes(&self) -> &[u8] {
        &self.bytes
    }

    #[must_use]
    pub fn asset_dependencies(&self) -> &[AssetProductRef] {
        &self.dependencies
    }

    #[must_use]
    pub fn deferred_asset_dependencies(&self) -> &[AssetProductRef] {
        &self.deferred_dependencies
    }
}

/// Reads cooked NPRF or cooks authored prefabs using the live scene schema catalog.
#[derive(Clone, Default)]
pub struct PrefabAssetLoader {
    #[cfg(feature = "cook")]
    pub(super) source: SceneAssetLoader,
}

impl AssetLoader for PrefabAssetLoader {
    type Asset = PrefabAsset;
    type Error = SceneAssetError;

    fn cooked_kind(&self) -> Option<NpakEntryKind> {
        Some(NpakEntryKind::Prefab)
    }

    fn load(
        &self,
        bytes: &[u8],
        context: &mut AssetLoadContext<'_>,
    ) -> Result<PrefabAsset, SceneAssetError> {
        let asset = match context.mode() {
            RuntimeAssetMode::Cooked => PrefabAsset::from_cooked(bytes)?,
            #[cfg(feature = "cook")]
            RuntimeAssetMode::Source => {
                let cooked = self.source.with_source_documents(
                    bytes,
                    context,
                    nara_asset::PREFAB_IMPORTER,
                    |id, prefab, schemas, load| crate::cook::cook_prefab(id, prefab, schemas, load),
                )?;
                PrefabAsset::from_cooked(cooked.bytes)?
            }
            #[cfg(not(feature = "cook"))]
            RuntimeAssetMode::Source => return Err(SceneAssetError::SourceDisabled),
        };
        record_scene_dependencies(
            context,
            asset.asset_dependencies(),
            asset.deferred_asset_dependencies(),
        );
        Ok(asset)
    }
}
