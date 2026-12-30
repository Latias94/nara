use std::{io, path::Path};

use nara_core::vfs::{DirAssetSource, VfsPath};
use nara_ecs::{Resource, World};

use crate::plugin::{ensure_asset_plugin, publish_asset};
use crate::{
    AddAssetError, AssetPathError, AssetServer, AssetSourcePath, AssetStates, Assets, Handle,
};

use super::{ImageAsset, ImageColorSpace, ImageDecodeError, MAX_PNG_BYTES};

/// The directory for native `load_image` calls. The default is `assets` in the current directory.
#[derive(Debug, Resource)]
pub struct ImageSourceDirectory {
    source: DirAssetSource,
}

impl ImageSourceDirectory {
    pub fn new(directory: impl AsRef<Path>) -> io::Result<Self> {
        Ok(Self {
            source: DirAssetSource::new(directory)?,
        })
    }

    #[must_use]
    pub fn path(&self) -> &Path {
        self.source.root()
    }

    pub(crate) fn read_image(
        &self,
        path: &AssetSourcePath,
        color_space: ImageColorSpace,
    ) -> Result<ImageAsset, ImageLoadError> {
        let path = VfsPath::new(path.as_str())?;
        let bytes = nara_core::vfs::read_bounded(&mut self.source.open(&path)?, MAX_PNG_BYTES)
            .map_err(|error| {
                if error.kind() == io::ErrorKind::FileTooLarge {
                    ImageLoadError::Decode(ImageDecodeError::EncodedTooLarge {
                        limit: MAX_PNG_BYTES,
                    })
                } else {
                    ImageLoadError::Io(error)
                }
            })?;
        Ok(ImageAsset::from_encoded(&bytes, color_space)?)
    }
}

#[derive(Debug, thiserror::Error)]
pub enum ImageLoadError {
    #[error(transparent)]
    InvalidPath(#[from] AssetPathError),
    #[error("could not read image source: {0}")]
    Io(#[from] io::Error),
    #[error(transparent)]
    Decode(#[from] ImageDecodeError),
    #[error(transparent)]
    Asset(#[from] AddAssetError),
}

/// Loads an sRGB raster image synchronously and reuses the handle for repeated loads of the same
/// path.
///
/// `path` is relative to [`ImageSourceDirectory`]. Reads and failed decodes leave the current
/// image store unchanged. For embedded bytes use [`ImageAsset::from_encoded`] and
/// [`crate::add_asset`].
pub fn load_image(
    world: &mut World,
    path: impl AsRef<str>,
) -> Result<Handle<ImageAsset>, ImageLoadError> {
    ensure_asset_plugin(world)?;
    let path = AssetSourcePath::new(path.as_ref())?;
    let server = world.resource::<AssetServer>();
    if let Some(id) = server.id_for_path(&path) {
        server
            .validate_type_claim::<ImageAsset>(id)
            .map_err(AddAssetError::from)?;
        if let Some(handle) = server.get_handle::<ImageAsset>(id)
            && let Some(images) = world.get_resource::<Assets<ImageAsset>>()
            && world
                .resource::<AssetStates>()
                .state(id)
                .and_then(|state| state.published_value(Some(images.slot_revision(handle))))
                .is_some()
        {
            return Ok(handle);
        }
    }
    if !world.contains_resource::<ImageSourceDirectory>() {
        world.insert_resource(ImageSourceDirectory::new("assets")?);
    }
    let image = world
        .resource::<ImageSourceDirectory>()
        .read_image(&path, ImageColorSpace::Srgb)?;
    let handle = world
        .resource_mut::<AssetServer>()
        .reserve_source(path)
        .map_err(AddAssetError::from)?;
    publish_asset(world, handle, image).map_err(AddAssetError::from)?;
    Ok(handle)
}
