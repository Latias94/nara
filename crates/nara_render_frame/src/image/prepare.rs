use std::{
    collections::BTreeMap,
    fmt::{self, Debug, Formatter},
};

use crate::{
    RenderResourceContentHash, RenderResourceKey, RenderResourceKind, RenderResourceSnapshot,
};
use nara_asset_core::{AssetSlotRevision, AssetStateTable, AssetVersion, Assets, Handle};

use crate::image::{ImageAsset, ImageColorSpace, ImageContentHash, ImageExtent, ImageFormat};

#[cfg(all(feature = "image-runtime", feature = "render-prepare"))]
pub(crate) mod runtime;

#[derive(Clone, PartialEq, Eq)]
pub struct PreparedImageResource(ImageAsset);

impl PreparedImageResource {
    #[must_use]
    pub fn from_image(image: &ImageAsset) -> Self {
        Self(image.clone())
    }

    #[must_use]
    pub const fn extent(&self) -> ImageExtent {
        self.0.extent()
    }

    #[must_use]
    pub const fn format(&self) -> ImageFormat {
        self.0.format()
    }

    #[must_use]
    pub const fn color_space(&self) -> ImageColorSpace {
        self.0.color_space()
    }

    #[must_use]
    pub const fn flags(&self) -> crate::image::ImageFlags {
        self.0.flags()
    }

    #[must_use]
    pub const fn mip_level_count(&self) -> u32 {
        self.0.mip_level_count()
    }

    #[must_use]
    pub const fn content_hash(&self) -> ImageContentHash {
        self.0.content_hash()
    }

    #[must_use]
    pub fn is_streamable(&self) -> bool {
        self.0.is_streamable()
    }

    #[must_use]
    pub fn tail_base_mip(&self) -> u32 {
        self.0.tail_base_mip()
    }

    #[must_use]
    pub fn streamable(&self) -> Option<&crate::image::StreamableImageDescriptor> {
        self.0.streamable()
    }

    #[must_use]
    pub fn pixel_len(&self) -> usize {
        self.pixels().len()
    }

    #[must_use]
    pub fn pixels(&self) -> &[u8] {
        self.0.pixels()
    }

    #[must_use]
    pub fn image(&self) -> &ImageAsset {
        &self.0
    }
}

impl Debug for PreparedImageResource {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("PreparedImageResource")
            .field("extent", &self.extent())
            .field("format", &self.format())
            .field("color_space", &self.color_space())
            .field("content_hash", &self.content_hash())
            .field("pixel_len", &self.pixel_len())
            .finish()
    }
}

/// Exact immutable prepared image value retained by a render packet.
///
/// Identity and pixels cannot be assembled independently:
///
/// ```compile_fail
/// use nara_render_frame::image::{PreparedImageResource, PreparedImageSnapshot};
/// use nara_render_frame::RenderResourceSnapshot;
/// fn pair(identity: RenderResourceSnapshot, pixels: PreparedImageResource) -> PreparedImageSnapshot {
///     PreparedImageSnapshot::new(identity, pixels)
/// }
/// ```
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreparedImageSnapshot {
    identity: RenderResourceSnapshot,
    resource: PreparedImageResource,
}

impl PreparedImageSnapshot {
    /// Captures a resident image, respecting any tracked load state.
    ///
    /// A managed catalog is not required. The returned value retains the exact stored pixels;
    /// later slot replacement cannot change an already captured render packet.
    #[must_use]
    pub fn capture<E>(
        handle: Handle<ImageAsset>,
        images: &Assets<ImageAsset>,
        states: &AssetStateTable<E>,
    ) -> Option<Self> {
        let image = images.get(handle)?;
        Some(Self::from_image(
            handle,
            resident_image_version(states, images, handle)?,
            images.slot_revision(handle),
            image,
        ))
    }

    pub(super) fn from_image(
        handle: Handle<ImageAsset>,
        version: AssetVersion,
        slot: AssetSlotRevision,
        image: &ImageAsset,
    ) -> Self {
        Self {
            identity: RenderResourceSnapshot::new(
                image_resource_key(handle),
                version,
                slot,
                image_content_hash(image),
            ),
            resource: PreparedImageResource::from_image(image),
        }
    }

    #[must_use]
    pub const fn identity(&self) -> &RenderResourceSnapshot {
        &self.identity
    }

    #[must_use]
    pub const fn resource(&self) -> &PreparedImageResource {
        &self.resource
    }
}

fn resident_image_version_by_id<E>(
    states: &AssetStateTable<E>,
    images: &Assets<ImageAsset>,
    id: nara_asset_core::AssetHandleId,
) -> Option<AssetVersion> {
    let revision = images.slot_revision_by_id(id)?;
    match states.state(id) {
        Some(state) => state.published_value_for::<ImageAsset>(Some(revision)),
        None => Some(AssetVersion::ZERO),
    }
}

fn resident_image_version<E>(
    states: &AssetStateTable<E>,
    images: &Assets<ImageAsset>,
    handle: Handle<ImageAsset>,
) -> Option<AssetVersion> {
    resident_image_version_by_id(states, images, handle.id())
}

/// Image-owned prepared values. Each entry retains its identity and pixels together.
///
/// The collection is a cache of captures, not authority over current asset publication.
#[derive(Debug, Default)]
#[cfg_attr(feature = "image-runtime", derive(nara_ecs::Resource))]
pub struct PreparedImages {
    images: BTreeMap<RenderResourceKey, PreparedImageSnapshot>,
}

impl PreparedImages {
    pub fn insert(&mut self, snapshot: PreparedImageSnapshot) -> Option<PreparedImageSnapshot> {
        self.images.insert(snapshot.identity().key(), snapshot)
    }

    #[must_use]
    pub fn get(&self, key: RenderResourceKey) -> Option<&PreparedImageSnapshot> {
        self.images.get(&key)
    }

    pub fn keys(&self) -> impl Iterator<Item = RenderResourceKey> + '_ {
        self.images.keys().copied()
    }

    pub fn remove(&mut self, key: RenderResourceKey) -> Option<PreparedImageSnapshot> {
        self.images.remove(&key)
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.images.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.images.is_empty()
    }
}

#[must_use]
pub fn image_resource_key(handle: Handle<ImageAsset>) -> RenderResourceKey {
    RenderResourceKey::for_asset(handle, RenderResourceKind::IMAGE_2D)
}

#[must_use]
pub fn image_content_hash(image: &ImageAsset) -> RenderResourceContentHash {
    RenderResourceContentHash::from_digest(image.content_hash().as_bytes())
}

#[cfg(test)]
#[path = "../../tests/unit/image/prepare.rs"]
mod tests;
