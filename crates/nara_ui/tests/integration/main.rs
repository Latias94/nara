#![cfg(feature = "runtime")]

// Rebuild the binary fixtures with the `nara_ui` example `rebuild_fretb -- --write`.
mod document;
mod overlay_component;
#[cfg(all(feature = "fret-authoring", any(unix, windows)))]
mod project_ui_reload;
