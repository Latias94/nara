#![forbid(unsafe_code)]

use std::{collections::VecDeque, sync::Arc};

use nara_asset::{
    image::{ImageAsset, ImageExtent, ImageFormat, MAX_PNG_BYTES},
    source::content_digest,
};
use nara_core::fs::FileEntry;

use super::*;

mod model;
mod studio;

#[derive(Debug)]
pub struct AssetThumbnail {
    pub source: ImageExtent,
    pub extent: ImageExtent,
    pub rgba: Vec<u8>,
    pub caption: String,
}

#[derive(Clone, PartialEq, Eq)]
enum CacheKey {
    Image([u8; 32]),
    Preview(u64, Option<(String, FileEntry)>),
}

/// A preview with the source and dependency stamps observed during the read.
#[derive(Clone)]
pub struct AssetThumbnailEntry {
    path: String,
    version: FileEntry,
    key: CacheKey,
    thumbnail: Arc<AssetThumbnail>,
}

/// An owned snapshot for validating or producing a preview off the UI thread.
#[derive(Clone)]
pub struct AssetThumbnailRequest {
    path: String,
    extent: u32,
    previous: Option<AssetThumbnailEntry>,
}

pub struct AssetThumbnailCache {
    entries: VecDeque<AssetThumbnailEntry>,
    capacity: usize,
    extent: u32,
}

impl Default for AssetThumbnailCache {
    fn default() -> Self {
        Self::new(Self::DEFAULT_CAPACITY, 64)
    }
}

impl AssetThumbnailCache {
    pub const DEFAULT_CAPACITY: usize = 128;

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
        self.get_or_decode_in(&root(project)?, path, decode)
    }

    /// Use an already opened asset mount when browsing a project with custom paths.
    pub fn get_or_decode_in(
        &mut self,
        assets: &SafeDir,
        path: &str,
        decode: impl FnOnce(&[u8]) -> io::Result<ImageAsset>,
    ) -> Result<Arc<AssetThumbnail>, AssetFileError> {
        let entry = self.request(path).decode_in(assets, decode)?;
        Ok(self.store_computed(entry))
    }

    /// A revision includes external inputs such as the atlas or glTF companions.
    /// Oversized sources take the same cached fallback path as malformed sources.
    pub fn get_or_render(
        &mut self,
        assets: &SafeDir,
        path: &str,
        revision: u64,
        atlas_path: Option<&str>,
        render: impl FnOnce(&[u8], Option<&[u8]>) -> AssetThumbnail,
    ) -> Result<Arc<AssetThumbnail>, AssetFileError> {
        let entry = self
            .request(path)
            .render_in(assets, revision, atlas_path, render)?;
        Ok(self.store_computed(entry))
    }

    /// Look up the last preview without touching the filesystem. The request can
    /// subsequently validate that preview against the source on a worker thread.
    pub fn request(&mut self, path: &str) -> AssetThumbnailRequest {
        let previous = self
            .entries
            .iter()
            .position(|entry| entry.path == path)
            .and_then(|index| self.entries.remove(index));
        if let Some(entry) = &previous {
            self.entries.push_back(entry.clone());
        }
        AssetThumbnailRequest {
            path: path.into(),
            extent: self.extent,
            previous,
        }
    }

    /// Publish only after the caller has checked the project and view generation.
    pub fn store_computed(&mut self, entry: AssetThumbnailEntry) -> Arc<AssetThumbnail> {
        let image = Arc::clone(&entry.thumbnail);
        if self.capacity > 0 {
            self.invalidate(&entry.path);
            if self.entries.len() == self.capacity {
                self.entries.pop_front();
            }
            self.entries.push_back(entry);
        }
        image
    }

    pub fn invalidate(&mut self, path: &str) {
        self.entries.retain(|entry| entry.path != path);
    }

    pub fn entry_count(&self) -> usize {
        self.entries.len()
    }
}

impl AssetThumbnailRequest {
    #[must_use]
    pub fn path(&self) -> &str {
        &self.path
    }

