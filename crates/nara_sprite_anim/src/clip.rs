use std::{collections::BTreeMap, sync::Arc, time::Duration};

use nara_core::Vec2;

use crate::TextureRegion;
use nara_reflect::SchemaValue;
use thiserror::Error;

/// Maximum number of named clips in one animation set.
pub const MAX_CLIPS: usize = 256;
/// Maximum number of frames in one clip.
pub const MAX_FRAMES_PER_CLIP: usize = 256;
/// Maximum aggregate number of frames in one animation set.
pub const MAX_TOTAL_FRAMES: usize = 16_384;
/// Bound socket expansion even when many frames share a layout or Aseprite slice.
pub const MAX_TOTAL_SOCKETS: usize = MAX_TOTAL_FRAMES * 8;
/// Maximum byte length of a UTF-8 clip name.
pub const MAX_CLIP_NAME_BYTES: usize = 64;
/// Maximum UTF-8 byte length of an optional frame marker.
pub const MAX_FRAME_MARKER_BYTES: usize = 64;
/// Maximum frame markers sent by an animator per update or fixed tick.
pub const MAX_MARKERS_PER_STEP: usize = 1024;

/// Behavior at and after the clip's total duration.
#[derive(Debug, Clone, Copy, PartialEq, Eq, SchemaValue)]
#[cfg_attr(
    any(feature = "serde", feature = "authoring"),
    derive(serde::Serialize, serde::Deserialize)
)]
pub enum PlaybackMode {
    /// Repeat forever; the exact end of each cycle samples the first frame.
    #[schema(discriminant = 0)]
    Loop,
    /// Hold the last frame and report completion at the exact end of the clip.
    #[schema(discriminant = 1)]
    Once,
    /// Repeat forward and backward, giving each endpoint one frame duration per cycle.
    #[schema(discriminant = 2)]
    PingPong,
}

/// Rejection of sprite animation data during construction.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum ClipError {
    /// A region is non-finite, empty, or outside the normalized image bounds.
    #[error("frame region must be finite, have positive size, and remain within [0, 1]")]
    InvalidRegion,
    #[error("invalid canvas, trim rectangle, pivot or sockets")]
    InvalidLayout,
    /// A frame has no duration.
    #[error("frame duration must be greater than zero")]
    ZeroFrameDuration,
    /// A frame or cumulative clip duration exceeds the supported nanosecond range.
    #[error("frame and total clip durations must fit in u64 nanoseconds")]
    DurationOverflow,
    /// A frame marker is empty or exceeds its byte limit.
    #[error("frame markers must contain 1 to {MAX_FRAME_MARKER_BYTES} UTF-8 bytes")]
    InvalidFrameMarker,
    /// Sampling requires at least one frame.
    #[error("a clip must contain at least one frame")]
    EmptyClip,
    /// A clip exceeds the frame limit.
    #[error("a clip may contain at most {MAX_FRAMES_PER_CLIP} frames")]
    TooManyFrames,
    /// A set exceeds the named clip limit.
    #[error("an animation set may contain at most {MAX_CLIPS} clips")]
    TooManyClips,
    /// A set exceeds the aggregate frame limit.
    #[error("an animation set may contain at most {MAX_TOTAL_FRAMES} total frames")]
    TooManyTotalFrames,
    /// A name is empty, too long, or contains unsupported characters.
    #[error("invalid clip name or length outside 1..={MAX_CLIP_NAME_BYTES} UTF-8 bytes")]
    InvalidClipName,
    /// A set contains the same name more than once.
    #[error("duplicate clip name: {0}")]
    DuplicateClipName(String),
}

/// Original top-left, Y-down canvas pixels. Socket positions and pivot are absolute
/// canvas points, independent of atlas packing. The sprite size spans the full canvas.
#[derive(Debug, Clone, PartialEq)]
#[cfg_attr(
    feature = "authoring",
    derive(serde::Serialize, serde::Deserialize),
    serde(default)
)]
pub struct FrameLayout {
    pub source_size: [u32; 2],
    pub sprite_source_offset: [u32; 2],
    pub trimmed_size: [u32; 2],
    pub pivot: Option<[f32; 2]>,
    #[cfg_attr(
        feature = "authoring",
        serde(deserialize_with = "crate::source::read_sockets")
    )]
    pub sockets: BTreeMap<String, [f32; 2]>,
}

impl Default for FrameLayout {
    fn default() -> Self {
        Self {
            source_size: [1, 1],
            sprite_source_offset: [0, 0],
            trimmed_size: [1, 1],
            pivot: None,
            sockets: BTreeMap::new(),
        }
    }
}

