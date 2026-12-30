pub use nara_asset_formats::font::*;

#[path = "font_atlas.rs"]
mod atlas;
pub use atlas::build_font_atlas_2d;

#[cfg(feature = "runtime")]
pub use loader::FontFaceLoader;

#[cfg(feature = "runtime")]
mod loader {
    use nara_asset::{AssetLoadContext, AssetLoader, NpakEntryKind};

    use super::{FontFace, FontFaceError};

    /// Loads the first face of a game font through an asset source.
    #[derive(Clone, Copy, Debug, Default)]
    pub struct FontFaceLoader;

    impl AssetLoader for FontFaceLoader {
        type Asset = FontFace;
        type Error = FontFaceError;

        fn cooked_kind(&self) -> Option<NpakEntryKind> {
            Some(NpakEntryKind::Font)
        }

        fn load(
            &self,
            bytes: &[u8],
            _: &mut AssetLoadContext<'_>,
        ) -> Result<FontFace, FontFaceError> {
            FontFace::from_slice(bytes, 0)
        }
    }
}
