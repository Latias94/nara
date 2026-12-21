#[cfg(feature = "runtime")]
use crate::{AssetLoadContext, AssetLoader, NpakEntryKind};
#[cfg(all(feature = "heightfield-import", any(unix, windows)))]
pub use nara_asset_authoring::heightfield::register_heightfield_importer;
pub use nara_asset_formats::heightfield::*;
#[cfg(feature = "runtime")]
impl AssetLoader for Heightfield3dLoader {
    type Asset = Heightfield3dAsset;
    type Error = HeightfieldError;

    fn cooked_kind(&self) -> Option<NpakEntryKind> {
        Some(Self::kind())
    }

    fn load(&self, bytes: &[u8], _: &mut AssetLoadContext<'_>) -> Result<Self::Asset, Self::Error> {
        Heightfield3dAsset::from_cooked(bytes)
    }
}
