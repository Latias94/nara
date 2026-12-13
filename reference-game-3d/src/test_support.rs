use std::path::Path;

use nara::{
    asset::{
        NpakEntryKind, RuntimeAssetSource,
        cooked::{NpakCompression, NpakInput, encode_npak},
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
    let ui_id = VAULT_UI.parse()?;
    let source = RuntimeAssetSource::from_project_dir_with_importers(
        Path::new(env!("CARGO_MANIFEST_DIR")),
        "assets",
        nara_cook::delivery::default_importers()?,
        "test",
    )?;
    let ui = source
        .backend()
        .read_asset(ui_id, Some(NpakEntryKind::FretBundle))?;
    Ok(encode_npak(&[
        NpakInput::new(
            id,
            NpakEntryKind::Scene,
            &cooked.bytes,
            NpakCompression::None,
        ),
        NpakInput::new(ui_id, NpakEntryKind::FretBundle, &ui, NpakCompression::None),
    ])?)
}
