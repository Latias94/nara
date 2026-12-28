use std::{fs, io, path::Path};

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

pub(crate) fn copy_project() -> GameResult<tempfile::TempDir> {
    let temporary = tempfile::tempdir()?;
    let source = Path::new(env!("CARGO_MANIFEST_DIR"));
    fs::copy(source.join("nara.toml"), temporary.path().join("nara.toml"))?;
    copy_assets(&source.join("assets"), &temporary.path().join("assets"))?;
    Ok(temporary)
}

fn copy_assets(source: &Path, destination: &Path) -> io::Result<()> {
    fs::create_dir(destination)?;
    for entry in fs::read_dir(source)? {
        let entry = entry?;
        let target = destination.join(entry.file_name());
        let kind = entry.file_type()?;
        if kind.is_dir() {
            copy_assets(&entry.path(), &target)?;
        } else if kind.is_file() {
            fs::copy(entry.path(), target)?;
        }
    }
    Ok(())
}

#[test]
fn packaged_audio_graph_and_score() -> GameResult<()> {
    use nara::audio::AudioMixAsset;
    use nara_cook::{delivery::cook_project, process::ProjectTrust};
    let project = copy_project()?;
    let report = cook_project(project.path(), ProjectTrust::Untrusted, || false, |_| {})?;
    let source = RuntimeAssetSource::from_npak_bytes(fs::read(&report.archive)?)?;
    let bytes = source.backend().read_asset(
        crate::presentation::MIX.parse()?,
        Some(NpakEntryKind::AudioMix),
    )?;
    assert!(bytes.starts_with(b"NAMX"));
    let mix = AudioMixAsset::from_cooked(&bytes)?;
    assert_eq!(mix.source().version, 1);
    assert_eq!(mix.audio_references().len(), 3);
    crate::presentation::verify_audio(source)
}
