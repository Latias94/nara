//! Embedded Fret application components, themes, and their shared icons.

use std::sync::LazyLock;

use fret_data::asset::PackageRoots;

macro_rules! documents {
    ($(($package:literal, $directory:literal) => [$($path:literal),+ $(,)?]),+ $(,)?) => {
        &[
            $($(
                (
                    concat!($package, "/", $path),
                    include_bytes!(concat!("../assets/fret-ui-app/", $directory, $path)),
                ),
            )+)+
        ]
    };
}

const DOCUMENTS: &[(&str, &[u8])] = documents! {
    ("@fret-ui/app", "") => [
        "components/accordion.fret",
        "components/alert.fret",
        "components/avatar.fret",
        "components/badge.fret",
        "components/breadcrumb.fret",
        "components/button.fret",
        "components/button_group.fret",
        "components/card.fret",
        "components/carousel.fret",
        "components/checkbox.fret",
        "components/checkbox_group.fret",
        "components/combobox.fret",
        "components/command_palette.fret",
        "components/confirm_dialog.fret",
        "components/dialog.fret",
        "components/edge_overlays.fret",
        "components/empty_state.fret",
        "components/field.fret",
        "components/fieldset.fret",
        "components/file_dropzone.fret",
        "components/form.fret",
        "components/kbd.fret",
        "components/menu.fret",
        "components/overlay_motion.fret",
        "components/pagination.fret",
        "components/password_input.fret",
        "components/popover.fret",
        "components/progress.fret",
        "components/radio_group.fret",
        "components/scroll_area.fret",
        "components/search_input.fret",
        "components/segmented_control.fret",
        "components/select.fret",
        "components/separator.fret",
        "components/skeleton.fret",
        "components/slider.fret",
        "components/stepper.fret",
        "components/switch.fret",
        "components/tabs.fret",
        "components/tag.fret",
        "components/text_area.fret",
        "components/toast.fret",
        "components/toggle.fret",
        "components/toolbar.fret",
        "components/tooltip.fret",
        "core.fret",
        "index.fret",
        "themes/comfortable.fret",
        "themes/dark.fret",
        "themes/high-contrast.fret",
        "themes/light.fret",
    ],
    ("@fret-ui/icons", "icons/") => ["index.fret"],
};

pub(crate) fn package_roots() -> &'static PackageRoots {
    static ROOTS: LazyLock<PackageRoots> = LazyLock::new(|| {
        let mut roots = PackageRoots::new();
        for package in ["@fret-ui/app", "@fret-ui/icons"] {
            roots.insert(package).expect("valid embedded package root");
        }
        roots
    });
    &ROOTS
}

/// Supplies the `@fret-ui/app/` and `@fret-ui/icons/` documents to a Fret asset provider.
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
    use fret_data::asset::{AssetBytes, AssetProvider, AssetStatus, LoadOutcome, load_blueprint};

    use super::*;

    struct AppKit;

    impl AssetProvider for AppKit {
        fn package_roots(&self) -> &PackageRoots {
            package_roots()
        }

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
        assert!(DOCUMENTS.windows(2).all(|pair| pair[0].0 < pair[1].0));
        for &(path, bytes) in DOCUMENTS {
            assert_eq!(document(path), Some(bytes));
            let uri = package_roots().resolve(path).unwrap();
            let outcome =
                load_blueprint(&mut AppKit, &uri).unwrap_or_else(|error| panic!("{path}: {error}"));
            assert!(
                matches!(outcome, LoadOutcome::Ready(_)),
                "{path}: pending imports"
            );
            #[cfg(any(feature = "runtime", feature = "fret-authoring"))]
            if let LoadOutcome::Ready(blueprint) = outcome {
                blueprint
                    .compile(fret_base::CONTROL_TAGS)
                    .unwrap_or_else(|error| panic!("{path}: {error}"));
            }
        }
    }
}
