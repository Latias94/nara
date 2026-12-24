#![cfg(feature = "runtime")]

// Rebuild the binary fixtures with the `nara_ui` example `rebuild_fretb -- --write`.
mod document;
mod document_size;
mod overlay_component;
#[cfg(all(feature = "fret-authoring", any(unix, windows)))]
mod project_ui_reload;
#[cfg(all(
    feature = "ui-inspect",
    any(feature = "fret-source", feature = "fret-authoring")
))]
mod ui_inspect;
mod world_hud;
