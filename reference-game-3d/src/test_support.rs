use nara::{
    asset::{
        AssetSourcePath, NpakEntryKind, RuntimeAssetMode, RuntimeAssetSource,
        fret::FretDocumentAsset,
        source::{MemoryAssetSource, asset_id_path},
    },
    reflect::ComponentSchemaCatalog,
    scene::{authoring::SceneDocument, cook::cook_scene},
};

use crate::{GameResult, presentation::hud::VAULT_UI, simulation};

pub(crate) fn cooked_room() -> GameResult<RuntimeAssetSource> {
    let room = SceneDocument::parse(include_str!("../assets/vault-lighting.scene.ron"))?;
    let prefab = SceneDocument::parse(include_str!("../assets/work-light.prefab.ron"))?;
    let cooked = cook_scene(&room, &ComponentSchemaCatalog::default(), |id| {
        if id.as_uuid() == prefab.id.as_uuid() {
            Ok(prefab.clone())
        } else {
            Err("the fixture is missing a referenced prefab")
        }
    })?;
    let id = simulation::VAULT_SCENE.parse()?;
    let mut files = MemoryAssetSource::new();
    files.insert(&asset_id_path(id), cooked.bytes)?;
    let entry = AssetSourcePath::new("vault.fret")?;
    let ui = FretDocumentAsset::new(
        entry.clone(),
        [(
            entry,
            include_bytes!("../assets/vault.fret").as_slice().into(),
        )]
        .into(),
        Default::default(),
    )?;
    let ui_id = VAULT_UI.parse()?;
    files.insert(&asset_id_path(ui_id), ui.encode_cooked()?)?;
    Ok(RuntimeAssetSource::from_memory_with_kinds(
        RuntimeAssetMode::Cooked,
        files,
        [
            (id, NpakEntryKind::Scene),
            (ui_id, NpakEntryKind::FretBundle),
        ],
    ))
}
