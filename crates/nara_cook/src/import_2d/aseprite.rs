use super::{Import2dError, Invalid, JsonBudget, dimensions};
use nara_core::Vec2;
use nara_sprite_anim::{
    Clip, ClipError, Frame, FrameLayout, MAX_FRAMES_PER_CLIP, PlaybackMode, SpriteAnimationSet,
    TextureRegion,
};
use serde::{
    Deserialize,
    de::{self, MapAccess, SeqAccess, Visitor},
};
use std::{collections::BTreeSet, fmt, time::Duration};

#[derive(Debug)]
pub struct ImportedAsepriteSheet {
    pub animation: SpriteAnimationSet,
    pub frames: Vec<AsepriteFrameInfo>,
    pub slices: Vec<AsepriteSliceInfo>,
    pub sheet_size: [u32; 2],
}

#[derive(Debug)]
pub struct AsepriteFrameInfo {
    pub name: String,
    pub pixel_rect: [u32; 4],
    pub source_size: [u32; 2],
    pub sprite_source_offset: [u32; 2],
    pub uv_region: TextureRegion,
    pub duration: Duration,
}

/// One keyframe of a named slice, with pivot in slice-local pixels.
#[derive(Debug)]
pub struct AsepriteSliceInfo {
    pub name: String,
    pub frame: usize,
    pub bounds: [u32; 4],
    pub pivot: Option<[i32; 2]>,
}

#[derive(Deserialize)]
struct Sheet {
    #[serde(deserialize_with = "read_frames")]
    frames: Vec<RawFrame>,
    meta: Meta,
}

#[derive(Deserialize)]
struct Meta {
    size: Size,
    image: Option<String>,
    #[serde(default, rename = "frameTags")]
    tags: Vec<AsepriteTag>,
    #[serde(default)]
    slices: Vec<Slice>,
}

#[derive(Deserialize)]
struct Size {
    w: u32,
    h: u32,
}

#[derive(Deserialize)]
pub(super) struct Bounds {
    pub(super) x: u32,
    pub(super) y: u32,
    pub(super) w: u32,
    pub(super) h: u32,
}

#[derive(Deserialize)]
struct RawFrame {
    #[serde(default)]
    filename: String,
    frame: Bounds,
    duration: u32,
    #[serde(default)]
    rotated: bool,
    #[serde(default)]
    trimmed: bool,
    #[serde(default, rename = "sourceSize")]
    source_size: Option<Size>,
    #[serde(default, rename = "spriteSourceSize")]
    sprite_source: Option<Bounds>,
}

#[derive(Debug, Deserialize)]
pub struct AsepriteTag {
    pub name: String,
    pub from: usize,
    pub to: usize,
    pub direction: Option<String>,
}

#[derive(Deserialize)]
pub(super) struct Slice {
    pub(super) name: String,
    pub(super) keys: Vec<Key>,
}

#[derive(Deserialize)]
pub(super) struct Key {
    pub(super) frame: usize,
    pub(super) bounds: Bounds,
    pub(super) pivot: Option<Point>,
}

#[derive(Deserialize)]
pub(super) struct Point {
    pub(super) x: i32,
    pub(super) y: i32,
}

// Frame tags index the original export order, even for hash exports.
fn read_frames<'de, D: de::Deserializer<'de>>(d: D) -> Result<Vec<RawFrame>, D::Error> {
    struct Frames;
    impl<'de> Visitor<'de> for Frames {
        type Value = Vec<RawFrame>;
        fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
            f.write_str("a frame map or array")
        }
        fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
            let mut frames = Vec::new();
            while let Some(frame) = seq.next_element()? {
                frames.push(frame);
            }
            Ok(frames)
        }
        fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
            let mut frames = Vec::new();
            while let Some((name, mut frame)) = map.next_entry::<String, RawFrame>()? {
                frame.filename = name;
                frames.push(frame);
            }
            Ok(frames)
        }
    }
    d.deserialize_any(Frames)
}

