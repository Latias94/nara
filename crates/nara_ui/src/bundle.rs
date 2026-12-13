//! Admission of cooked Fret images before mounting a document.

use fret_data::runtime::{BundleError, FretBundle};
use nara_asset::fret::FretDocumentAsset;

/// Verifies the Fret v1 image carried by a cooked Nara UI document.
pub fn load_fret_bundle(asset: &FretDocumentAsset) -> Result<FretBundle, BundleError> {
    FretBundle::from_fretb(asset.fretb(), &Default::default())
}
