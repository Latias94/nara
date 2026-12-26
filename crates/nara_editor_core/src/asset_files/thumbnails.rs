#![forbid(unsafe_code)]

use std::{collections::VecDeque, sync::Arc};

use nara_asset::{
    HDR_IMAGE_IMPORTER,
    image::{ImageAsset, ImageExtent, ImageFormat, MAX_HDR_BYTES, MAX_PNG_BYTES, f16_to_f32},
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
        let max_bytes = match classify_authoring_filename(&self.path) {
            Some(nara_asset::SuffixClassification::Importer {
                importer: HDR_IMAGE_IMPORTER,
                ..
            }) => MAX_HDR_BYTES,
            _ => MAX_PNG_BYTES,
        };
        if version.bytes > max_bytes as u64 {
            return Err(io::Error::from(io::ErrorKind::FileTooLarge).into());
        }
        let bytes = read_stream_bounded(file, max_bytes)?;
        let digest = content_digest(&bytes);
        let key = CacheKey::Image(digest);
        if let Some(hit) = self.hit(&version, &key) {
            return Ok(hit);
        }
        let image = decode(&bytes)?;
        let source = image.extent();
        if source.width == 0 || source.height == 0 {
            return Err(io::Error::from(io::ErrorKind::InvalidData).into());
        }
        let is_hdr = image.format().is_hdr();
        // Sample the resident base mip directly so streamable images never wake disk for mip 0;
        // expand block-compressed resident tails to RGBA8 cleanly.
        let decoded_compressed = if image.format().is_uncompressed() {
            None
        } else {
            let mip = image.resident_base_mip();
            let rgba = nara_asset::image::decode_block_compressed_to_rgba8(image.format(), mip)
                .map_err(|_| io::Error::from(io::ErrorKind::InvalidData))?;
            Some(
                ImageAsset::new(mip.extent, ImageFormat::Rgba8, image.color_space(), rgba)
                    .map_err(|_| io::Error::from(io::ErrorKind::InvalidData))?,
            )
        };
        let sampled = decoded_compressed.as_ref().unwrap_or(&image);
        let mip = sampled.resident_base_mip();
        let sample_extent = mip.extent;
        if sample_extent.width == 0 || sample_extent.height == 0 {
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
            let row = center(y, sample_extent.height, extent.height);
            for x in 0..extent.width {
                let column = center(x, sample_extent.width, extent.width);
                if is_hdr {
                    let offset = (row * sample_extent.width as usize + column) * 8;
                    let pixel = &mip.bytes[offset..offset + 8];
                    let r = f16_to_f32(u16::from_le_bytes([pixel[0], pixel[1]])).max(0.0);
                    let g = f16_to_f32(u16::from_le_bytes([pixel[2], pixel[3]])).max(0.0);
                    let b = f16_to_f32(u16::from_le_bytes([pixel[4], pixel[5]])).max(0.0);
                    let a = f16_to_f32(u16::from_le_bytes([pixel[6], pixel[7]])).clamp(0.0, 1.0);
                    rgba.extend_from_slice(&[
                        reinhard_srgb_u8(r),
                        reinhard_srgb_u8(g),
                        reinhard_srgb_u8(b),
                        (a * 255.0).round() as u8,
                    ]);
                } else {
                    let offset = (row * sample_extent.width as usize + column) * 4;
                    rgba.extend_from_slice(&mip.bytes[offset..offset + 4]);
                }
            }
        }
        let caption = if is_hdr {
            format!("{}×{} HDR", source.width, source.height)
        } else {
            format!("{}×{}", source.width, source.height)
        };
        let thumbnail = Arc::new(AssetThumbnail {
            source,
            extent,
            rgba,
            caption,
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

fn reinhard_srgb_u8(linear: f32) -> u8 {
    let mapped = if linear.is_finite() && linear > 0.0 {
        linear / (1.0 + linear)
    } else {
        0.0
    };
    let srgb = if mapped <= 0.003_130_8 {
        mapped * 12.92
    } else {
        1.055 * mapped.powf(1.0 / 2.4) - 0.055
    };
    (srgb.clamp(0.0, 1.0) * 255.0).round() as u8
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

    #[test]
    fn hdr_rgba16f_thumbnail_tonemaps_cleanly_without_4byte_misread() {
        use nara_asset::image::{ImageColorSpace, f32_to_f16};

        let temp = tempfile::tempdir().unwrap();
        let assets_dir = temp.path().join("assets");
        std::fs::create_dir(&assets_dir).unwrap();
        std::fs::write(assets_dir.join("sky.hdr"), b"stub-hdr").unwrap();
        let assets = SafeDir::open_root(&assets_dir).unwrap();
        let mut cache = AssetThumbnailCache::default();
        let thumb = cache
            .get_or_decode_in(&assets, "sky.hdr", |_| {
                let mut pixels = Vec::with_capacity(8 * 4 * 8);
                for x in 0..32 {
                    let px = if x % 2 == 0 {
                        [12.0_f32, 0.0, 0.0, 1.0]
                    } else {
                        [0.0_f32, 0.0, 0.25, 0.5]
                    };
                    for lane in px {
                        pixels.extend_from_slice(&f32_to_f16(lane).to_le_bytes());
                    }
                }
                Ok(ImageAsset::new(
                    ImageExtent::new(8, 4),
                    ImageFormat::Rgba16Float,
                    ImageColorSpace::Linear,
                    pixels,
                )
                .unwrap())
            })
            .unwrap();
        assert_eq!(thumb.extent, ImageExtent::new(8, 4));
        assert_eq!(thumb.caption, "8×4 HDR");
        assert_eq!(thumb.rgba.len(), 8 * 4 * 4);
        assert!(thumb.rgba[0] > 230 && thumb.rgba[1] == 0 && thumb.rgba[3] == 255);
        assert!(thumb.rgba[6] > 100 && thumb.rgba[7] == 128);
    }

    #[test]
    fn streamable_thumbnail_samples_resident_tail_and_preserves_logical_caption() {
        use nara_asset::image::{
            ImageColorSpace, ImageContentHash, ImageFlags, ImageMipLoadError, ImageMipProvider,
            StreamableImageDescriptor,
        };
        use std::sync::atomic::{AtomicUsize, Ordering};

        struct CountingProvider(AtomicUsize);
        impl ImageMipProvider for CountingProvider {
            fn load_mip(&self, level: u32) -> Result<Vec<u8>, ImageMipLoadError> {
                self.0.fetch_add(1, Ordering::Relaxed);
                Err(ImageMipLoadError::Io(std::io::Error::other(format!(
                    "unexpected mip {level}"
                ))))
            }
        }

        let extent = ImageExtent::new(256, 256);
        let mip_count = extent.mip_level_count();
        let mut tail = Vec::new();
        for level in 2..mip_count {
            let ext = extent.mip_extent(level).unwrap();
            for _y in 0..ext.height {
                for x in 0..ext.width {
                    if x < ext.width / 2 {
                        tail.extend_from_slice(&[240, 20, 10, 255]);
                    } else {
                        tail.extend_from_slice(&[10, 30, 250, 255]);
                    }
                }
            }
        }
        let provider = Arc::new(CountingProvider(AtomicUsize::new(0)));
        let streamable = ImageAsset::from_streamable(
            StreamableImageDescriptor::new(
                extent,
                ImageFormat::Rgba8,
                ImageColorSpace::Srgb,
                ImageFlags::empty(),
                mip_count,
                2,
                ImageContentHash::for_streamable(
                    extent,
                    ImageFormat::Rgba8,
                    ImageColorSpace::Srgb,
                    ImageFlags::empty(),
                    mip_count,
                    [41; 32],
                    b"thumb",
                ),
                tail,
                Arc::clone(&provider) as Arc<dyn ImageMipProvider>,
            )
            .unwrap(),
        );

        let temp = tempfile::tempdir().unwrap();
        let assets_dir = temp.path().join("assets");
        std::fs::create_dir(&assets_dir).unwrap();
        std::fs::write(assets_dir.join("atlas.png"), b"stub-png").unwrap();
        let assets = SafeDir::open_root(&assets_dir).unwrap();
        let mut cache = AssetThumbnailCache::default();
        let thumb = cache
            .get_or_decode_in(&assets, "atlas.png", |_| Ok(streamable.clone()))
            .unwrap();
        assert_eq!(thumb.source, ImageExtent::new(256, 256));
        assert_eq!(thumb.extent, ImageExtent::new(64, 64));
        assert_eq!(thumb.caption, "256×256");
        // Left half red, right half blue.
        let left_px = (32 * 64 + 8) * 4;
        let right_px = (32 * 64 + 56) * 4;
        assert_eq!(&thumb.rgba[left_px..left_px + 4], &[240, 20, 10, 255]);
        assert_eq!(&thumb.rgba[right_px..right_px + 4], &[10, 30, 250, 255]);

        // Studio flipbook crop on a streamable atlas also samples resident tail cleanly.
        let clip = nara_sprite_anim::Clip::new(
            nara_sprite_anim::PlaybackMode::Loop,
            [nara_sprite_anim::Frame::new(
                nara_sprite_anim::TextureRegion::new(
                    nara_core::Vec2::new(0.5, 0.0),
                    nara_core::Vec2::new(0.5, 1.0),
                ),
                std::time::Duration::from_millis(100),
            )
            .unwrap()],
        )
        .unwrap();
        let flipbook_ron = nara_sprite_anim::SpriteAnimationSet::new([("idle".into(), clip)])
            .unwrap()
            .to_ron()
            .unwrap();
        let card = AssetThumbnail::flipbook(flipbook_ron.as_bytes(), Some(&streamable));
        let center = (32 * 64 + 32) * 4;
        assert_eq!(&card.rgba[center..center + 4], &[10, 30, 250, 255]);
        assert_eq!(provider.0.load(Ordering::Relaxed), 0);
    }
}