    pub fn cached(&self) -> Option<&Arc<AssetThumbnail>> {
        self.previous.as_ref().map(|entry| &entry.thumbnail)
    }

    pub fn decode_in(
        mut self,
        assets: &SafeDir,
        decode: impl FnOnce(&[u8]) -> io::Result<ImageAsset>,
    ) -> Result<AssetThumbnailEntry, AssetFileError> {
        let (file, version) = open_source(assets, &self.path)?;
        if version.bytes > MAX_PNG_BYTES as u64 {
            return Err(io::Error::from(io::ErrorKind::FileTooLarge).into());
        }
        let bytes = read_stream_bounded(file, MAX_PNG_BYTES)?;
        let digest = content_digest(&bytes);
        let key = CacheKey::Image(digest);
        if let Some(hit) = self.hit(&version, &key) {
            return Ok(hit);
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
            caption: format!("{}×{}", source.width, source.height),
        });
        Ok(self.finish(version, key, thumbnail))
    }

    pub fn render_in(
        mut self,
        assets: &SafeDir,
        revision: u64,
        atlas_path: Option<&str>,
        render: impl FnOnce(&[u8], Option<&[u8]>) -> AssetThumbnail,
    ) -> Result<AssetThumbnailEntry, AssetFileError> {
        let (file, version) = open_source(assets, &self.path)?;
        let atlas = atlas_path.and_then(|path| {
            let (file, version) = open_source(assets, path).ok()?;
            (version.bytes <= MAX_PNG_BYTES as u64).then(|| (file, (path.to_owned(), version)))
        });
        let key = CacheKey::Preview(revision, atlas.as_ref().map(|(_, stamp)| stamp.clone()));
        if let Some(hit) = self.hit(&version, &key) {
            return Ok(hit);
        }
        let limit = match classify_authoring_filename(&self.path) {
            Some(nara_asset::SuffixClassification::Importer {
                importer: nara_asset::MODEL_IMPORTER,
                ..
            }) => 4 * 1024 * 1024,
            _ => 256 * 1024,
        };
        let bytes = if version.bytes <= limit as u64 {
            read_stream_bounded(file, limit)?
        } else {
            Vec::new()
        };
        let png = atlas.and_then(|(file, _)| read_stream_bounded(file, MAX_PNG_BYTES).ok());
        let thumbnail = Arc::new(render(&bytes, png.as_deref()));
        Ok(self.finish(version, key, thumbnail))
    }

    fn hit(&mut self, version: &FileEntry, key: &CacheKey) -> Option<AssetThumbnailEntry> {
        self.previous
            .take()
            .filter(|entry| &entry.version == version && &entry.key == key)
    }

    fn finish(
        self,
        version: FileEntry,
        key: CacheKey,
        thumbnail: Arc<AssetThumbnail>,
    ) -> AssetThumbnailEntry {
        AssetThumbnailEntry {
            path: self.path,
            version,
            key,
            thumbnail,
        }
    }
}

fn open_source(root: &SafeDir, path: &str) -> Result<(std::fs::File, FileEntry), AssetFileError> {
    let (folder, name) = split(path)?;
    let parent = parent(root, folder)?;
    let directory = parent.as_ref().unwrap_or(root);
    let file = directory.open_file(name)?;
    let metadata = file.metadata()?;
    let version = FileEntry {
        bytes: metadata.len(),
        modified: metadata.modified()?,
    };
    Ok((file, version))
}

#[cfg(test)]
mod tests {
    use super::*;
    use nara_core::Vec3;