/// Imports non-rotated Aseprite exports, retaining the original frame order and timing.
pub fn import_aseprite_json(bytes: &[u8]) -> Result<ImportedAsepriteSheet, Import2dError> {
    parse_sheet(bytes).map(|(sheet, _)| sheet)
}

pub(super) fn parse_sheet(
    bytes: &[u8],
) -> Result<(ImportedAsepriteSheet, Option<String>), Import2dError> {
    let Sheet { frames: raw, meta } = JsonBudget {
        bytes: nara_sprite_anim::MAX_SPRITE_ANIMATION_SOURCE_BYTES,
        elements: super::MAX_ELEMENTS * 4,
    }
    .parse(bytes)?;
    let Size { w, h } = meta.size;
    dimensions(w, h)?;
    let sheet_size = [w, h];
    if raw.is_empty() {
        return Err(ClipError::EmptyClip.into());
    }
    let mut names = BTreeSet::new();
    let mut frames = Vec::new();
    let mut timed = Vec::new();
    let mut layouts = Vec::new();
    for (i, item) in raw.into_iter().enumerate() {
        let name = if item.filename.is_empty() {
            i.to_string()
        } else {
            item.filename
        };
        if !names.insert(name.clone()) {
            return Err(Invalid("duplicate frame name"));
        }
        let r = item.frame;
        dimensions(r.w, r.h)?;
        if item.rotated || r.x > w || r.y > h || r.w > w - r.x || r.h > h - r.y {
            return Err(Invalid("rotated or out-of-bounds frame"));
        }
        let vec = |x: u32, y: u32| Vec2::new(x as f32, y as f32);
        let uv_region = TextureRegion::from_pixels(vec(r.x, r.y), vec(r.w, r.h), vec(w, h))
            .ok_or(ClipError::InvalidRegion)?;
        let duration = Duration::from_millis(item.duration.into());
        if item.trimmed && (item.source_size.is_none() || item.sprite_source.is_none()) {
            return Err(Invalid(
                "trimmed frame requires sourceSize and spriteSourceSize",
            ));
        }
        let explicit_canvas = item.source_size.is_some() || item.sprite_source.is_some();
        let canvas = item.source_size.unwrap_or(Size { w: r.w, h: r.h });
        dimensions(canvas.w, canvas.h)?;
        let trim = item.sprite_source.unwrap_or(Bounds {
            x: 0,
            y: 0,
            w: r.w,
            h: r.h,
        });
        if trim.w != r.w
            || trim.h != r.h
            || trim.w > canvas.w
            || trim.h > canvas.h
            || trim.x > canvas.w - trim.w
            || trim.y > canvas.h - trim.h
        {
            return Err(Invalid("invalid Aseprite trim rectangle"));
        }
        let source_size = [canvas.w, canvas.h];
        let sprite_source_offset = [trim.x, trim.y];
        layouts.push((
            explicit_canvas,
            FrameLayout {
                source_size,
                sprite_source_offset,
                trimmed_size: [r.w, r.h],
                ..Default::default()
            },
        ));
        timed.push(Frame::new(uv_region, duration)?);
        frames.push(AsepriteFrameInfo {
            name,
            pixel_rect: [r.x, r.y, r.w, r.h],
            source_size,
            sprite_source_offset,
            uv_region,
            duration,
        });
    }
    let slices = lower_slices(&mut timed, layouts, meta.slices)?;
    Ok((
        ImportedAsepriteSheet {
            animation: lower_tags(timed, &meta.tags)?,
            frames,
            slices,
            sheet_size,
        },
        meta.image,
    ))
}

