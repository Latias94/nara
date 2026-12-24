//! Shared by the build script and source diagnostics.
use fret_base::CONTROL_TAGS;
use fret_data::{
    UiBlueprint,
    asset::{AssetProvider as _, AssetStatus},
};
use fret_ui_assets::BuiltinAssetProvider;

#[path = "app/actions.rs"]
pub(crate) mod actions;
use actions::*;

const MANIFEST: &str = r#"[package]
name = "nara_editor_ui"
version = "0.1.0"
role = "app"
entry = "src/editor.fret"

[dependencies]
"@fret_ui/studio" = { path = "../registries/fret-ui-studio" }
"@fret_ui/app" = { path = "../registries/fret-ui-app" }
"@fret_ui/icons" = { path = "../registries/fret-ui-icons" }
"#;

// Keep Cargo's inputs and the ordered source fragments in lockstep.
macro_rules! editor_files {
    ($theme:literal, $graph:literal, $($part:literal),+ $(,)?) => {
        #[allow(dead_code)] // Only build.rs uses the dependency list.
        pub const FILES: &[&str] = &[$theme, $graph, $($part),+];
        const THEME_FRET: &str = include_str!(concat!("../", $theme));
        const ANIMATION_GRAPH: &str = include_str!(concat!("../", $graph));
        const EDITOR_FRET: &str = concat!($(include_str!(concat!("../", $part))),+);
    };
}

editor_files!(
    "ui/theme.fret",
    "src/app/animation_graph.fret",
    "ui/editor.fret",
    "ui/bindings.fret",
    "ui/skins.fret",
    "ui/viewport_tools.fret",
    "ui/chrome.fret",
    "ui/viewport.fret",
    "ui/overlays.fret",
    "ui/hierarchy.fret",
    "ui/inspector_controls.fret",
    "ui/asset_controls.fret",
    "ui/timeline.fret",
    "ui/inspector.fret",
    "ui/assets.fret",
    "ui/console.fret",
    "ui/animation.fret",
);

fn editor_source(source: &str) -> String {
    let mut bindings = String::new();
    for action in ACTIONS.iter().filter(|a| !a.trigger.is_empty()) {
        for key in action.shortcuts {
            let trigger = action.trigger;
            let options = if matches!(action.id, CMD_PALETTE | CMD_SAVE | CMD_SAVE_ALL) {
                ", allow_in_text_input: true"
            } else {
                ""
            };
            bindings.push_str(&format!("    @shortcut(\"{key}\", {trigger}{options})\n"));
        }
    }
    let declarations = concat!(
        "action editor_copy() = \"nara.editor.copy\"\n",
        "action editor_paste() = \"nara.editor.paste\"\n",
        "keymap {",
    );
    source
        .replacen(
            "export component AnimationPane()",
            &format!("{ANIMATION_GRAPH}\nexport component AnimationPane()"),
            1,
        )
        .replacen(
            "if !timeline_ready {",
            "if anim_visible { AnimationGraphPreview() } else if !timeline_ready {",
            1,
        )
        .replace(
            "Select a property animation or flipbook in Assets",
            "Select an animation graph, property animation or flipbook in Assets",
        )
        .replacen("keymap {", declarations, 1)
        .replace("    // Editor command shortcuts", &bindings)
}

/// Compiles the Nara Editor `.fret` package directly against embedded `@fret_ui/{studio,app,icons}`.
pub fn compile_editor_blueprint() -> anyhow::Result<UiBlueprint> {
    compile_package(|_| Ok(()))
}

pub(crate) fn compile_package(
    prepare: impl FnOnce(&mut [(String, Vec<u8>)]) -> anyhow::Result<()>,
) -> anyhow::Result<UiBlueprint> {
    let mut provider = BuiltinAssetProvider::new();
    let mut files: Vec<(String, Vec<u8>)> = vec![
        ("nara-editor/fret.toml".into(), MANIFEST.as_bytes().to_vec()),
        (
            "nara-editor/src/theme.fret".into(),
            THEME_FRET.as_bytes().to_vec(),
        ),
        (
            "nara-editor/src/editor.fret".into(),
            editor_source(EDITOR_FRET).into_bytes(),
        ),
    ];

    for package in &provider.manifest().packages {
        let Some(directory) = (match package.package_id.as_str() {
            "@fret_ui/studio" => Some("registries/fret-ui-studio"),
            "@fret_ui/app" => Some("registries/fret-ui-app"),
            "@fret_ui/icons" => Some("registries/fret-ui-icons"),
            _ => None,
        }) else {
            continue;
        };
        let prefix = format!("{}/", package.package_id);
        for entry in &package.assets {
            let Some(relative) = entry.uri.strip_prefix(&prefix) else {
                continue;
            };
            if let AssetStatus::Ready { bytes, .. } = provider.fetch(&entry.uri) {
                files.push((format!("{directory}/{relative}"), bytes.as_ref().to_vec()));
            }
        }
    }

    prepare(&mut files)?;
    UiBlueprint::from_package_files_with_tags("nara-editor", files, CONTROL_TAGS)
        .map_err(|error| anyhow::anyhow!("Failed to compile Nara Editor Fret blueprints: {error}"))
}
