use fret_data::{BlueprintError, UiBlueprint};

pub fn blueprint(source: &str, assets: &[(&str, &[u8])]) -> Result<UiBlueprint, BlueprintError> {
    const MANIFEST: &str =
        "[package]\nname = 'fixture'\nversion = '1.0.0'\nrole = 'app'\nentry = 'main.fret'\n";
    UiBlueprint::from_package_files(
        "",
        [
            ("fret.toml", MANIFEST.as_bytes()),
            ("main.fret", source.as_bytes()),
        ]
        .into_iter()
        .chain(assets.iter().copied())
        .map(|(path, bytes)| (path.to_owned(), bytes.to_vec())),
    )
}
