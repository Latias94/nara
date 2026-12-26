//! Admission of cooked Fret images before mounting a document.

#[cfg(any(feature = "fret-authoring", feature = "runtime"))]
use std::collections::BTreeMap;

use fret_data::runtime::{BundleError, FretBundle};
#[cfg(any(feature = "fret-authoring", feature = "runtime"))]
use nara_asset::NpakEntryKind;
use nara_asset::fret::FretDocumentAsset;

#[cfg(any(feature = "fret-authoring", feature = "runtime"))]
pub(crate) const KIT_ROOT: &str = "@fret_ui/app/";

#[cfg(any(feature = "fret-authoring", feature = "runtime"))]
pub(crate) fn is_kit_cue(name: &str) -> bool {
    name.starts_with("cues/")
}

// Match the Fret runtime's CueId normalization for both embedded and linked sounds.
#[cfg(any(feature = "fret-authoring", feature = "runtime"))]
pub(crate) fn cue_name(path: &str) -> &str {
    let path = path.strip_prefix("assets/").unwrap_or(path);
    path.rsplit_once('.').map_or(path, |(stem, _)| stem)
}

#[cfg(any(feature = "fret-authoring", feature = "runtime"))]
#[derive(Debug, thiserror::Error)]
#[error("Fret audio cue '{name}' is shared by '{first}' and '{second}'")]
pub(crate) struct AudioCueCollisionError {
    pub(crate) name: String,
    pub(crate) first: String,
    pub(crate) second: String,
}

#[cfg(any(feature = "fret-authoring", feature = "runtime"))]
pub(crate) fn validate_audio_cues(
    document: &FretDocumentAsset,
) -> Result<(), AudioCueCollisionError> {
    let embedded = document.embedded().filter_map(|(path, _)| {
        let name = path.as_str().strip_prefix(KIT_ROOT)?;
        is_kit_cue(name).then_some((name, path.as_str()))
    });
    let linked = document.resources().filter_map(|(path, link)| {
        (link.kind == NpakEntryKind::Audio).then_some((path.as_str(), path.as_str()))
    });
    let mut cues = BTreeMap::new();
    for (name, path) in embedded.chain(linked) {
        let name = cue_name(name);
        if let Some(first) = cues.insert(name, path) {
            return Err(AudioCueCollisionError {
                name: name.to_owned(),
                first: first.to_owned(),
                second: path.to_owned(),
            });
        }
    }
    Ok(())
}

/// Verifies the Fret v1 image carried by a cooked Nara UI document.
pub fn load_fret_bundle(asset: &FretDocumentAsset) -> Result<FretBundle, BundleError> {
    FretBundle::from_fretb(asset.fretb(), &Default::default())
}