pub(super) fn lower_slices(
    timed: &mut [Frame],
    mut layouts: Vec<(bool, FrameLayout)>,
    raw_slices: Vec<Slice>,
) -> Result<Vec<AsepriteSliceInfo>, Import2dError> {
    let mut slices = Vec::new();
    let mut slice_names = BTreeSet::new();
    let mut remaining = nara_sprite_anim::MAX_TOTAL_SOCKETS;
    for mut slice in raw_slices {
        if slice.name.is_empty() || slice.name.len() > 256 || slice.keys.is_empty() {
            return Err(Invalid("slice name or keys"));
        }
        if !slice_names.insert(slice.name.clone()) {
            return Err(Invalid("duplicate slice name"));
        }
        slice.keys.sort_by_key(|key| key.frame);
        let mut end = timed.len();
        let mut ranges = Vec::with_capacity(slice.keys.len());
        for key in slice.keys.iter().rev() {
            if key.frame >= end {
                return Err(Invalid("duplicate or out-of-range slice frame"));
            }
            ranges.push(key.frame..end);
            end = key.frame;
        }
        for (key, range) in slice.keys.into_iter().zip(ranges.into_iter().rev()) {
            let r = key.bounds;
            dimensions(r.w, r.h)?;
            // Slice bounds are in source sprite space, not packed sheet coordinates.
            if key.frame >= timed.len()
                || r.x > super::MAX_SIDE - r.w
                || r.y > super::MAX_SIDE - r.h
            {
                return Err(Invalid("slice frame or bounds"));
            }
            let offset = key
                .pivot
                .as_ref()
                .map_or([r.w as f32 * 0.5, r.h as f32 * 0.5], |p| {
                    [p.x as f32, p.y as f32]
                });
            let point = [r.x as f32 + offset[0], r.y as f32 + offset[1]];
            remaining = remaining
                .checked_sub(range.len())
                .ok_or(Invalid("too many expanded sockets"))?;
            for (_, layout) in &mut layouts[range] {
                if layout.sockets.len() >= 128 {
                    return Err(Invalid("too many sockets in one frame"));
                }
                layout.sockets.insert(slice.name.clone(), point);
                if (slice.name.eq_ignore_ascii_case("pivot")
                    || slice.name.eq_ignore_ascii_case("origin"))
                    && layout.pivot.replace(point).is_some()
                {
                    return Err(Invalid("multiple canvas pivots"));
                }
            }
            slices.push(AsepriteSliceInfo {
                name: slice.name.clone(),
                frame: key.frame,
                bounds: [r.x, r.y, r.w, r.h],
                pivot: key.pivot.map(|p| [p.x, p.y]),
            });
        }
    }
    // Keys hold until the next key for that slice. Resolve them in export order
    // before tags reorder, omit or repeat frames. A named pivot/origin slice
    // anchors the canvas. Other slices are sockets at their own pivot or center.
    for (frame, (explicit_canvas, layout)) in timed.iter_mut().zip(layouts) {
        if explicit_canvas || !layout.sockets.is_empty() {
            *frame = frame.clone().with_layout(layout)?;
        }
    }
    Ok(slices)
}

pub(super) fn lower_tags(
    timed: Vec<Frame>,
    tags: &[AsepriteTag],
) -> Result<SpriteAnimationSet, Import2dError> {
    let mut clips = Vec::new();
    if tags.is_empty() {
        clips.push(("default".into(), Clip::new(PlaybackMode::Loop, timed)?));
    } else {
        let mut remaining = super::MAX_TOTAL_FRAMES;
        for tag in tags {
            if tag.from > tag.to || tag.to >= timed.len() {
                return Err(Invalid("frame tag range"));
            }
            if tag.to - tag.from >= MAX_FRAMES_PER_CLIP {
                return Err(ClipError::TooManyFrames.into());
            }
            remaining = remaining
                .checked_sub(tag.to - tag.from + 1)
                .ok_or(ClipError::TooManyTotalFrames)?;
            let mut sequence = timed[tag.from..=tag.to].to_vec();
            let mode = match tag.direction.as_deref().unwrap_or("forward") {
                "forward" => PlaybackMode::Loop,
                "pingpong" => PlaybackMode::PingPong,
                "pingpong_reverse" => {
                    sequence.reverse();
                    PlaybackMode::PingPong
                }
                "reverse" => {
                    sequence.reverse();
                    PlaybackMode::Loop
                }
                _ => return Err(Invalid("unsupported frame tag direction")),
            };
            clips.push((tag.name.clone(), Clip::new(mode, sequence)?));
        }
    }
    Ok(SpriteAnimationSet::new(clips)?)
}
