//! Package selection metadata travels alongside delivery reports, outside NPAK and NMAN.
use nara_asset::image::ImageFormat;
pub use nara_asset::image::{
    TextureCapabilities, TexturePackage, TexturePackageKind, select_compatible_package,
};
use std::path::Path;

pub(super) fn requirements(formats: impl Iterator<Item = ImageFormat>) -> TextureCapabilities {
    let mut required = TextureCapabilities::default();
    for family in formats.filter_map(ImageFormat::texture_family) {
        required.insert(family);
    }
    required
}

impl super::DeliveryReport {
    /// The entry point and enabled device features required by its actual image products.
    pub fn texture_package(&self) -> TexturePackage<&Path> {
        TexturePackage {
            required: self.required_textures,
            source: &self.archive,
            kind: self.archive_kind,
            archive_digest: self.archive_digest.clone(),
        }
    }
}

#[test]
fn requirements_union_all_compressed_families_and_ignore_uncompressed_images() {
    use ImageFormat::*;
    let required = requirements(
        [
            Rgba8,
            Rgba16Float,
            Bc4,
            Bc5,
            Astc8x8Unorm,
            Etc2Rgb8UnormSrgb,
        ]
        .into_iter(),
    );
    assert_eq!(
        required,
        TextureCapabilities {
            bc: true,
            astc: true,
            etc2: true
        }
    );
    assert_eq!(
        requirements([Rgba8, Rgba16Float].into_iter()),
        TextureCapabilities::default()
    );
}
