use std::{collections::TryReserveError, time::Duration};

use nara_core::{AssetId, EntityUuid, Vec2};
use thiserror::Error;

use super::{
    Clip, ClipError, Frame, MAX_CLIP_NAME_BYTES, MAX_CLIPS, MAX_FRAME_MARKER_BYTES,
    MAX_FRAMES_PER_CLIP, MAX_TOTAL_FRAMES, PlaybackMode, SpriteAnimationSet,
};
use crate::TextureRegion;

pub use nara_asset_core::MAX_SPRITE_ANIMATION_SOURCE_BYTES;

/// Validates a scene entity's clip reference against its loaded or staged animation set.
pub fn validate_sprite_animation_clip(
    entity: EntityUuid,
    set_id: AssetId,
    clip: &str,
    set: Option<&SpriteAnimationSet>,
) -> Result<(), SpriteAnimationReferenceError> {
    if clip.is_empty() {
        return Err(SpriteAnimationReferenceError::EmptyClip { entity, set_id });
    }
    let set = set.ok_or_else(|| SpriteAnimationReferenceError::MissingSet {
        entity,
        set_id,
        clip: clip.to_owned(),
    })?;
    if set.get(clip).is_none() {
        return Err(SpriteAnimationReferenceError::UnknownClip {
            entity,
            set_id,
            clip: clip.to_owned(),
        });
    }
    Ok(())
}

/// A scene entity refers to an unavailable sprite animation clip.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum SpriteAnimationReferenceError {
    #[error("entity {entity} references an empty clip (\"\") in sprite animation set '{set_id}'")]
    EmptyClip { entity: EntityUuid, set_id: AssetId },
    #[error(
        "entity {entity} references clip {clip:?} in unavailable sprite animation set '{set_id}'"
    )]
    MissingSet {
        entity: EntityUuid,
        set_id: AssetId,
        clip: String,
    },
    #[error("entity {entity} references unknown clip {clip:?} in sprite animation set '{set_id}'")]
    UnknownClip {
        entity: EntityUuid,
        set_id: AssetId,
        clip: String,
    },
}

const MAGIC: &[u8; 4] = b"NSAN";
const VERSION: u16 = 1;
const LAYOUT_VERSION: u16 = 2;
const HEADER_BYTES: usize = 8;
const CLIP_HEADER_BYTES: usize = 4;
const FRAME_BYTES: usize = 25;
// Six u32 dimensions, pivot flag, socket count, optional pivot and length-prefixed sockets.
const LAYOUT_BYTES: usize = 26;
const POINT_BYTES: usize = 8;
const MAX_COOKED_BYTES: usize = HEADER_BYTES
    + MAX_CLIPS * (CLIP_HEADER_BYTES + MAX_CLIP_NAME_BYTES)
    + MAX_TOTAL_FRAMES * (FRAME_BYTES + MAX_FRAME_MARKER_BYTES + 1 + LAYOUT_BYTES + POINT_BYTES)
    + super::MAX_TOTAL_SOCKETS * (2 + 256 + POINT_BYTES);

impl SpriteAnimationSet {
    /// Emits v1 unchanged for ordinary clips. NSAN v2 adds a layout flag to every
    /// frame, followed when present by canvas, trim, pivot and sorted sockets.
    /// Encodes deterministic NSAN bytes with clips in ascending name order.
    ///
    /// The header is `NSAN`, version `u16`, and clip count `u16`. Each clip contains a
    /// length-prefixed name, a mode byte (0 loop, 1 once, 2 ping-pong), and a `u16` frame
    /// count. Each frame contains four `f32` values (UV min x/y and size x/y), a `u64`
    /// duration in nanoseconds, and a length-prefixed marker. Text uses a `u8` byte length
    /// followed by UTF-8 bytes. A zero marker length represents an absent marker. Numbers
    /// use little-endian encoding.
    pub fn encode_cooked(&self) -> Result<Vec<u8>, SpriteAnimationAssetError> {
        let has_layouts = self
            .clips()
            .any(|(_, clip)| clip.frames().iter().any(|f| f.layout().is_some()));
        let clip_bytes = self
            .clips()
            .map(|(name, clip)| {
                CLIP_HEADER_BYTES
                    + name.len()
                    + clip
                        .frames()
                        .iter()
                        .map(|frame| {
                            let layout_bytes = frame.layout().map_or(0, |layout| {
                                LAYOUT_BYTES
                                    + usize::from(layout.pivot.is_some()) * POINT_BYTES
                                    + layout
                                        .sockets
                                        .keys()
                                        .map(|key| 2 + key.len() + POINT_BYTES)
                                        .sum::<usize>()
                            });
                            FRAME_BYTES
                                + frame.event().map_or(0, str::len)
                                + usize::from(has_layouts)
                                + layout_bytes
                        })
                        .sum::<usize>()
            })
            .sum::<usize>();
        let mut bytes = Vec::new();
        bytes.try_reserve_exact(HEADER_BYTES + clip_bytes)?;
        bytes.extend_from_slice(MAGIC);
        let version = if has_layouts { LAYOUT_VERSION } else { VERSION };
        bytes.extend_from_slice(&version.to_le_bytes());
        bytes.extend_from_slice(&(self.clips().len() as u16).to_le_bytes());
        for (name, clip) in self.clips() {
            write_text(&mut bytes, name);
            bytes.push(match clip.mode() {
                PlaybackMode::Loop => 0,
                PlaybackMode::Once => 1,
                PlaybackMode::PingPong => 2,
            });
            bytes.extend_from_slice(&(clip.frames().len() as u16).to_le_bytes());
            for frame in clip.frames() {
                let region = frame.region();
                for value in [region.min.x, region.min.y, region.size.x, region.size.y] {
                    bytes.extend_from_slice(&value.to_le_bytes());
                }
                bytes.extend_from_slice(&(frame.duration().as_nanos() as u64).to_le_bytes());
                write_text(&mut bytes, frame.event().unwrap_or_default());
                if has_layouts {
                    bytes.push(u8::from(frame.layout().is_some()));
                    if let Some(layout) = frame.layout() {
                        write_layout(&mut bytes, layout);
                    }
                }
            }
        }
        debug_assert_eq!(bytes.len(), HEADER_BYTES + clip_bytes);
        Ok(bytes)
    }

