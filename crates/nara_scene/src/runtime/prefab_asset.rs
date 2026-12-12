use std::{collections::BTreeSet, sync::Arc};

use nara_asset::{AssetLoadContext, AssetLoader, AssetProductRef, NpakEntryKind, RuntimeAssetMode};

use crate::cooked::{CookedPrefab, CookedSceneError, UnknownComponentPolicy};

use super::{SceneAssetError, SceneAssetLoader, record_scene_dependencies};

/// Validated NPRF bytes and their immediate and deferred product dependencies.
#[derive(Clone, Debug)]
pub struct PrefabAsset {
    bytes: Arc<[u8]>,
    dependencies: Arc<[AssetProductRef]>,
    deferred_dependencies: Arc<[AssetProductRef]>,
}

impl PrefabAsset {
    pub fn from_cooked(bytes: impl Into<Arc<[u8]>>) -> Result<Self, CookedSceneError> {
        Self::read_cooked(bytes.into(), |_| Ok(()))
    }

    fn read_cooked<E: From<CookedSceneError>>(
        bytes: Arc<[u8]>,
        inspect: impl FnOnce(&CookedPrefab<'_>) -> Result<(), E>,
    ) -> Result<Self, E> {
        let cooked = CookedPrefab::parse(&bytes)?;
        inspect(&cooked)?;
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
    source: SceneAssetLoader,
}

impl PrefabAssetLoader {
    /// Shares the scene loader's component codecs and dependency kind declarations.
    #[must_use]
    pub fn new(source: SceneAssetLoader) -> Self {
        Self { source }
    }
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
        let (bytes, embedded_prefabs) = match context.mode() {
            RuntimeAssetMode::Cooked => (Arc::from(bytes), BTreeSet::new()),
            #[cfg(feature = "cook")]
            RuntimeAssetMode::Source => {
                let (cooked, prefabs) = self.source.with_source_documents(
                    bytes,
                    context,
                    nara_asset::PREFAB_IMPORTER,
                    |id, prefab, schemas, load| crate::cook::cook_prefab(id, prefab, schemas, load),
                )?;
                (cooked.bytes.into(), prefabs)
            }
            #[cfg(not(feature = "cook"))]
            RuntimeAssetMode::Source => return Err(SceneAssetError::SourceDisabled),
        };
        PrefabAsset::read_cooked(bytes, |prefab| {
            let registry = self.source.native_registry()?;
            let prepared = prefab.prepare_template(&registry, UnknownComponentPolicy::Skip)?;
            record_scene_dependencies(
                &self.source.dependency_kinds.snapshot()?,
                context,
                &prepared,
                NpakEntryKind::Prefab,
                &embedded_prefabs,
                prefab.asset_dependencies(),
                prefab.deferred_asset_dependencies(),
            )
        })
    }
}
