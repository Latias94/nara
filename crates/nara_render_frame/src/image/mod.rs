//! Image asset APIs and renderer-facing image snapshots.
//!
//! Image data and source loading are owned by [`nara_asset_formats::image`].
//! `render-prepare` adds captured resource values. Combining it with `image-runtime` enables
//! automatic preparation from published assets.

#[cfg(any(feature = "render-prepare", test))]
mod prepare;

#[cfg(feature = "image-runtime")]
pub use nara_asset::image::{
    IMAGE_PLUGIN_DECLARATION, IMAGE_PLUGIN_ID, ImageAssetLoader, ImageAssetLoaderError, ImagePlugin,
};
#[cfg(all(feature = "image-import", any(unix, windows)))]
pub use nara_asset::image::{ImageLoadError, ImageSourceDirectory, load_image};
#[cfg(feature = "image-import")]
pub use nara_asset_formats::image::ImageDecodeError;
pub use nara_asset_formats::image::{
    ImageAsset, ImageAssetCreateError, ImageColorSpace, ImageContentHash, ImageExtent, ImageFlags,
    ImageFormat, ImageMipLoadError, ImageMipProvider, ImagePixels, MipBasePlan,
    StreamableImageDescriptor, plan_mip_base,
};
#[cfg(all(feature = "image-runtime", feature = "render-prepare"))]
pub use prepare::runtime::{
    IMAGE_PREPARE_PLUGIN_DECLARATION, IMAGE_PREPARE_PLUGIN_ID, ImagePreparePlugin,
    ImagePrepareStats, prepare_images,
};
#[cfg(any(feature = "render-prepare", test))]
pub use prepare::{
    PreparedImageResource, PreparedImageSnapshot, PreparedImages, image_content_hash,
    image_resource_key,
};
