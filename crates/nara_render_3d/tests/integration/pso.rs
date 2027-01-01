use nara_asset::model::MeshTopology;
use nara_pbr_shader::{
    PSO_MANIFEST_COOKED, PsoAlphaMode, PsoManifest, PsoManifestEntry, PsoPassMask,
};
use nara_render_3d::MaterialLayoutTier;
use std::{
    fs,
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
};
include!("../common/pso.rs");

#[test]
fn cook_state_requires_a_lock_before_reading_an_archive_but_exports_do_not() {
    let temp = TestTempDir::new("pso-delivery");
    let state = nara_core::ProjectWorkspaceLayout::new(temp.path()).cook_dir();
    fs::create_dir_all(&state).unwrap();
    let manifest = PsoManifest::new([stock()]).unwrap();
    let cooked = manifest.encode_cooked();
    let pack = nara_asset::cooked::encode_npak(&[]).unwrap();
    for directory in [temp.path(), state.as_path()] {
        fs::write(directory.join("game.npak"), &pack).unwrap();
        fs::write(directory.join(PSO_MANIFEST_COOKED), &cooked).unwrap();
    }
    let read = |directory: &Path| {
        nara_scene::cooked::boot::open_scene_archive_with(
            &directory.join("game.npak"),
            nara_render_3d::read_pso_manifest,
        )
    };
    assert_eq!(read(temp.path()).unwrap().1, Some(manifest.clone()));
    assert!(matches!(read(&state), Err(error) if error.kind() == std::io::ErrorKind::NotFound));
    fs::write(state.join("cook.lock"), []).unwrap();
    assert_eq!(read(&state).unwrap().1, Some(manifest));
}
