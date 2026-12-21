#[cfg(feature = "runtime")]
use crate::NpakEntryKind;
pub use nara_asset_formats::convex_hull::*;
/// Loads a validated NCVX product for use by physics or application code.
#[derive(Clone, Copy, Debug, Default)]
pub struct ConvexHullSetLoader;

#[cfg(feature = "runtime")]
impl crate::AssetLoader for ConvexHullSetLoader {
    type Asset = ConvexHullSetAsset;
    type Error = ConvexHullError;

    fn cooked_kind(&self) -> Option<NpakEntryKind> {
        Some(convex_collision_kind())
    }

    fn load(
        &self,
        bytes: &[u8],
        _: &mut crate::AssetLoadContext<'_>,
    ) -> Result<Self::Asset, Self::Error> {
        ConvexHullSetAsset::from_cooked(bytes)
    }

    fn equivalent_on_reload(&self, previous: &Self::Asset, candidate: &Self::Asset) -> bool {
        previous == candidate
    }
}
