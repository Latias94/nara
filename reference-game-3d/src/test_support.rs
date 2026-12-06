use nara::{
    asset::{
        AssetSourcePath, NpakEntryKind, RuntimeAssetSource,
        cooked::{NpakCompression, NpakInput, encode_npak},
        fret::FretDocumentAsset,
    },
    reflect::ComponentSchemaCatalog,
    scene::{authoring::SceneDocument, cook::cook_scene},
};

use crate::{GameResult, presentation::hud::VAULT_UI, simulation};

pub(crate) fn cooked_room() -> GameResult<RuntimeAssetSource> {
    Ok(RuntimeAssetSource::from_npak_bytes(cooked_room_archive()?)?)
}

pub(crate) fn cooked_room_archive() -> GameResult<Vec<u8>> {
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
    Ok(encode_npak(&[
        NpakInput::new(
            id,
            NpakEntryKind::Scene,
            &cooked.bytes,
            NpakCompression::None,
        ),
        NpakInput::new(
            ui_id,
            NpakEntryKind::FretBundle,
            &ui.encode_cooked()?,
            NpakCompression::None,
        ),
    ])?)
}
