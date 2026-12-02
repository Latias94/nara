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

#[cfg(test)]
mod tests {
    use fret_data::asset::{
        AssetBytes, AssetProvider, AssetStatus, AssetUri, LoadOutcome, load_blueprint,
    };

    use super::*;

    struct AppKit;

    impl AssetProvider for AppKit {
        fn fetch(&mut self, uri: &str) -> AssetStatus {
            match document(uri) {
                Some(bytes) => AssetStatus::Ready {
                    bytes: AssetBytes::Static(bytes),
                    rev: 1,
                },
                None => AssetStatus::NotFound,
            }
        }

        fn revision(&self, uri: &str) -> Option<u64> {
            document(uri).map(|_| 1)
        }
    }

    #[test]
    fn every_app_document_loads_with_its_imports() {
        assert_eq!(DOCUMENTS.len(), 22);
        for &(path, bytes) in DOCUMENTS {
            assert_eq!(document(path), Some(bytes));
            let uri = AssetUri::new(path).unwrap();
            let LoadOutcome::Ready(blueprint) =
                load_blueprint(&mut AppKit, &uri).unwrap_or_else(|error| panic!("{path}: {error}"))
            else {
                panic!("{path}: unresolved imports");
            };
            blueprint
                .extract_manifest()
                .unwrap_or_else(|error| panic!("{path}: {error}"));
            #[cfg(feature = "runtime")]
            blueprint
                .compile(fret_widgets::WIDGET_TAGS)
                .unwrap_or_else(|error| panic!("{path}: {error}"));
        }
    }
}
