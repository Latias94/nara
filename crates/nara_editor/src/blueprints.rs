use std::sync::Arc;

use fret_base::CONTROL_TAGS;
use fret_core::{
    UiTree,
    text::{Blob, TextLayoutCache},
};
use fret_data::{
    DataStore,
    asset::{AssetProvider as _, AssetStatus},
    patch::{CompiledModule, MountOptions},
    runtime::MountedBundle,
};
use fret_host::session::HostedSurface;
use fret_ui_assets::BuiltinAssetProvider;

pub use crate::package::compile_editor_blueprint;

mod bindings {
    include!(concat!(env!("OUT_DIR"), "/editor_bindings.rs"));
}

/// Load the verified editor package once per workbench and share it across panes.
pub fn load_editor_module() -> anyhow::Result<Arc<CompiledModule>> {
    let bytes = include_bytes!(concat!(env!("OUT_DIR"), "/editor.fretb"));
    let bundle = fret_data::runtime::FretBundle::from_fretb(bytes, &Default::default())?;
    use fret_data::patch::{BundleHostBindings, CompiledBundleOptions};
    let options = CompiledBundleOptions {
        bindings: BundleHostBindings {
            externs: bindings::EXTERNS.iter().copied().map(Into::into).collect(),
            actions: bindings::ACTIONS.iter().copied().map(Into::into).collect(),
            token_schemas: bindings::SCHEMAS.iter().copied().map(Into::into).collect(),
            record_fields: bindings::RECORDS
                .iter()
                .map(|&(id, names)| (id, names.iter().copied().map(String::from).collect()))
                .collect(),
            ..Default::default()
        },
        internal_row_entries: bindings::INTERNAL.iter().copied().map(Into::into).collect(),
        ..Default::default()
    };
    Ok(CompiledModule::from_verified_bundle_with_options(
        bundle,
        CONTROL_TAGS,
        options,
    )?)
}

const INTER_FONT_URI: &str = "@fret_ui/app/fonts/InterVariable.ttf";
const MONO_FONT_URI: &str = "@fret_ui/app/fonts/JetBrainsMonoVariable.ttf";

/// Nested Studio templates and multiple workbench lifetimes in one recovery
/// workflow need extra stack space in unoptimized builds.
pub fn with_workbench_stack<R: Send + 'static>(
    work: impl FnOnce() -> R + Send + 'static,
) -> anyhow::Result<R> {
    std::thread::Builder::new()
        .name("nara-editor-workbench".into())
        .stack_size(if cfg!(debug_assertions) { 16 } else { 8 } * 1024 * 1024)
        .spawn(work)?
        .join()
        .map_err(|_| anyhow::anyhow!("Editor workbench thread panicked"))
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
    module: &Arc<CompiledModule>,
    template: &str,
    mut store: DataStore,
    text: &mut TextLayoutCache,
) -> anyhow::Result<(HostedSurface, MountedBundle)> {
    crate::icons::publish(&mut store)?;
    let mut tree = UiTree::new();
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

#[test]
fn editor_package_has_no_static_diagnostics() {
    with_workbench_stack(|| {
        let module = compile_editor_blueprint()
            .unwrap()
            .compile(CONTROL_TAGS)
            .unwrap();
        assert_eq!(
            module.entry_template_names(),
            load_editor_module().unwrap().entry_template_names()
        );
        let report = module.analyze();
        assert!(report.analysis_available);
        assert!(report.errors.is_empty(), "{:#?}", report.errors);
        for warning in &report.warnings {
            eprintln!("{warning}");
        }
        assert!(report.warnings.is_empty());
    })
    .unwrap();
}

/// Extension bundles export one entry, or a named ExtensionPane among several entries.
pub(crate) fn mount_panel_bundle(
    bytes: &[u8],
    store: DataStore,
    text: &mut TextLayoutCache,
) -> anyhow::Result<(HostedSurface, MountedBundle)> {
    let bundle = fret_data::runtime::FretBundle::from_fretb(bytes, &Default::default())?;
    let module = fret_data::patch::CompiledModule::from_verified_bundle(bundle, CONTROL_TAGS)?;
    let names = module.entry_template_names();
    let template = match names.as_slice() {
        [only] => *only,
        _ => "ExtensionPane",
    };
    mount_pane_surface(&module, template, store, text)
}

#[test]
fn precompiled_editor_exports_the_source_templates() {
    let module = load_editor_module().unwrap();
    assert_eq!(module.entry_template_names(), bindings::ENTRIES);
}
