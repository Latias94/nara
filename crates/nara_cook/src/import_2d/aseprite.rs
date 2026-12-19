use super::{Import2dError, Invalid, dimensions, parse};
use nara_core::Vec2;
use nara_render_data::{
    TextureRegion,
    animation::{Clip, ClipError, Frame, MAX_FRAMES_PER_CLIP, PlaybackMode, SpriteAnimationSet},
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
    tags: Vec<Tag>,
    #[serde(default)]
    slices: Vec<Slice>,
}

#[derive(Deserialize)]
struct Size {
    w: u32,
    h: u32,
}

#[derive(Deserialize)]
struct Bounds {
    x: u32,
    y: u32,
    w: u32,
    h: u32,
}

#[derive(Deserialize)]
struct RawFrame {
    #[serde(default)]
    filename: String,
    frame: Bounds,
    duration: u32,
    #[serde(default)]
    rotated: bool,
}

#[derive(Deserialize)]
struct Tag {
    name: String,
    from: usize,
    to: usize,
    direction: Option<String>,
}

#[derive(Deserialize)]
struct Slice {
    name: String,
    keys: Vec<Key>,
}

#[derive(Deserialize)]
struct Key {
    frame: usize,
    bounds: Bounds,
    pivot: Option<Point>,
}

#[derive(Deserialize)]
struct Point {
    x: i32,
    y: i32,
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
    let Sheet { frames: raw, meta } = parse(bytes)?;
    let Size { w, h } = meta.size;
    dimensions(w, h)?;
    let sheet_size = [w, h];
    if raw.is_empty() {
        return Err(ClipError::EmptyClip.into());
    }
    let mut names = BTreeSet::new();
    let mut frames = Vec::new();
    let mut timed = Vec::new();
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
        timed.push(Frame::new(uv_region, duration)?);
        frames.push(AsepriteFrameInfo {
            name,
            pixel_rect: [r.x, r.y, r.w, r.h],
            uv_region,
            duration,
        });
    }
    let mut clips = Vec::new();
    if meta.tags.is_empty() {
        clips.push(("default".into(), Clip::new(PlaybackMode::Loop, timed)?));
    } else {
        for tag in meta.tags {
            if tag.from > tag.to || tag.to >= frames.len() {
                return Err(Invalid("frame tag range"));
            }
            if tag.to - tag.from >= MAX_FRAMES_PER_CLIP {
                return Err(ClipError::TooManyFrames.into());
            }
            let mut sequence = timed[tag.from..=tag.to].to_vec();
            let mode = match tag.direction.as_deref().unwrap_or("forward") {
                "forward" => PlaybackMode::Loop,
                "pingpong" => PlaybackMode::PingPong,
                "reverse" => {
                    sequence.reverse();
                    PlaybackMode::Loop
                }
                _ => return Err(Invalid("unsupported frame tag direction")),
            };
            clips.push((tag.name, Clip::new(mode, sequence)?));
        }
    }
    let mut slices = Vec::new();
    for slice in meta.slices {
        if slice.name.is_empty() || slice.name.len() > 256 || slice.keys.is_empty() {
            return Err(Invalid("slice name or keys"));
        }
        for key in slice.keys {
            let r = key.bounds;
            dimensions(r.w, r.h)?;
            // Slice bounds are in source sprite space, not packed sheet coordinates.
            if key.frame >= frames.len()
                || r.x > super::MAX_SIDE - r.w
                || r.y > super::MAX_SIDE - r.h
            {
                return Err(Invalid("slice frame or bounds"));
            }
            slices.push(AsepriteSliceInfo {
                name: slice.name.clone(),
                frame: key.frame,
                bounds: [r.x, r.y, r.w, r.h],
                pivot: key.pivot.map(|p| [p.x, p.y]),
            });
        }
    }
    Ok((
        ImportedAsepriteSheet {
            animation: SpriteAnimationSet::new(clips)?,
            frames,
            slices,
            sheet_size,
        },
        meta.image,
    ))
}
