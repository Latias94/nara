use crate::{LoadLimits, SpineAsset, SpineAssetError, SpinePageTextures};
use nara_asset::{
    AssetError, AssetLoadContext, AssetLoader, AssetProductRef, AssetSlot, CookedSpine2d,
    CookedSpineError, NpakEntryKind,
};

/// Loads NSPN and declares hard image links. The player resolves them in its own world.
#[derive(Debug, Default, Clone, Copy)]
pub struct SpineAssetLoader;

impl AssetLoader for SpineAssetLoader {
    type Asset = SpineAsset;
    type Error = SpineAssetLoaderError;

    fn cooked_kind(&self) -> Option<NpakEntryKind> {
        Some(NpakEntryKind::Spine2d)
    }

    fn load(
        &self,
        bytes: &[u8],
        context: &mut AssetLoadContext<'_>,
    ) -> Result<SpineAsset, Self::Error> {
        let cooked = CookedSpine2d::decode_cooked(bytes)?;
        for id in cooked.pages.iter().flat_map(|page| page.images()) {
            context.depend_on_product(AssetProductRef::primary(id), NpakEntryKind::Image)?;
        }
        Ok(SpineAsset::from_cooked(
            &cooked,
            LoadLimits::default(),
            |page| {
                let mut textures = SpinePageTextures::new(AssetProductRef::primary(page.texture));
                textures.normal = page.normal_map.map(AssetSlot::from);
                Some(textures)
            },
        )?)
    }
}

#[derive(Debug, thiserror::Error)]
pub enum SpineAssetLoaderError {
    #[error(transparent)]
    Cooked(#[from] CookedSpineError),
    #[error(transparent)]
    Asset(#[from] SpineAssetError),
    #[error(transparent)]
    Image(#[from] AssetError),
}
