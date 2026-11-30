//! The built-in Fret application components and themes.

macro_rules! documents {
    ($($path:literal),+ $(,)?) => {
        &[$((concat!("@fret-ui/app/", $path), include_bytes!(concat!("../assets/fret-ui-app/", $path)))),+]
    };
}

const DOCUMENTS: &[(&str, &[u8])] = documents![
    "components/accordion.fret",
    "components/badge.fret",
    "components/button.fret",
    "components/card.fret",
    "components/checkbox.fret",
    "components/command_palette.fret",
    "components/data_grid.fret",
    "components/data_table.fret",
    "components/dialog.fret",
    "components/field.fret",
    "components/menu.fret",
    "components/popover.fret",
    "components/select.fret",
    "components/slider.fret",
    "components/switch.fret",
    "components/tabs.fret",
    "components/toast.fret",
    "components/tooltip.fret",
    "index.fret",
    "themes/dark.fret",
    "themes/high-contrast.fret",
    "themes/light.fret",
];

/// Supplies the application registry under `@fret-ui/app/` to a Fret asset provider.
pub fn document(uri: &str) -> Option<&'static [u8]> {
    let index = DOCUMENTS
        .binary_search_by_key(&uri, |(path, _)| *path)
        .ok()?;
    Some(DOCUMENTS[index].1)
}

#[cfg(all(feature = "fret-authoring", any(unix, windows)))]
pub(crate) fn fingerprint() -> blake3::Hash {
    let mut digest = blake3::Hasher::new();
    for &(path, bytes) in DOCUMENTS {
        digest.update(path.as_bytes());
        digest.update(b"\0");
        digest.update(blake3::hash(bytes).as_bytes());
    }
    digest.finalize()
}
