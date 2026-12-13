//! Loading an admitted Fret v1 source package from a cooked bundle.

use fret_data::{BlueprintError, UiBlueprint};
use nara_asset::fret::FretDocumentAsset;

pub(crate) const PROJECT_ROOT: &str = "project";
pub(crate) const MANIFEST_PATH: &str = "project/fret.toml";

pub(crate) fn is_document(path: &str) -> bool {
    path.rsplit_once('.')
        .is_some_and(|(_, ext)| ext.eq_ignore_ascii_case("fret"))
}

pub(crate) fn project_manifest(entry: &str, kit: bool) -> String {
    let entry = format!("src/{entry}");
    let mut manifest = format!(
        "[package]\nname = 'nara_ui'\nversion = '1.0.0'\nrole = 'app'\nentry = {entry:?}\n",
    );
    if kit {
        manifest.push_str("[dependencies]\n\"@fret_ui/app\" = { path = '../@fret_ui/app' }\n\"@fret_ui/icons\" = { path = '../@fret_ui/icons' }\n");
    }
    manifest
}

/// Compiles a cooked Fret package using the exact files admitted by the project importer.
pub fn load_fret_blueprint(asset: &FretDocumentAsset) -> Result<UiBlueprint, BlueprintError> {
    let files = asset.files().map(|(path, bytes)| {
        let path = path.as_str();
        let path = if path.starts_with("@fret_ui/") {
            path.to_owned()
        } else if is_document(path) {
            format!("{PROJECT_ROOT}/src/{path}")
        } else {
            format!("{PROJECT_ROOT}/{path}")
        };
        (path, bytes.to_vec())
    });
    let manifest = (
        MANIFEST_PATH.to_owned(),
        project_manifest(
            asset.entry().as_str(),
            asset
                .files()
                .any(|(path, _)| path.as_str().starts_with("@fret_ui/")),
        )
        .into_bytes(),
    );
    UiBlueprint::from_package_files(PROJECT_ROOT, files.chain([manifest]))
}