    #[test]
    fn deterministic_studio_cards_and_malformed_sources() {
        let cards = || {
            [
                AssetThumbnail::material(b"("),
                AssetThumbnail::animation(&[0xff]),
                AssetThumbnail::flipbook(b"(clips: [])", None),
                AssetThumbnail::model(&[[Vec3::ZERO; 3]], 1),
                AssetThumbnail::model(&[[Vec3::ZERO, Vec3::X, Vec3::Y]], 1),
            ]
        };
        for (a, b) in cards().into_iter().zip(cards()) {
            assert_eq!(a.extent, ImageExtent::new(64, 64));
            assert_eq!(a.rgba.len(), 64 * 64 * 4);
            assert_eq!(a.rgba, b.rgba);
            assert!(a.rgba.as_chunks::<4>().0.iter().all(|p| p[3] == 255));
            assert!(a.rgba.as_chunks::<4>().0.iter().any(|p| p[1] > 50));
        }
        let fallback = AssetThumbnail::model(&[], 0);
        let triangle = AssetThumbnail::model(&[[Vec3::ZERO, Vec3::X, Vec3::Y]], 1);
        assert_eq!(triangle.caption, "3D · 1 tri");
        assert_ne!(triangle.rgba, fallback.rgba);
    }

    #[test]
    fn material_preview_reads_v2_color_and_3d_roughness() {
        let red = AssetThumbnail::material2d(br#"Material2d(shader: "0193a100-1111-7000-8000-000000000022", parameters: {"color": Color((1.0, 0.0, 0.0, 1.0))})"#);
        let blue = AssetThumbnail::material2d(br#"Material2d(shader: "0193a100-1111-7000-8000-000000000022", parameters: {"color": Vec4((0.0, 0.0, 1.0, 1.0))})"#);
        let center = (32 * 64 + 32) * 4;
        assert!(red.rgba[center] > red.rgba[center + 2]);
        assert!(blue.rgba[center] < blue.rgba[center + 2]);
        let matte = AssetThumbnail::material(b"(roughness: 1.0)");
        let glossy = AssetThumbnail::material(b"(roughness: 0.0)");
        assert_ne!(matte.rgba, glossy.rgba);
    }

    #[test]
    fn curve_samples_real_easing_and_places_exact_keys() {
        let source = r#"(duration_ns: 1000000000,
            tracks: [(component: "nara.Transform", path: "rotation_z", keyframes: [
                (time_ns: 0, value: F32(0.0), easing: SineInOut),
                (time_ns: 1000000000, value: F32(1.0)),
            ])])"#;
        let eased = AssetThumbnail::animation(source.as_bytes());
        let linear = AssetThumbnail::animation(source.replace("SineInOut", "Linear").as_bytes());
        assert_eq!(eased.caption, "Anim · 1 track");
        assert_ne!(eased.rgba, linear.rgba);
        for (x, y) in [(6, 54), (58, 10)] {
            let offset = (y * 64 + x) * 4;
            assert_eq!(&eased.rgba[offset..offset + 4], &[227, 179, 65, 255]);
        }
        assert!(eased.rgba.as_chunks::<4>().0.contains(&[94, 200, 191, 255]));
    }

    #[test]
    fn cached_previews_skip_rendering_and_limit_oversized_reads() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        std::fs::create_dir(root.join("assets")).unwrap();
        let path = "preview.anim.ron";
        let source = root.join("assets").join(path);
        std::fs::write(&source, b"bad clip").unwrap();
        let mut cache = AssetThumbnailCache::default();
        let assets = SafeDir::open_root(&root.join("assets")).unwrap();
        let first = cache
            .get_or_render(&assets, path, 0, None, |bytes, _| {
                assert_eq!(bytes, b"bad clip");
                AssetThumbnail::animation(bytes)
            })
            .unwrap();
        let hit = cache
            .get_or_render(&assets, path, 0, None, |_, _| panic!())
            .unwrap();
        assert!(Arc::ptr_eq(&first, &hit));
        std::fs::File::create(&source)
            .unwrap()
            .set_len(300_000)
            .unwrap();
        let fallback = cache
            .get_or_render(&assets, path, 0, None, |bytes, _| {
                assert!(bytes.is_empty());
                AssetThumbnail::animation(bytes)
            })
            .unwrap();
        assert!(!Arc::ptr_eq(&first, &fallback));
    }
}
