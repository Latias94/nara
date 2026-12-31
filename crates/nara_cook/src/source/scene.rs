//! Scene selection and baked provenance.

use super::{BakedSceneSettings, IndexedAsset, InspectError, Inspection, scene_code};
use crate::diagnostics::Diagnostic;
use nara_asset::{
    AssetMeta, AssetProductRef, AssetRecord, BAKED_SCENE_IMPORTER, ProjectAssetDatabase,
    SCENE_IMPORTER,
};
use nara_core::AssetId;

impl Inspection {
    /// Selects the runtime product without opening the editable source document.
    pub fn select_scene_product(
        &self,
        asset: IndexedAsset<'_>,
    ) -> Result<AssetProductRef, InspectError> {
        Ok(scene_selection(asset)?.delivery_product)
    }

    /// Resolves both products of a scene selection from the same indexed snapshot.
    pub fn select_scene(&self, asset: IndexedAsset<'_>) -> Result<SceneSelection, InspectError> {
        resolve_scene_selection(&self.scan.database, asset)
    }

    pub fn resolve_scene(&self, target: &str) -> Result<SceneSelection, InspectError> {
        self.select_scene(self.resolve_scoped(target)?)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SceneProvenance {
    Authored,
    Baked,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SceneSelection {
    pub delivery_product: AssetProductRef,
    pub authored_asset: AssetId,
    pub provenance: SceneProvenance,
}

pub fn baked_scene_id(authored: AssetId) -> Option<AssetId> {
    let reference = AssetProductRef::named(authored, "nara.bake-lighting.scene")?;
    AssetId::try_from_uuid(reference.product().as_subproduct()?).ok()
}

/// Reads the baked scene sidecar and verifies the derived identity of its published scene.
pub fn baked_scene_provenance(meta: &AssetMeta, baked: AssetId) -> Result<AssetId, String> {
    Ok(baked_scene_settings(meta, baked)?.authored_scene)
}

pub(crate) fn baked_scene_settings(
    meta: &AssetMeta,
    baked: AssetId,
) -> Result<BakedSceneSettings, String> {
    if meta.importer() != BAKED_SCENE_IMPORTER || meta.id() != baked {
        return Err(format!("asset UUID {baked} belongs to a different source"));
    }
    let settings = meta
        .settings::<BakedSceneSettings>()
        .map_err(|error| error.to_string())?;
    let authored = settings.authored_scene;
    if baked_scene_id(authored) != Some(baked) {
        return Err(format!(
            "invalid authored scene identity {authored} for baked scene {baked}"
        ));
    }
    Ok(settings)
}

pub fn resolve_scene_selection(
    database: &ProjectAssetDatabase,
    asset: IndexedAsset<'_>,
) -> Result<SceneSelection, InspectError> {
    let selected = scene_selection(asset)?;
    if selected.provenance == SceneProvenance::Baked
        && database
            .record_for_stable_id(selected.authored_asset)
            .and_then(AssetRecord::meta)
            .is_none_or(|meta| meta.importer() != SCENE_IMPORTER)
    {
        return Err(asset
            .locate(Diagnostic::error(
                scene_code::BAKED_PROVENANCE,
                "scene",
                format!(
                    "baked scene refers to missing or invalid authored scene {}",
                    selected.authored_asset
                ),
            ))
            .into());
    }
    Ok(selected)
}

fn scene_selection(asset: IndexedAsset<'_>) -> Result<SceneSelection, InspectError> {
    let delivery_product = AssetProductRef::primary(asset.id());
    let (authored_asset, provenance) = match asset.meta().importer() {
        SCENE_IMPORTER => (asset.id(), SceneProvenance::Authored),
        BAKED_SCENE_IMPORTER => {
            let invalid = |message| {
                asset.locate(Diagnostic::error(
                    scene_code::BAKED_PROVENANCE,
                    "scene",
                    message,
                ))
            };
            let authored = baked_scene_provenance(asset.meta(), asset.id()).map_err(invalid)?;
            (authored, SceneProvenance::Baked)
        }
        importer => {
            return Err(asset
                .locate(Diagnostic::error(
                    scene_code::WRONG_IMPORTER,
                    "scene",
                    format!("expected an authored or baked scene, found importer {importer:?}"),
                ))
                .into());
        }
    };
    Ok(SceneSelection {
        delivery_product,
        authored_asset,
        provenance,
    })
}