    /// Decodes NSAN v1 and v2 with bounded record counts and validates the complete payload.
    pub fn from_cooked(mut bytes: &[u8]) -> Result<Self, SpriteAnimationAssetError> {
        if bytes.len() > MAX_COOKED_BYTES {
            return Err(SpriteAnimationAssetError::InvalidCooked(
                "oversized payload",
            ));
        }
        let mut remaining_sockets = super::MAX_TOTAL_SOCKETS;
        if read_field::<4>(&mut bytes)? != *MAGIC {
            return Err(SpriteAnimationAssetError::InvalidCooked("incorrect magic"));
        }
        let version = u16::from_le_bytes(read_field(&mut bytes)?);
        if !matches!(version, VERSION | LAYOUT_VERSION) {
            return Err(SpriteAnimationAssetError::UnsupportedVersion(version));
        }
        let count = usize::from(u16::from_le_bytes(read_field(&mut bytes)?));
        if count > MAX_CLIPS {
            return Err(ClipError::TooManyClips.into());
        }

        let mut clips = Vec::with_capacity(count);
        let mut total_frames = 0;
        let mut previous_name = None;
        for _ in 0..count {
            let name = read_text(&mut bytes, MAX_CLIP_NAME_BYTES)?;
            if previous_name.is_some_and(|previous| previous >= name) {
                return Err(SpriteAnimationAssetError::InvalidCooked(
                    "clip names must be strictly ascending",
                ));
            }
            previous_name = Some(name);
            let mode = match read_field::<1>(&mut bytes)? {
                [0] => PlaybackMode::Loop,
                [1] => PlaybackMode::Once,
                [2] => PlaybackMode::PingPong,
                [_] => return Err(SpriteAnimationAssetError::InvalidCooked("unknown mode")),
            };
            let frame_count = usize::from(u16::from_le_bytes(read_field(&mut bytes)?));
            if frame_count > MAX_FRAMES_PER_CLIP {
                return Err(ClipError::TooManyFrames.into());
            }
            total_frames += frame_count;
            if total_frames > MAX_TOTAL_FRAMES {
                return Err(ClipError::TooManyTotalFrames.into());
            }
            let mut frames = Vec::with_capacity(frame_count);
            for _ in 0..frame_count {
                let mut frame = read_frame(&mut bytes)?;
                if version == LAYOUT_VERSION && read_flag(&mut bytes)? {
                    let layout = read_layout(&mut bytes)?;
                    remaining_sockets = remaining_sockets
                        .checked_sub(layout.sockets.len())
                        .ok_or(ClipError::InvalidLayout)?;
                    frame = frame.with_layout(layout)?;
                }
                frames.push(frame);
            }
            clips.push((name.to_owned(), Clip::new(mode, frames)?));
        }
        if !bytes.is_empty() {
            return Err(SpriteAnimationAssetError::InvalidCooked("trailing bytes"));
        }
        Ok(Self::new(clips)?)
    }
}

fn write_layout(bytes: &mut Vec<u8>, layout: &super::FrameLayout) {
    for pair in [
        layout.source_size,
        layout.sprite_source_offset,
        layout.trimmed_size,
    ] {
        for value in pair {
            bytes.extend_from_slice(&value.to_le_bytes());
        }
    }
    bytes.push(u8::from(layout.pivot.is_some()));
    if let Some(point) = layout.pivot {
        for v in point {
            bytes.extend_from_slice(&v.to_le_bytes());
        }
    }
    bytes.push(layout.sockets.len() as u8);
    for (name, point) in &layout.sockets {
        bytes.extend_from_slice(&(name.len() as u16).to_le_bytes());
        bytes.extend_from_slice(name.as_bytes());
        for v in point {
            bytes.extend_from_slice(&v.to_le_bytes());
        }
    }
}