impl FrameLayout {
    fn validate(&self) -> Result<(), ClipError> {
        let invalid = (0..2).any(|i| {
            let size = self.trimmed_size[i];
            size == 0
                || size > self.source_size[i]
                || self.sprite_source_offset[i] > self.source_size[i] - size
        });
        if invalid
            || self.sockets.len() > 128
            || self.sockets.keys().any(|s| s.is_empty() || s.len() > 256)
            || self
                .pivot
                .iter()
                .chain(self.sockets.values())
                .flatten()
                .any(|v| !v.is_finite())
        {
            return Err(ClipError::InvalidLayout);
        }
        Ok(())
    }

    #[must_use]
    pub fn canvas(&self) -> Vec2 {
        Vec2::new(self.source_size[0] as f32, self.source_size[1] as f32)
    }

    #[must_use]
    pub fn extent(&self) -> Vec2 {
        Vec2::new(self.trimmed_size[0] as f32, self.trimmed_size[1] as f32)
    }

    /// Convert an exported point to local coordinates relative to the sprite origin.
    #[must_use]
    pub fn local_point(&self, point: Vec2, size: Vec2, anchor: Vec2, x: bool, y: bool) -> Vec2 {
        let canvas = self.canvas();
        let mirror = Vec2::new(if x { -1.0 } else { 1.0 }, if y { 1.0 } else { -1.0 });
        let scale = size / canvas;
        match self.pivot {
            Some(pivot) => (point - Vec2::from_array(pivot)) * mirror * scale,
            None => (point - canvas * 0.5) * mirror * scale - anchor * size,
        }
    }
}

/// One normalized texture region with a strictly positive duration and an optional marker.
#[derive(Debug, Clone, PartialEq)]
pub struct Frame {
    region: TextureRegion,
    duration_ns: u64,
    event: Option<Arc<str>>,
    layout: Option<Arc<FrameLayout>>,
}

impl Frame {
    /// Admits a finite, nonempty UV rectangle and a positive duration fitting in u64 nanoseconds.
    pub fn new(region: TextureRegion, duration: Duration) -> Result<Self, ClipError> {
        if !region.is_valid_uv() {
            return Err(ClipError::InvalidRegion);
        }
        let duration_ns = Self::checked_duration(duration)?;
        Ok(Self {
            region,
            duration_ns,
            event: None,
            layout: None,
        })
    }

    fn checked_duration(duration: Duration) -> Result<u64, ClipError> {
        if duration.is_zero() {
            return Err(ClipError::ZeroFrameDuration);
        }
        u64::try_from(duration.as_nanos()).map_err(|_| ClipError::DurationOverflow)
    }

    pub fn with_duration(mut self, duration: Duration) -> Result<Self, ClipError> {
        self.duration_ns = Self::checked_duration(duration)?;
        Ok(self)
    }
    pub fn with_region(mut self, region: TextureRegion) -> Result<Self, ClipError> {
        if !region.is_valid_uv() {
            return Err(ClipError::InvalidRegion);
        }
        self.region = region;
        Ok(self)
    }
    pub fn with_optional_event(self, event: Option<&str>) -> Result<Self, ClipError> {
        match event {
            Some(value) => self.with_event(value),
            None => Ok(self.clear_event()),
        }
    }
    #[must_use]
    pub fn clear_event(mut self) -> Self {
        self.event = None;
        self
    }
    pub fn with_layout(self, layout: FrameLayout) -> Result<Self, ClipError> {
        self.with_shared_layout(Some(Arc::new(layout)))
    }
    pub fn with_shared_layout(
        mut self,
        layout: Option<Arc<FrameLayout>>,
    ) -> Result<Self, ClipError> {
        if let Some(layout) = &layout {
            layout.validate()?;
        }
        self.layout = layout;
        Ok(self)
    }

    #[must_use]
    pub fn layout(&self) -> Option<&Arc<FrameLayout>> {
        self.layout.as_ref()
    }

    /// Attaches a marker sent each time an animator enters this frame.
    pub fn with_event(mut self, event: impl AsRef<str>) -> Result<Self, ClipError> {
        let event = event.as_ref();
        if event.is_empty() || event.len() > MAX_FRAME_MARKER_BYTES {
            return Err(ClipError::InvalidFrameMarker);
        }
        self.event = Some(Arc::from(event));
        Ok(self)
    }

    /// Returns the normalized region without binding an image or sprite.
    #[must_use]
    pub const fn region(&self) -> TextureRegion {
        self.region
    }

    #[must_use]
    pub const fn duration(&self) -> Duration {
        Duration::from_nanos(self.duration_ns)
    }

    #[must_use]
    pub fn event(&self) -> Option<&str> {
        self.event.as_deref()
    }
}

