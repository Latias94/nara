//! File-oriented sprite slicing, atlas packing, and hygiene audits.

mod publish;
use publish::publish;

use crate::sprite_atlas::{
    MAX_ATLAS_PAGE_SIDE, MAX_SPRITES, PbrSpriteAtlasInput, SpriteAtlasInput, SpriteAtlasPackConfig,
    SpriteDecodeBudget, pack_source_pages,
};
use nara_asset::image::{ImageAsset, ImageColorSpace, ImageDecodeError, inspect_png_dimensions};
use nara_core::{
    Vec2,
    fs::{SafeDir, journal::optional_not_found},
    vfs::read_bounded,
};
use std::{
    collections::{BTreeMap, BTreeSet},
    io,
    path::{Path, PathBuf},
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SpriteSliceMode {
    Grid {
        cols: u32,
        rows: u32,
    },
    CellSize {
        width: u32,
        height: u32,
    },
    AlphaIslands {
        alpha_threshold: u8,
        min_pixels: u32,
    },
}
#[derive(Debug, Clone)]
pub struct SpriteSliceRequest {
    pub source: PathBuf,
    pub output: PathBuf,
    pub mode: SpriteSliceMode,
    pub dry_run: bool,
    pub overwrite: bool,
}
pub type SpriteSliceFrame = SpriteAtlasFrame;
#[derive(Debug, Clone, serde::Serialize, PartialEq)]
pub struct SpriteSliceReport {
    pub width: u32,
    pub height: u32,
    pub frames: Vec<SpriteSliceFrame>,
    pub flipbook_ron: String,
}
#[derive(Debug, Clone)]
pub struct SpriteAtlasRequest {
    pub source_dir: PathBuf,
    pub output_dir: PathBuf,
    pub stem: String,
    pub max_page_size: u32,
    pub padding: u32,
    pub extrude: u32,
    pub allow_rotation: bool,
    pub dry_run: bool,
    pub overwrite: bool,
}
#[derive(Debug, Clone, serde::Serialize, PartialEq, Eq)]
pub struct AtlasHygieneIssue {
    pub code: String,
    pub severity: String,
    pub message: String,
    pub sprite_or_page: String,
}
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq)]
pub struct SpriteAtlasFrame {
    pub name: String,
    pub page_index: usize,
    /// True for 90 degrees clockwise in the packed image.
    pub rotated: bool,
    /// Normalized top-left [min_u, min_v, max_u, max_v].
    pub uv_rect: [f32; 4],
    /// Top-left pixel coordinates [x, y, width, height], excluding any border.
    pub pixel_rect: [u32; 4],
    pub y_up_uv_min: [f32; 2],
    pub y_up_uv_max: [f32; 2],
    /// Center of the rectangle in page-relative Y-up UV space.
    pub anchor_y_up: [f32; 2],
}
#[derive(Debug, Clone, serde::Serialize, PartialEq)]
pub struct SpriteAtlasReport {
    pub pages: Vec<[u32; 2]>,
    pub frames: Vec<SpriteAtlasFrame>,
    pub hygiene: Vec<AtlasHygieneIssue>,
    pub manifest: String,
}
#[derive(Debug, thiserror::Error)]
pub enum SpriteToolError {
    #[error("sprite tool I/O failed: {0}")]
    Io(#[from] std::io::Error),
    #[error("sprite image decode failed: {0}")]
    Decode(#[from] nara_asset::image::ImageDecodeError),
    #[error("sprite image encode failed: {0}")]
    Encode(#[from] nara_asset::image::ImageEncodeError),
    #[error("sprite atlas packing failed: {0}")]
    Packing(#[from] crate::sprite_atlas::SpriteAtlasError),
    #[error(transparent)]
    Clip(#[from] nara_sprite_anim::ClipError),
    #[error(transparent)]
    Flipbook(#[from] nara_sprite_anim::SpriteAnimationAssetError),
    #[error(transparent)]
    Manifest(#[from] serde_json::Error),
    #[error("{}: {}", .0.code, .0.message)]
    Oversized(AtlasHygieneIssue),
    #[error("invalid sprite tool request: {0}")]
    InvalidRequest(String),
}

impl Default for SpriteAtlasRequest {
    fn default() -> Self {
        Self {
            source_dir: PathBuf::new(),
            output_dir: PathBuf::new(),
            stem: "atlas".into(),
            max_page_size: 2048,
            padding: 2,
            extrude: 1,
            allow_rotation: false,
            dry_run: false,
            overwrite: false,
        }
    }
}

/// Coordinates are normalized against the containing page. The anchor is the center in Y-up UV space.
fn frame(
    name: String,
    page_index: usize,
    pixel_rect: [u32; 4],
    [width, height]: [u32; 2],
) -> SpriteAtlasFrame {
    let [x, y, w, h] = pixel_rect;
    let u = x as f32 / width as f32;
    let v = y as f32 / height as f32;
    let right = (x + w) as f32 / width as f32;
    let bottom = (y + h) as f32 / height as f32;
    SpriteAtlasFrame {
        name,
        page_index,
        pixel_rect,
        uv_rect: [u, v, right, bottom],
        y_up_uv_min: [u, 1. - bottom],
        y_up_uv_max: [right, 1. - v],
        anchor_y_up: [(u + right) * 0.5, 1. - (v + bottom) * 0.5],
        rotated: false,
    }
}

/// Slice in top-left row order. The default looping clip uses 100 ms per frame.
pub fn sprite_slice(request: &SpriteSliceRequest) -> Result<SpriteSliceReport, SpriteToolError> {
    sprite_slice_interruptible(request, || false)
}
pub fn sprite_slice_interruptible(
    request: &SpriteSliceRequest,
    mut stop: impl FnMut() -> bool,
) -> Result<SpriteSliceReport, SpriteToolError> {
    let mut check = || {
        if stop() {
            Err(io::Error::from(io::ErrorKind::Interrupted))
        } else {
            Ok(())
        }
    };
    check()?;
    use nara_sprite_anim::{Clip, Frame, PlaybackMode, SpriteAnimationSet, TextureRegion};
    if request.output == request.source
        || !matches!(
            request
                .output
                .file_name()
                .and_then(|name| name.to_str())
                .and_then(nara_asset::classify_authoring_filename),
            Some(nara_asset::SuffixClassification::Importer {
                importer: nara_asset::SPRITE_ANIMATION_IMPORTER,
                ..
            })
        )
    {
        return Err(invalid("choose a separate .flipbook.ron output"));
    }
    let parent = request
        .source
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let dir = SafeDir::open_for_lookup(parent)?;
    let name = request
        .source
        .file_name()
        .ok_or_else(|| invalid("missing PNG filename"))?;
    let image = SpriteDecodeBudget::default().decode(&png_bytes(&dir, Path::new(name))?)?;
    let (width, height) = (image.extent().width, image.extent().height);
    check()?;
    let rects = slice_rects(width, height, image.pixels(), request.mode, &mut check)?;
    let mut frames = Vec::with_capacity(rects.len());
    let mut animation = Vec::with_capacity(rects.len());
    for (i, rect) in rects.into_iter().enumerate() {
        check()?;
        let [x, y, w, h] = rect;
        let xy = |x: u32, y: u32| Vec2::new(x as f32, y as f32);
        let region = TextureRegion::from_pixels(xy(x, y), xy(w, h), xy(width, height))
            .ok_or(nara_sprite_anim::ClipError::InvalidRegion)?;
        animation.push(Frame::new(region, std::time::Duration::from_millis(100))?);
        frames.push(frame(format!("frame_{i:04}"), 0, rect, [width, height]));
    }
    let clip = Clip::new(PlaybackMode::Loop, animation)?;
    let flipbook_ron = SpriteAnimationSet::new([("default".to_owned(), clip)])?.to_ron()?;
    if !request.dry_run {
        check()?;
        publish(
            &[(request.output.clone(), flipbook_ron.as_bytes().to_vec())],
            request.overwrite,
            None,
            None,
        )?;
    }
    Ok(SpriteSliceReport {
        width,
        height,
        frames,
        flipbook_ron,
    })
}

fn invalid(message: &str) -> SpriteToolError {
    SpriteToolError::InvalidRequest(message.into())
}

// Allow 4 KiB per sprite for pretty JSON, paths and layer names.
const MAX_MANIFEST_BYTES: usize = MAX_SPRITES * 4096;

fn oversized(name: &str, code: &str, message: &str) -> SpriteToolError {
    let mut error = issue(code, name, message);
    error.severity = "error".into();
    SpriteToolError::Oversized(error)
}

fn bounded_io(err: io::Error) -> SpriteToolError {
    if err.kind() == io::ErrorKind::FileTooLarge {
        oversized("atlas", "input_limit", &err.to_string())
    } else {
        err.into()
    }
}

fn utf8(name: &std::ffi::OsStr) -> Result<&str, SpriteToolError> {
    name.to_str()
        .ok_or_else(|| invalid("sprite names must be UTF-8"))
}

fn open_relative(root: &SafeDir, path: &Path) -> Result<SafeDir, SpriteToolError> {
    let mut parts = path.iter();
    let first = parts
        .next()
        .ok_or_else(|| invalid("missing sprite directory"))?;
    let mut dir = root.open_dir(utf8(first)?)?;
    for part in parts {
        dir = dir.open_dir(utf8(part)?)?;
    }
    Ok(dir)
}

fn png_bytes(root: &SafeDir, path: &Path) -> Result<Vec<u8>, SpriteToolError> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .map(|p| open_relative(root, p))
        .transpose()?;
    let name = utf8(
        path.file_name()
            .ok_or_else(|| invalid("missing sprite name"))?,
    )?;
    let mut file = parent.as_ref().unwrap_or(root).open_file(name)?;
    read_bounded(&mut file, nara_asset::image::MAX_PNG_BYTES).map_err(SpriteToolError::Io)
}

// The PNG preflight API is exported by image-import, while the accounting
// and in-memory packer are also available to schema-only builds.
impl SpriteDecodeBudget {
    /// Decode a bounded PNG and reserve its pixels. Use a fresh budget after preflight.
    pub fn decode(&mut self, bytes: &[u8]) -> Result<ImageAsset, ImageDecodeError> {
        let image = nara_asset::image::decode_png_rgba_within_budget(
            bytes,
            ImageColorSpace::Srgb,
            self.remaining_bytes(),
        )?;
        self.reserve(image.extent())?;
        Ok(image)
    }
}

fn decode_error(name: &str, error: ImageDecodeError) -> SpriteToolError {
    if matches!(error, ImageDecodeError::DecodedTooLarge { .. }) {
        oversized(
            name,
            "decoded_budget",
            "cumulative RGBA8 input exceeds the atlas budget",
        )
    } else {
        error.into()
    }
}

fn slice_rects(
    width: u32,
    height: u32,
    pixels: &[u8],
    mode: SpriteSliceMode,
    check: &mut dyn FnMut() -> io::Result<()>,
) -> Result<Vec<[u32; 4]>, SpriteToolError> {
    let (w, h) = match mode {
        SpriteSliceMode::AlphaIslands {
            alpha_threshold,
            min_pixels,
        } => return alpha_islands(width, height, pixels, alpha_threshold, min_pixels, check),
        SpriteSliceMode::Grid { cols, rows }
            if cols > 0
                && rows > 0
                && width.is_multiple_of(cols)
                && height.is_multiple_of(rows) =>
        {
            (width / cols, height / rows)
        }
        SpriteSliceMode::CellSize { width, height } if width > 0 && height > 0 => (width, height),
        _ => {
            return Err(invalid(
                "use positive cell dimensions or a grid dividing the image exactly",
            ));
        }
    };
    if u64::from(width.div_ceil(w)) * u64::from(height.div_ceil(h))
        > nara_sprite_anim::MAX_FRAMES_PER_CLIP as u64
    {
        return Err(nara_sprite_anim::ClipError::TooManyFrames.into());
    }
    Ok((0..height)
        .step_by(h as usize)
        .flat_map(|y| {
            (0..width)
                .step_by(w as usize)
                .map(move |x| [x, y, w.min(width - x), h.min(height - y)])
        })
        .collect())
}
fn alpha_islands(
    width: u32,
    height: u32,
    pixels: &[u8],
    threshold: u8,
    min_pixels: u32,
    check: &mut dyn FnMut() -> io::Result<()>,
) -> Result<Vec<[u32; 4]>, SpriteToolError> {
    let mut seen = vec![false; width as usize * height as usize];
    let mut output = Vec::new();
    for start in 0..seen.len() {
        if start.is_multiple_of(4096) {
            check()?;
        }
        if seen[start] || pixels[start * 4 + 3] <= threshold {
            continue;
        }
        let mut queue = vec![start];
        seen[start] = true;
        let mut count = 0;
        let (mut min_x, mut min_y, mut max_x, mut max_y) = (width, height, 0, 0);
        while let Some(index) = queue.pop() {
            if count % 4096 == 0 {
                check()?;
            }
            count += 1;
            let x = index as u32 % width;
            let y = index as u32 / width;
            min_x = min_x.min(x);
            min_y = min_y.min(y);
            max_x = max_x.max(x);
            max_y = max_y.max(y);
            for (nx, ny) in [
                (x.wrapping_sub(1), y),
                (x + 1, y),
                (x, y.wrapping_sub(1)),
                (x, y + 1),
            ] {
                if nx >= width || ny >= height {
                    continue;
                }
                let next = ny as usize * width as usize + nx as usize;
                if !seen[next] && pixels[next * 4 + 3] > threshold {
                    seen[next] = true;
                    queue.push(next);
                }
            }
        }
        if count >= min_pixels {
            if output.len() == nara_sprite_anim::MAX_FRAMES_PER_CLIP {
                return Err(nara_sprite_anim::ClipError::TooManyFrames.into());
            }
            output.push([min_x, min_y, max_x - min_x + 1, max_y - min_y + 1]);
        }
    }
    output.sort_unstable_by_key(|rect| (rect[1], rect[0], rect[2], rect[3]));
    Ok(output)
}

fn issue(code: &str, name: &str, message: &str) -> AtlasHygieneIssue {
    AtlasHygieneIssue {
        code: format!("nara.atlas.{code}"),
        severity: "warning".into(),
        sprite_or_page: name.into(),
        message: message.into(),
    }
}

fn dirty_edges(input: &SpriteAtlasInput) -> bool {
    let width = input.width as usize;
    let pixels = &input.rgba;
    for (i, pixel) in pixels.as_chunks::<4>().0.iter().enumerate() {
        if pixel[3] != 0 {
            continue;
        }
        let (x, y) = (i % width, i / width);
        for ny in y.saturating_sub(1)..=(y + 1).min(input.height as usize - 1) {
            for nx in x.saturating_sub(1)..=(x + 1).min(width - 1) {
                let offset = (ny * width + nx) * 4;
                if pixels[offset + 3] > 0 && pixel[..3] != pixels[offset..offset + 3] {
                    return true;
                }
            }
        }
    }
    false
}

#[derive(Default)]
struct Sources {
    albedo: Option<PathBuf>,
    maps: BTreeMap<&'static str, PathBuf>,
}

#[derive(serde::Deserialize)]
struct AtlasManifest {
    pages: Vec<[u32; 2]>,
    frames: Vec<SpriteAtlasFrame>,
    layers: BTreeMap<String, Vec<String>>,
}

#[derive(Default)]
struct PriorAtlas {
    pages: BTreeSet<String>,
    manifest_hash: Option<blake3::Hash>,
}

// A filename prefix alone never establishes ownership of source artwork.
fn generated_pages(root: &SafeDir, stem: &str) -> Result<PriorAtlas, SpriteToolError> {
    let Some(mut file) = optional_not_found(root.open_file(&format!("{stem}.json")))? else {
        return Ok(PriorAtlas::default());
    };
    let bytes = read_bounded(&mut file, MAX_MANIFEST_BYTES).map_err(bounded_io)?;
    let Ok(manifest) = serde_json::from_slice::<AtlasManifest>(&bytes) else {
        return Ok(PriorAtlas::default());
    };
    let valid_frame = |frame: &SpriteAtlasFrame| {
        let [x, y, w, h] = frame.pixel_rect;
        manifest
            .pages
            .get(frame.page_index)
            .is_some_and(|&[width, height]| {
                w > 0
                    && h > 0
                    && x.checked_add(w).is_some_and(|v| v <= width)
                    && y.checked_add(h).is_some_and(|v| v <= height)
            })
    };
    if manifest.pages.len() > MAX_SPRITES
        || manifest.frames.len() > MAX_SPRITES
        || manifest.frames.is_empty()
        || !manifest.frames.iter().all(valid_frame)
        || manifest
            .frames
            .iter()
            .map(|frame| frame.page_index)
            .collect::<BTreeSet<_>>()
            .len()
            != manifest.pages.len()
        || !manifest.layers.contains_key("albedo")
    {
        return Ok(PriorAtlas::default());
    }
    let mut names = BTreeSet::new();
    for (role, files) in manifest.layers {
        let suffix = match role.as_str() {
            "albedo" => "",
            "normal" => "_normal",
            "emissive" => "_emissive",
            "orm" => "_orm",
            _ => return Ok(PriorAtlas::default()),
        };
        if files.len() != manifest.pages.len() {
            return Ok(PriorAtlas::default());
        }
        for (i, name) in files.into_iter().enumerate() {
            if name != format!("{stem}_page{i}{suffix}.png") {
                return Ok(PriorAtlas::default());
            }
            names.insert(name);
        }
    }
    Ok(PriorAtlas {
        pages: names,
        manifest_hash: Some(blake3::hash(&bytes)),
    })
}

// Filesystems enumerate in different orders. Stable traversal also fixes which
// file is named in the first import diagnostic when several files are invalid.
fn sprite_entries(dir: &mut SafeDir) -> io::Result<Vec<nara_core::fs::SafeDirEntry>> {
    let mut entries = dir.read_dir()?;
    entries.sort_unstable_by(|a, b| a.name.cmp(&b.name));
    Ok(entries)
}

fn scan(
    root: &mut SafeDir,
    output: Option<&SafeDir>,
    generated: Option<&BTreeSet<String>>,
) -> Result<BTreeMap<String, Sources>, SpriteToolError> {
    // Keep only the active ancestors' enumerations, not every sibling subtree.
    let mut dirs = vec![(
        PathBuf::new(),
        None::<SafeDir>,
        sprite_entries(root)?.into_iter(),
    )];
    let mut result = BTreeMap::<String, Sources>::new();
    while let Some((dir, handle, entries)) = dirs.last_mut() {
        let Some(entry) = entries.next() else {
            dirs.pop();
            continue;
        };
        let path = dir.join(&entry.name);
        if entry.is_link {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "sprite atlas source directory cannot contain links",
            )
            .into());
        }
        if entry.is_dir {
            let mut child = handle
                .as_ref()
                .unwrap_or(root)
                .open_dir(utf8(&entry.name)?)?;
            if let Some(out) = output
                && out.is_same_directory(&child)?
            {
                continue;
            }
            let children = sprite_entries(&mut child)?;
            dirs.push((path, Some(child), children.into_iter()));
            continue;
        }
        if !path
            .extension()
            .is_some_and(|x| x.eq_ignore_ascii_case("png"))
        {
            continue;
        }
        if dir.as_os_str().is_empty()
            && entry
                .name
                .to_str()
                .is_some_and(|name| generated.is_some_and(|pages| pages.contains(name)))
        {
            continue;
        }
        record_png(&mut result, path)?;
    }
    Ok(result)
}

fn record_png(
    result: &mut BTreeMap<String, Sources>,
    path: PathBuf,
) -> Result<(), SpriteToolError> {
    let relative = path.with_extension("");
    let key = utf8(relative.as_os_str())?;
    // A literal backslash in a Unix filename must not alias a nested sprite.
    #[cfg(unix)]
    if key.contains('\\') {
        return Err(invalid("sprite names cannot contain backslashes"));
    }
    #[cfg(windows)]
    let key = key.replace('\\', "/");
    #[cfg(windows)]
    let key = key.as_str();
    let (name, channel) = ["normal", "emissive", "orm", "roughness"]
        .into_iter()
        .find_map(|map| {
            key.strip_suffix(&format!("_{map}"))
                .map(|base| (base, Some(map)))
        })
        .unwrap_or((key, None));
    if result.len() == MAX_SPRITES && !result.contains_key(name) {
        return Err(oversized(name, "sprite_count", "too many sprites in atlas"));
    }
    let group = result.entry(name.to_owned()).or_default();
    let old = if let Some(map) = channel {
        group.maps.insert(map, path)
    } else {
        group.albedo.replace(path)
    };
    if old.is_some() {
        return Err(invalid("duplicate sprite or companion name"));
    }
    Ok(())
}

#[cfg(unix)]
#[test]
fn literal_backslash_cannot_alias_a_nested_sprite() {
    let mut sources = BTreeMap::new();
    assert!(record_png(&mut sources, r"hero\idle.png".into()).is_err());
    record_png(&mut sources, "hero/idle.png".into()).unwrap();
    assert!(sources.contains_key("hero/idle"));
}

#[test]
fn scan_counts_distinct_sprites_before_any_file_is_opened() {
    let mut sources = BTreeMap::new();
    for i in 0..MAX_SPRITES {
        record_png(&mut sources, format!("sprite{i}.png").into()).unwrap();
    }
    record_png(&mut sources, "sprite0_normal.png".into()).unwrap();
    assert!(
        matches!(record_png(&mut sources, "extra_orm.png".into()),Err(SpriteToolError::Oversized(issue)) if issue.code == "nara.atlas.sprite_count")
    );
    assert_eq!(sources.len(), MAX_SPRITES);
}

impl SpriteAtlasRequest {
    fn page_side(&self) -> u32 {
        self.max_page_size.min(MAX_ATLAS_PAGE_SIDE)
    }

    fn check_fit(
        &self,
        name: &str,
        size: nara_asset::image::ImageExtent,
    ) -> Result<(), SpriteToolError> {
        let border = u64::from(self.padding) + u64::from(self.extrude);
        if u64::from(size.width.max(size.height)) + 2 * border > u64::from(self.page_side()) {
            return Err(oversized(
                name,
                "oversized_page",
                "sprite including border exceeds the effective page size",
            ));
        }
        Ok(())
    }
}

#[test]
fn atlas_fit_uses_the_packer_limit_even_if_the_request_is_larger() {
    use nara_asset::image::ImageExtent;
    let request = SpriteAtlasRequest {
        max_page_size: u32::MAX,
        padding: 2,
        extrude: 1,
        ..Default::default()
    };
    assert!(
        request
            .check_fit("edge", ImageExtent::new(MAX_ATLAS_PAGE_SIDE - 6, 1))
            .is_ok()
    );
    assert!(matches!(
        request.check_fit("edge", ImageExtent::new(1, MAX_ATLAS_PAGE_SIDE - 5)),
        Err(SpriteToolError::Oversized(_))
    ));
}

fn inputs(
    root: &SafeDir,
    sources: BTreeMap<String, Sources>,
    request: &SpriteAtlasRequest,
    hygiene: &mut Vec<AtlasHygieneIssue>,
) -> Result<Vec<PbrSpriteAtlasInput>, SpriteToolError> {
    // Reject an over-budget set before allocating even the first pixel buffer.
    let mut preflight = SpriteDecodeBudget::default();
    let mut page_fit = Ok(());
    for (name, group) in &sources {
        if let Some(source) = &group.albedo {
            for path in std::iter::once(source).chain(group.maps.values()) {
                let extent = inspect_png_dimensions(&png_bytes(root, path)?)?;
                if path == source && page_fit.is_ok() {
                    page_fit = request.check_fit(name, extent);
                }
                preflight
                    .reserve(extent)
                    .map_err(|e| decode_error(name, e))?;
            }
        }
    }
    // Aggregate decode limits take precedence over individual page limits.
    page_fit?;
    // Files can change between passes. The decoder rechecks its own byte buffer.
    let mut budget = SpriteDecodeBudget::default();
    let mut inputs = Vec::new();
    for (name, group) in sources {
        let Some(source) = group.albedo else {
            if !group.maps.is_empty() {
                let roles = group.maps.keys().copied().collect::<Vec<_>>().join(", ");
                hygiene.push(issue(
                    "orphan_companion",
                    &name,
                    &format!("{name} has no albedo, skipped {roles}"),
                ));
            }
            continue;
        };
        let image = budget
            .decode(&png_bytes(root, &source)?)
            .map_err(|e| decode_error(&name, e))?;
        let size = image.extent();
        request.check_fit(&name, size)?;
        let mut item = PbrSpriteAtlasInput::new(SpriteAtlasInput::new(
            &name,
            size.width,
            size.height,
            image.pixels().to_vec(),
        ));
        drop(image);
        if dirty_edges(&item.albedo) {
            hygiene.push(issue(
                "alpha_bleed_risk",
                &name,
                "transparent pixels have different RGB from adjacent visible pixels",
            ));
        }
        for (role, path) in group.maps {
            let map = budget
                .decode(&png_bytes(root, &path)?)
                .map_err(|e| decode_error(&name, e))?;
            if map.extent() != size {
                hygiene.push(issue(
                    "companion_dimension_mismatch",
                    &name,
                    &format!("skipped {role} map with different dimensions"),
                ));
                continue;
            }
            match role {
                "normal" => item.normal = Some(map.pixels().to_vec()),
                "emissive" => item.emissive = Some(map.pixels().to_vec()),
                "orm" => item.orm = Some(map.pixels().to_vec()),
                "roughness" if item.orm.is_none() => {
                    item.orm = Some(
                        map.pixels()
                            .as_chunks::<4>()
                            .0
                            .iter()
                            .flat_map(|p| [255, p[0], 0, 255])
                            .collect(),
                    )
                }
                _ => {}
            }
        }
        inputs.push(item);
    }
    if inputs.is_empty() {
        return Err(invalid("no albedo PNGs in the source directory"));
    }
    Ok(inputs)
}

/// Pack a synchronized set of pages. A dry run returns the same manifest without creating files.
pub fn sprite_atlas(request: &SpriteAtlasRequest) -> Result<SpriteAtlasReport, SpriteToolError> {
    let stem = &request.stem;
    if stem.trim().is_empty() || stem.contains(['/', '\\', ':']) || request.max_page_size == 0 {
        return Err(invalid("expected a file stem and positive page size"));
    }
    let mut hygiene = Vec::new();
    if request.padding < 2 || request.extrude == 0 {
        hygiene.push(issue(
            "insufficient_padding",
            stem,
            "linear filtering needs two pixels of padding and nonzero extrusion",
        ));
    }
    if request.max_page_size > 4096 {
        hygiene.push(issue(
            "oversized_page",
            stem,
            "requested page exceeds 4096 pixels",
        ));
    }
    nara_core::vfs::reject_link_components(&request.output_dir)?;
    let mut root = SafeDir::open_root(&request.source_dir)?;
    let mut output = optional_not_found(SafeDir::open_root(&request.output_dir))?;
    let same_dir = output
        .as_ref()
        .map(|out| out.is_same_directory(&root))
        .transpose()?
        .unwrap_or(false);
    let prior = if let Some(out) = output.as_mut() {
        // An interrupted publication may have withdrawn the old manifest.
        publish::recover_before_scan(out, request.dry_run).map_err(bounded_io)?;
        generated_pages(out, stem)?
    } else {
        PriorAtlas::default()
    };
    let sources = scan(&mut root, output.as_ref(), same_dir.then_some(&prior.pages))?;
    let inputs = inputs(&root, sources, request, &mut hygiene)?;
    let side = request.page_side();
    let atlas = pack_source_pages(
        &inputs,
        SpriteAtlasPackConfig {
            max_page_width: side,
            max_page_height: side,
            max_pages: inputs.len(),
            padding: request.padding,
            extrude: request.extrude,
            power_of_two: side.is_power_of_two(),
            ..Default::default()
        },
        request.allow_rotation,
    )?;
    let pages: Vec<_> = atlas
        .albedo
        .pages
        .iter()
        .map(|p| [p.width, p.height])
        .collect();
    let frames: Vec<_> = atlas
        .albedo
        .entries
        .iter()
        .map(|(name, e)| {
            let mut f = frame(
                name.clone(),
                e.page_index,
                e.pixel_rect,
                pages[e.page_index],
            );
            let uv = atlas.geometry[name].uv_quad;
            f.rotated = uv[0][0] == uv[1][0];
            f
        })
        .collect();
    let total: u64 = pages
        .iter()
        .map(|[w, h]| u64::from(*w) * u64::from(*h))
        .sum();
    let used: u64 = frames
        .iter()
        .map(|f| u64::from(f.pixel_rect[2]) * u64::from(f.pixel_rect[3]))
        .sum();
    if used * 5 < total * 2 {
        hygiene.push(issue(
            "low_occupancy",
            stem,
            "less than 40% of the atlas area contains sprites",
        ));
    }
    let mut files = Vec::new();
    let mut layers = BTreeMap::new();
    for (role, suffix, images, enabled) in [
        ("albedo", "", &atlas.albedo.pages, true),
        (
            "normal",
            "_normal",
            &atlas.normal,
            inputs.iter().any(|p| p.normal.is_some()),
        ),
        (
            "emissive",
            "_emissive",
            &atlas.emissive,
            inputs.iter().any(|p| p.emissive.is_some()),
        ),
        (
            "orm",
            "_orm",
            &atlas.orm,
            inputs.iter().any(|p| p.orm.is_some()),
        ),
    ] {
        if !enabled {
            continue;
        }
        let mut names = Vec::new();
        for (i, page) in images.iter().enumerate() {
            let filename = format!("{stem}_page{i}{suffix}.png");
            if same_dir
                && !prior.pages.contains(&filename)
                && optional_not_found(root.file_entry(&filename))?.is_some()
            {
                return Err(invalid(&format!(
                    "atlas output would overwrite source art: {filename}"
                )));
            }
            if !request.dry_run {
                files.push((request.output_dir.join(&filename), page.to_png()?));
            }
            names.push(filename);
        }
        layers.insert(role, names);
    }
    let manifest = serde_json::to_string_pretty(
        &serde_json::json!({"pages":pages,"frames":frames,"layers":layers}),
    )? + "\n";
    if manifest.len() > MAX_MANIFEST_BYTES {
        return Err(oversized(
            stem,
            "manifest_limit",
            "atlas manifest exceeds size limit",
        ));
    }
    if !request.dry_run {
        files.push((
            request.output_dir.join(format!("{stem}.json")),
            manifest.as_bytes().to_vec(),
        ));
        publish(&files, request.overwrite, output.as_ref(), Some(&prior)).map_err(bounded_io)?;
    }
    Ok(SpriteAtlasReport {
        pages,
        frames,
        hygiene,
        manifest,
    })
}
