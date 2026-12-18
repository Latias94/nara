use std::sync::Arc;

use fret_base::CONTROL_TAGS;
use fret_core::{
    UiTree,
    text::{Blob, TextLayoutCache},
};
use fret_data::{
    DataStore, UiBlueprint,
    asset::{AssetProvider as _, AssetStatus},
    patch::{MountOptions, MountedBlueprint},
};
use fret_host::session::HostedSurface;
use fret_ui_assets::BuiltinAssetProvider;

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

const THEME_FRET: &str = include_str!("../ui/theme.fret");
const EDITOR_FRET: &str = include_str!("../ui/editor.fret");

// Compose the asset controls alongside the generated shortcut bindings. Fail explicitly if
// the shell template changes so a missing insertion never silently disables an action.
fn workbench_source() -> anyhow::Result<String> {
    let mut source = crate::app::editor_source(EDITOR_FRET);
    for (anchor, replacement) in [
        (
            "struct AssetTileItem {",
            "struct AssetTileItem {\n    dimensions: String",
        ),
        (
            "export component InspectorPane() {",
            concat!(
                include_str!("asset_controls.fret"),
                "\nexport component InspectorPane() {",
            ),
        ),
        (
            "inspector_empty ? \"Scene Overview\" : inspector_title",
            concat!(
                "flipbook_visible ? \"Flipbook\" : (import_visible ? \"Asset Details\" : ",
                "(inspector_empty ? \"Scene Overview\" : inspector_title))",
            ),
        ),
        (
            "if inspector_empty && project_open {",
            "if flipbook_visible { FlipbookDopeSheet() } else if import_visible { ImportSettings() } else if inspector_empty && project_open {",
        ),
        (
            "scroll_view(key: \"assets-scroll\"",
            "AssetActions()\n                scroll_view(key: \"assets-scroll\"",
        ),
        (
            "frame(w: 3dp, h: 88dp, hit: .none, bg: asset.kind",
            concat!(
                "if asset.dimensions != \"\" { ThumbnailTile(item: asset) }\n",
                "frame(w: 3dp, h: 88dp, hit: .none, bg: asset.kind",
            ),
        ),
    ] {
        anyhow::ensure!(
            source.matches(anchor).count() == 1,
            "Invalid UI anchor {anchor}"
        );
        source = source.replacen(anchor, replacement, 1);
    }
    Ok(source)
}

const INTER_FONT_URI: &str = "@fret_ui/app/fonts/InterVariable.ttf";
const MONO_FONT_URI: &str = "@fret_ui/app/fonts/JetBrainsMonoVariable.ttf";

/// Runs a workbench closure on a thread with an 8 MiB stack so debug builds of nested
/// Studio templates and dockspace layouts never overflow the default stack.
pub fn with_workbench_stack<R: Send + 'static>(
    work: impl FnOnce() -> R + Send + 'static,
) -> anyhow::Result<R> {
    std::thread::Builder::new()
        .name("nara-editor-workbench".into())
        .stack_size(8 * 1024 * 1024)
        .spawn(work)?
        .join()
        .map_err(|_| anyhow::anyhow!("Editor workbench thread panicked"))
}

/// Compiles the Nara Editor `.fret` package directly against embedded `@fret_ui/{studio,app,icons}`.
pub fn compile_editor_blueprint() -> anyhow::Result<UiBlueprint> {
    let mut provider = BuiltinAssetProvider::new();
    let mut files: Vec<(String, Vec<u8>)> = vec![
        ("nara-editor/fret.toml".into(), MANIFEST.as_bytes().to_vec()),
        (
            "nara-editor/src/theme.fret".into(),
            THEME_FRET.as_bytes().to_vec(),
        ),
        (
            "nara-editor/src/editor.fret".into(),
            workbench_source()?.into_bytes(),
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

    UiBlueprint::from_package_files_with_tags("nara-editor", files, CONTROL_TAGS)
        .map_err(|error| anyhow::anyhow!("Failed to compile Nara Editor Fret blueprints: {error}"))
}

/// Registers embedded Inter Variable and JetBrains Mono Variable fonts from `fret-ui-assets`.
pub fn register_editor_fonts(text: &mut TextLayoutCache) {
    let mut provider = BuiltinAssetProvider::new();
    for uri in [INTER_FONT_URI, MONO_FONT_URI] {
        if let AssetStatus::Ready { bytes, .. } = provider.fetch(uri) {
            text.register_font_blob(Blob::new(Arc::new(bytes.as_ref().to_vec())));
        }
    }
}

/// Creates a `TextLayoutCache` preloaded with embedded Studio fonts (plus system fonts when interactive).
pub fn editor_text_cache(interactive: bool) -> TextLayoutCache {
    let mut text = if interactive {
        TextLayoutCache::with_system_fonts()
    } else {
        TextLayoutCache::new()
    };
    register_editor_fonts(&mut text);
    text
}

/// Mounts one exported editor pane template onto a fresh `HostedSurface`.
pub fn mount_pane_surface(
    blueprint: UiBlueprint,
    template: &str,
    mut store: DataStore,
    text: &mut TextLayoutCache,
) -> anyhow::Result<(HostedSurface, MountedBlueprint)> {
    let mut tree = UiTree::new();
    let module = blueprint
        .compile(CONTROL_TAGS)
        .map_err(|error| anyhow::anyhow!("Failed to compile template '{template}': {error}"))?;
    let mut mount = module
        .mount(
            &mut tree,
            &mut store,
            template,
            MountOptions {
                track_changes: true,
                ..Default::default()
            },
        )
        .map_err(|error| anyhow::anyhow!("Failed to mount template '{template}': {error}"))?;
    let mut surface = HostedSurface::new(tree, store, Default::default(), mount.root());
    surface
        .controls
        .attach(&mut surface.tree, &mut surface.store, &mount)
        .map_err(|error| {
            anyhow::anyhow!("Failed to attach controls for template '{template}': {error}")
        })?;
    surface
        .flush_with_mount_deltas(text, [&mut mount], |_, _, _, _| {})
        .map_err(|error| anyhow::anyhow!("Failed initial flush for '{template}': {error}"))?;
    Ok((surface, mount))
}

/// Locates a node by its authored `key` inside a mounted surface.
pub fn find_key(surface: &HostedSurface, key: &str) -> anyhow::Result<fret_core::NodeId> {
    let mut stack = vec![surface.root];
    while let Some(node) = stack.pop() {
        if surface.tree.key(node) == Some(key) {
            return Ok(node);
        }
        stack.extend_from_slice(surface.tree.children(node));
    }
    anyhow::bail!("Editor blueprint is missing node key '{key}'")
}
