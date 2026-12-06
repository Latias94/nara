//! Loading entry templates from a cooked in-memory Fret bundle.

use std::sync::Arc;

use fret_data::{
    BlueprintError, UiBlueprint,
    asset::{
        AssetBytes, AssetProvider, AssetStatus, InvalidAssetUri, LoadOutcome, PackageRoots,
        load_blueprint,
    },
};
use nara_asset::fret::FretDocumentAsset;

/// Resolves a cooked bundle with the same Fret importer used by the project pipeline.
pub fn load_fret_blueprint(asset: &FretDocumentAsset) -> Result<UiBlueprint, FretBundleParseError> {
    let uri = crate::kit::package_roots().resolve(asset.entry().as_str())?;
    match load_blueprint(&mut BundleProvider(asset), &uri)? {
        LoadOutcome::Ready(blueprint) => Ok(blueprint),
        LoadOutcome::Pending { .. } => Err(FretBundleParseError::Incomplete),
    }
}

struct BundleProvider<'a>(&'a FretDocumentAsset);

impl AssetProvider for BundleProvider<'_> {
    fn package_roots(&self) -> &PackageRoots {
        crate::kit::package_roots()
    }

    fn fetch(&mut self, uri: &str) -> AssetStatus {
        match self.0.document(uri) {
            Some(bytes) => AssetStatus::Ready {
                bytes: AssetBytes::Shared(Arc::clone(bytes)),
                rev: 1,
            },
            None => AssetStatus::NotFound,
        }
    }

    fn revision(&self, uri: &str) -> Option<u64> {
        self.0.document(uri).map(|_| 1)
    }
}

#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum FretBundleParseError {
    #[error(transparent)]
    Uri(#[from] InvalidAssetUri),
    #[error(transparent)]
    Blueprint(#[from] BlueprintError),
    #[error("cooked Fret bundle has an unresolved document")]
    Incomplete,
}