fn read_flag(bytes: &mut &[u8]) -> Result<bool, SpriteAnimationAssetError> {
    match read_field::<1>(bytes)? {
        [0] => Ok(false),
        [1] => Ok(true),
        _ => Err(ClipError::InvalidLayout.into()),
    }
}

fn read_layout(bytes: &mut &[u8]) -> Result<super::FrameLayout, SpriteAnimationAssetError> {
    fn pair(bytes: &mut &[u8]) -> Result<[u32; 2], SpriteAnimationAssetError> {
        Ok([
            u32::from_le_bytes(read_field(bytes)?),
            u32::from_le_bytes(read_field(bytes)?),
        ])
    }
    let mut layout = super::FrameLayout {
        source_size: pair(bytes)?,
        sprite_source_offset: pair(bytes)?,
        trimmed_size: pair(bytes)?,
        pivot: if read_flag(bytes)? {
            Some(read_vec2(bytes)?.to_array())
        } else {
            None
        },
        sockets: Default::default(),
    };
    let [count] = read_field::<1>(bytes)?;
    if count > 128 {
        return Err(ClipError::InvalidLayout.into());
    }
    for _ in 0..count {
        let len = usize::from(u16::from_le_bytes(read_field(bytes)?));
        if !(1..=256).contains(&len) {
            return Err(ClipError::InvalidLayout.into());
        }
        let (name, rest) = bytes
            .split_at_checked(len)
            .ok_or(ClipError::InvalidLayout)?;
        let name = std::str::from_utf8(name).map_err(|_| ClipError::InvalidLayout)?;
        *bytes = rest;
        if layout
            .sockets
            .last_key_value()
            .is_some_and(|(old, _)| old.as_str() >= name)
        {
            return Err(ClipError::InvalidLayout.into());
        }
        layout
            .sockets
            .insert(name.to_owned(), read_vec2(bytes)?.to_array());
    }
    Ok(layout)
}

fn read_frame(bytes: &mut &[u8]) -> Result<Frame, SpriteAnimationAssetError> {
    let min = read_vec2(bytes)?;
    let size = read_vec2(bytes)?;
    let duration = Duration::from_nanos(u64::from_le_bytes(read_field(bytes)?));
    let frame = Frame::new(TextureRegion::new(min, size), duration)?;
    let event = read_text(bytes, MAX_FRAME_MARKER_BYTES)?;
    if event.is_empty() {
        Ok(frame)
    } else {
        Ok(frame.with_event(event)?)
    }
}

fn read_vec2(bytes: &mut &[u8]) -> Result<Vec2, SpriteAnimationAssetError> {
    Ok(Vec2::new(
        f32::from_le_bytes(read_field(bytes)?),
        f32::from_le_bytes(read_field(bytes)?),
    ))
}

fn read_field<const N: usize>(bytes: &mut &[u8]) -> Result<[u8; N], SpriteAnimationAssetError> {
    let (field, rest) = bytes
        .split_first_chunk::<N>()
        .ok_or(SpriteAnimationAssetError::InvalidCooked("truncated field"))?;
    *bytes = rest;
    Ok(*field)
}

fn read_text<'a>(
    bytes: &mut &'a [u8],
    max_len: usize,
) -> Result<&'a str, SpriteAnimationAssetError> {
    let [len] = read_field::<1>(bytes)?;
    let len = usize::from(len);
    if len > max_len {
        return Err(SpriteAnimationAssetError::InvalidCooked(
            "text field exceeds its limit",
        ));
    }
    let (text, rest) = bytes
        .split_at_checked(len)
        .ok_or(SpriteAnimationAssetError::InvalidCooked("truncated text"))?;
    *bytes = rest;
    std::str::from_utf8(text).map_err(|_| SpriteAnimationAssetError::InvalidCooked("invalid UTF-8"))
}

fn write_text(bytes: &mut Vec<u8>, text: &str) {
    bytes.push(text.len() as u8);
    bytes.extend_from_slice(text.as_bytes());
}

/// Invalid sprite animation source, cooked data, or clip contents.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum SpriteAnimationAssetError {
    #[error(transparent)]
    Clip(#[from] ClipError),
    #[error("invalid cooked sprite animation: {0}")]
    InvalidCooked(&'static str),
    #[error("unsupported NSAN version {0}")]
    UnsupportedVersion(u16),
    #[error("sprite animation source exceeds {MAX_SPRITE_ANIMATION_SOURCE_BYTES} bytes")]
    SourceTooLarge,
    #[cfg(feature = "authoring")]
    #[error("sprite animation source is not UTF-8")]
    SourceUtf8(#[source] std::str::Utf8Error),
    #[cfg(feature = "authoring")]
    #[error(transparent)]
    Ron(#[from] ron::error::SpannedError),
    #[cfg(feature = "authoring")]
    #[error(transparent)]
    RonSerialize(#[from] ron::Error),
    #[error("could not allocate cooked sprite animation: {0}")]
    Allocation(#[from] TryReserveError),
}
