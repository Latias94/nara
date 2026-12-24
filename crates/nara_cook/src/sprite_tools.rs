//! File-oriented sprite slicing, atlas packing, and hygiene audits.

mod publish;
use publish::publish;

use crate::sprite_atlas::{
    PbrSpriteAtlasInput, SpriteAtlasInput, SpriteAtlasPackConfig, pack_source_pages,
};
use nara_asset::image::{ImageAsset, ImageColorSpace};
use nara_core::Vec2;
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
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
    let image = read_png(&request.source)?;
    let (width, height) = (image.extent().width, image.extent().height);
    let rects = slice_rects(width, height, image.pixels(), request.mode)?;
    let mut frames = Vec::with_capacity(rects.len());
    let mut animation = Vec::with_capacity(rects.len());
    for (i, rect) in rects.into_iter().enumerate() {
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
        publish(
            &[(request.output.clone(), flipbook_ron.as_bytes().to_vec())],
            request.overwrite,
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

fn read_png(path: &Path) -> Result<ImageAsset, SpriteToolError> {
    Ok(ImageAsset::from_png(
        &nara_core::vfs::read_bounded(
            &mut fs::File::open(path)?,
            nara_asset::image::MAX_PNG_BYTES,
        )?,
        ImageColorSpace::Srgb,
    )?)
}

fn slice_rects(
    width: u32,
    height: u32,
    pixels: &[u8],
    mode: SpriteSliceMode,
) -> Result<Vec<[u32; 4]>, SpriteToolError> {
    let (w, h) = match mode {
        SpriteSliceMode::AlphaIslands {
            alpha_threshold,
            min_pixels,
        } => return alpha_islands(width, height, pixels, alpha_threshold, min_pixels),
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
) -> Result<Vec<[u32; 4]>, SpriteToolError> {
    let mut seen = vec![false; width as usize * height as usize];
    let mut output = Vec::new();
    for start in 0..seen.len() {
        if seen[start] || pixels[start * 4 + 3] <= threshold {
            continue;
        }
        let mut queue = vec![start];
        seen[start] = true;
        let mut count = 0;
        let (mut min_x, mut min_y, mut max_x, mut max_y) = (width, height, 0, 0);
        while let Some(index) = queue.pop() {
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

// A filename prefix alone never establishes ownership of source artwork.
fn generated_pages(root: &Path, stem: &str) -> Result<BTreeSet<String>, SpriteToolError> {
    let Some(file) = nara_core::fs::journal::optional_not_found(fs::File::open(
        root.join(format!("{stem}.json")),
    ))?
    else {
        return Ok(BTreeSet::new());
    };
    let Ok(manifest) = serde_json::from_reader::<_, AtlasManifest>(std::io::BufReader::new(file))
    else {
        return Ok(BTreeSet::new());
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
    if manifest.frames.is_empty()
        || !manifest.frames.iter().all(valid_frame)
        || !manifest.layers.contains_key("albedo")
    {
        return Ok(BTreeSet::new());
    }
    let mut names = BTreeSet::new();
    for (role, files) in manifest.layers {
        let suffix = match role.as_str() {
            "albedo" => "",
            "normal" => "_normal",
            "emissive" => "_emissive",
            "orm" => "_orm",
            _ => return Ok(BTreeSet::new()),
        };
        if files.len() != manifest.pages.len() {
            return Ok(BTreeSet::new());
        }
        for (i, name) in files.into_iter().enumerate() {
            if name != format!("{stem}_page{i}{suffix}.png") {
                return Ok(BTreeSet::new());
            }
            names.insert(name);
        }
    }
    Ok(names)
}

fn scan(
    root: &Path,
    output: Option<&Path>,
    generated: &BTreeSet<String>,
) -> Result<BTreeMap<String, Sources>, SpriteToolError> {
    let mut dirs = vec![root.to_owned()];
    let mut result = BTreeMap::<String, Sources>::new();
    while let Some(dir) = dirs.pop() {
        for entry in fs::read_dir(&dir)? {
            let entry = entry?;
            let path = entry.path();
            let kind = entry.file_type()?;
            if kind.is_dir() && !output.is_some_and(|out| nara_core::vfs::same_path(out, &path)) {
                dirs.push(path);
                continue;
            }
            if !kind.is_file()
                || !path
                    .extension()
                    .is_some_and(|x| x.eq_ignore_ascii_case("png"))
            {
                continue;
            }
            let relative = path
                .strip_prefix(root)
                .map_err(|_| invalid("unexpected sprite path"))?
                .with_extension("");
            let key = relative
                .to_str()
                .ok_or_else(|| invalid("sprite names must be UTF-8"))?
                .replace('\\', "/");
            if dir == root
                && entry
                    .file_name()
                    .to_str()
                    .is_some_and(|name| generated.contains(name))
            {
                continue;
            }
            let (name, channel) = ["normal", "emissive", "orm", "roughness"]
                .into_iter()
                .find_map(|map| {
                    key.strip_suffix(&format!("_{map}"))
                        .map(|base| (base, Some(map)))
                })
                .unwrap_or((&key, None));
            let group = result.entry(name.to_owned()).or_default();
            let old = if let Some(map) = channel {
                group.maps.insert(map, path)
            } else {
                group.albedo.replace(path)
            };
            if old.is_some() {
                return Err(invalid("duplicate sprite or companion name"));
            }
        }
    }
    Ok(result)
}

fn inputs(
    sources: BTreeMap<String, Sources>,
    request: &SpriteAtlasRequest,
    hygiene: &mut Vec<AtlasHygieneIssue>,
) -> Result<Vec<PbrSpriteAtlasInput>, SpriteToolError> {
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
        let image = read_png(&source)?;
        let size = image.extent();
        if u64::from(size.width.max(size.height))
            + 2 * (u64::from(request.padding) + u64::from(request.extrude))
            > u64::from(request.max_page_size)
        {
            let mut error = issue(
                "oversized_page",
                &name,
                "sprite including border exceeds the requested page size",
            );
            error.severity = "error".into();
            return Err(SpriteToolError::Oversized(error));
        }
        let mut item = PbrSpriteAtlasInput::new(SpriteAtlasInput::new(
            &name,
            size.width,
            size.height,
            image.pixels().to_vec(),
        ));
        if dirty_edges(&item.albedo) {
            hygiene.push(issue(
                "alpha_bleed_risk",
                &name,
                "transparent pixels have different RGB from adjacent visible pixels",
            ));
        }
        for (role, path) in group.maps {
            let map = read_png(&path)?;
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
    let root = request.source_dir.canonicalize()?;
    let output = nara_core::fs::journal::optional_not_found(request.output_dir.canonicalize())?;
    let same_dir = output
        .as_ref()
        .is_some_and(|out| nara_core::vfs::same_path(out, &root));
    let generated = if same_dir {
        // An interrupted publication may have withdrawn the old manifest.
        publish::recover_before_scan(&root, request.dry_run)?;
        generated_pages(&root, stem)?
    } else {
        BTreeSet::new()
    };
    let sources = scan(&root, output.as_deref(), &generated)?;
    let inputs = inputs(sources, request, &mut hygiene)?;
    let side = request.max_page_size.min(8192);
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
            if same_dir && !generated.contains(&filename) && root.join(&filename).try_exists()? {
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
    if !request.dry_run {
        files.push((
            request.output_dir.join(format!("{stem}.json")),
            manifest.as_bytes().to_vec(),
        ));
        publish(&files, request.overwrite)?;
    }
    Ok(SpriteAtlasReport {
        pages,
        frames,
        hygiene,
        manifest,
    })
}