/// An immutable, nonempty sequence of independently timed sprite frames.
#[derive(Debug, Clone, PartialEq)]
pub struct Clip {
    mode: PlaybackMode,
    frames: Box<[Frame]>,
    frame_ends_ns: Box<[u64]>,
    duration_ns: u64,
    period_ns: u128,
    markers: Box<[(u128, usize)]>,
}

impl Clip {
    /// Admits at most [`MAX_FRAMES_PER_CLIP`] frames with a total fitting in u64 nanoseconds.
    ///
    /// The iterator is consumed only up to the first rejected frame or the supported limit
    /// plus one; its size hint does not control allocation.
    pub fn new(
        mode: PlaybackMode,
        frames: impl IntoIterator<Item = Frame>,
    ) -> Result<Self, ClipError> {
        let mut admitted = Vec::new();
        let mut frame_ends_ns = Vec::new();
        let mut markers = Vec::new();
        let mut duration_ns = 0_u64;
        for frame in frames {
            if admitted.len() == MAX_FRAMES_PER_CLIP {
                return Err(ClipError::TooManyFrames);
            }
            if frame.event.is_some() {
                markers.push((u128::from(duration_ns), admitted.len()));
            }
            duration_ns = duration_ns
                .checked_add(frame.duration_ns)
                .ok_or(ClipError::DurationOverflow)?;
            admitted.push(frame);
            frame_ends_ns.push(duration_ns);
        }
        if admitted.is_empty() {
            return Err(ClipError::EmptyClip);
        }
        let mut period_ns = u128::from(duration_ns);
        if let (PlaybackMode::PingPong, [_, middle @ .., _]) = (mode, admitted.as_slice()) {
            for (index, frame) in middle.iter().enumerate().rev() {
                if frame.event.is_some() {
                    markers.push((period_ns, index + 1));
                }
                period_ns += u128::from(frame.duration_ns);
            }
        }
        Ok(Self {
            mode,
            frames: admitted.into_boxed_slice(),
            frame_ends_ns: frame_ends_ns.into_boxed_slice(),
            duration_ns,
            period_ns,
            markers: markers.into_boxed_slice(),
        })
    }

    #[must_use]
    pub const fn mode(&self) -> PlaybackMode {
        self.mode
    }

    #[must_use]
    pub fn frames(&self) -> &[Frame] {
        &self.frames
    }

    /// Total duration of one forward traversal of the authored frames.
    #[must_use]
    pub const fn duration(&self) -> Duration {
        Duration::from_nanos(self.duration_ns)
    }

    /// Duration of a playback cycle, including only the interior frames on the return leg.
    #[must_use]
    pub fn period(&self) -> Duration {
        Duration::new(
            (self.period_ns / 1_000_000_000) as u64,
            (self.period_ns % 1_000_000_000) as u32,
        )
    }

    /// Maps playback time onto the forward timeline for scrubbing and drawing a playhead.
    #[must_use]
    pub fn forward_time(&self, elapsed: Duration) -> Duration {
        if self.mode == PlaybackMode::Once {
            return elapsed.min(self.duration());
        }
        let mut phase_ns = elapsed.as_nanos() % self.period_ns;
        if phase_ns >= u128::from(self.duration_ns) {
            // Mirror the interior frames. Subtract one nanosecond to keep starts inclusive.
            let last_start = u128::from(self.frame_ends_ns[self.frames.len() - 2]);
            phase_ns = last_start - 1 - (phase_ns - u128::from(self.duration_ns));
        }
        Duration::from_nanos(phase_ns as u64)
    }

    /// Samples caller-owned elapsed time without allocation or frame validation.
    ///
    /// Each frame owns its start boundary and excludes its end. Looping wraps to frame zero at
    /// the exact clip end. Ping-pong repeats the forward traversal followed by the interior
    /// frames in reverse order. Once playback holds the last frame and reports `finished` from
    /// the exact clip end onward, including arbitrarily large times.
    #[must_use]
    pub fn sample(&self, elapsed: Duration) -> FrameSample {
        let finished = self.mode == PlaybackMode::Once && elapsed >= self.duration();
        let index = if finished {
            self.frames.len() - 1
        } else {
            let phase_ns = self.forward_time(elapsed).as_nanos();
            self.frame_ends_ns
                .partition_point(|end| u128::from(*end) <= phase_ns)
        };
        FrameSample {
            index,
            region: self.frames[index].region,
            finished,
        }
    }

