use std::{collections::VecDeque, sync::Arc};

use nara_asset::{
    image::{ImageAsset, ImageExtent, ImageFormat, MAX_PNG_BYTES},
    source::content_digest,
};
use nara_core::fs::FileEntry;

use super::*;

#[derive(Debug)]
pub struct AssetThumbnail {
    pub source: ImageExtent,
    pub extent: ImageExtent,
    pub rgba: Vec<u8>,
}

struct Entry {
    path: String,
    version: FileEntry,
    digest: [u8; 32],
    thumbnail: Arc<AssetThumbnail>,
}

pub struct AssetThumbnailCache {
    entries: VecDeque<Entry>,
    capacity: usize,
    extent: u32,
}

impl Default for AssetThumbnailCache {
    fn default() -> Self {
        Self::new(128, 64)
    }
}

impl AssetThumbnailCache {
    pub fn new(max_entries: usize, thumb_extent: u32) -> Self {
        Self {
            entries: VecDeque::new(),
            capacity: max_entries,
            extent: thumb_extent.clamp(1, 512),
        }
    }

    /// The host supplies its enabled source codec. Hash even same-size, same-time edits.
    pub fn get_or_decode(
        &mut self,
        project: &Path,
        path: &str,
        decode: impl FnOnce(&[u8]) -> io::Result<ImageAsset>,
    ) -> Result<Arc<AssetThumbnail>, AssetFileError> {
        let (folder, name) = split(path)?;
        let root = root(project)?;
        let parent = parent(&root, folder)?;
        let directory = parent.as_ref().unwrap_or(&root);
        let file = directory.open_file(name)?;
        let metadata = file.metadata()?;
        let version = FileEntry {
            bytes: metadata.len(),
            modified: metadata.modified()?,
        };
        if version.bytes > MAX_PNG_BYTES as u64 {
            return Err(io::Error::from(io::ErrorKind::FileTooLarge).into());
        }
        let bytes = read_stream_bounded(file, MAX_PNG_BYTES)?;
        let digest = content_digest(&bytes);
        if let Some(index) = self.entries.iter().position(|entry| entry.path == path)
            && let Some(entry) = self.entries.remove(index)
            && entry.version == version
            && entry.digest == digest
        {
            let thumbnail = Arc::clone(&entry.thumbnail);
            self.entries.push_back(entry);
            return Ok(thumbnail);
        }
        let image = decode(&bytes)?;
        if image.format() != ImageFormat::Rgba8 {
            return Err(io::Error::from(io::ErrorKind::InvalidData).into());
        }
        let source = image.extent();
        if source.width == 0 || source.height == 0 {
            return Err(io::Error::from(io::ErrorKind::InvalidData).into());
        }
        let longest = source.width.max(source.height);
        let scaled = |size: u32| {
            let numerator = u64::from(size) * u64::from(self.extent.min(longest));
            ((numerator + u64::from(longest / 2)) / u64::from(longest)).max(1) as u32
        };
        let extent = ImageExtent::new(scaled(source.width), scaled(source.height));
        let mut rgba = Vec::with_capacity(extent.pixel_count() as usize * 4);
        let center = |index: u32, input: u32, output: u32| {
            (u64::from(2 * index + 1) * u64::from(input) / u64::from(2 * output)) as usize
        };
        for y in 0..extent.height {
            let row = center(y, source.height, extent.height);
            for x in 0..extent.width {
                let column = center(x, source.width, extent.width);
                let offset = (row * source.width as usize + column) * 4;
                rgba.extend_from_slice(&image.pixels()[offset..offset + 4]);
            }
        }
        let thumbnail = Arc::new(AssetThumbnail {
            source,
            extent,
            rgba,
        });
        if self.capacity > 0 {
            if self.entries.len() == self.capacity {
                self.entries.pop_front();
            }
            self.entries.push_back(Entry {
                path: path.into(),
                version,
                digest,
                thumbnail: Arc::clone(&thumbnail),
            });
        }
        Ok(thumbnail)
    }
}