    pub fn visit_markers(
        &self,
        previous: Option<Duration>,
        elapsed: Duration,
        mut visit: impl FnMut(&str),
    ) {
        self.visit_shared(previous, elapsed, MAX_MARKERS_PER_STEP, |marker| {
            visit(marker)
        });
    }
    pub(crate) fn visit_shared(
        &self,
        previous: Option<Duration>,
        elapsed: Duration,
        limit: usize,
        mut visit: impl FnMut(&Arc<str>),
    ) -> bool {
        if self.markers.is_empty() {
            return false;
        }
        let repeats = self.mode != PlaybackMode::Once;
        let (mut cycle_start, mut index) = previous.map_or((0, 0), |previous| {
            let previous_ns = previous.as_nanos();
            let phase = if repeats {
                previous_ns % self.period_ns
            } else {
                previous_ns
            };
            let index = self.markers.partition_point(|(start, _)| *start <= phase);
            (previous_ns - phase, index)
        });
        let elapsed_ns = elapsed.as_nanos();
        for emitted in 0..=limit {
            if index == self.markers.len() {
                if !repeats {
                    break;
                }
                cycle_start += self.period_ns;
                index = 0;
            }
            let (start, frame) = self.markers[index];
            if cycle_start + start > elapsed_ns {
                break;
            }
            if emitted == limit {
                return true;
            }
            if let Some(marker) = &self.frames[frame].event {
                visit(marker);
            }
            index += 1;
        }
        false
    }
}

/// A sampled frame, ready for the caller to apply to its own sprite.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct FrameSample {
    /// Index into the clip's authored frame sequence.
    pub index: usize,
    /// Normalized UV region; image ownership remains with the sprite.
    pub region: TextureRegion,
    /// True only for Once playback at or after the total clip duration.
    pub finished: bool,
}

/// Named sprite clips for a game animation.
///
/// Names are case-sensitive UTF-8 keys bounded by MAX_CLIP_NAME_BYTES. ASCII keys
/// allow letters, digits, underscores, periods and hyphens. Non-ASCII characters
/// retain their original spelling, excluding controls and whitespace.
#[derive(Debug, Clone, PartialEq)]
pub struct SpriteAnimationSet {
    clips: Box<[(Arc<str>, Clip)]>,
}

impl SpriteAnimationSet {
    /// Admits the clip count, names, uniqueness, and aggregate frame count once.
    ///
    /// Individual frames and clips have already been admitted by their constructors.
    pub fn new(clips: impl IntoIterator<Item = (String, Clip)>) -> Result<Self, ClipError> {
        let mut admitted = Vec::new();
        let mut total_frames = 0;
        let mut sockets = 0;
        let mut names = std::collections::HashSet::<Arc<str>>::new();
        for (name, mut clip) in clips {
            if admitted.len() == MAX_CLIPS {
                return Err(ClipError::TooManyClips);
            }
            if name.is_empty()
                || name.len() > MAX_CLIP_NAME_BYTES
                || !name.chars().all(|ch| {
                    if ch.is_ascii() {
                        ch.is_ascii_alphanumeric() || matches!(ch, '_' | '.' | '-')
                    } else {
                        !ch.is_control() && !ch.is_whitespace()
                    }
                })
            {
                return Err(ClipError::InvalidClipName);
            }
            total_frames += clip.frames.len();
            if total_frames > MAX_TOTAL_FRAMES {
                return Err(ClipError::TooManyTotalFrames);
            }
            sockets += clip
                .frames()
                .iter()
                .filter_map(Frame::layout)
                .map(|l| l.sockets.len())
                .sum::<usize>();
            if sockets > MAX_TOTAL_SOCKETS {
                return Err(ClipError::InvalidLayout);
            }
            let mut intern = |s: &mut Arc<str>| {
                if let Some(old) = names.get(s) {
                    *s = old.clone();
                } else {
                    names.insert(s.clone());
                }
            };
            let mut name: Arc<str> = name.into();
            intern(&mut name);
            for frame in &mut clip.frames {
                if let Some(event) = &mut frame.event {
                    intern(event);
                }
            }
            admitted.push((name, clip));
        }
        admitted.sort_unstable_by(|(left, _), (right, _)| left.cmp(right));
        for pair in admitted.windows(2) {
            if pair[0].0 == pair[1].0 {
                return Err(ClipError::DuplicateClipName(pair[0].0.to_string()));
            }
        }
        Ok(Self {
            clips: admitted.into_boxed_slice(),
        })
    }

    #[must_use]
    pub fn get(&self, name: &str) -> Option<&Clip> {
        self.entry(name).map(|(_, clip)| clip)
    }
    pub(crate) fn entry(&self, name: &str) -> Option<&(Arc<str>, Clip)> {
        self.clips
            .binary_search_by(|(candidate, _)| candidate.as_ref().cmp(name))
            .ok()
            .map(|index| &self.clips[index])
    }

    /// Borrows all named clips in ascending name order without allocation.
    pub fn clips(&self) -> impl ExactSizeIterator<Item = (&str, &Clip)> {
        self.clips.iter().map(|(name, clip)| (name.as_ref(), clip))
    }
}
