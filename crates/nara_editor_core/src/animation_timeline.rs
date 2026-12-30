//! Property animation authoring. Only Dopesheet owns the undo and redo history.
use std::{
    path::{Path, PathBuf},
    time::Duration,
};

use dopesheet::{
    DocId, DopesheetWorkspace, FLICKS_PER_SECOND, KeyId, PayloadId, Tick, TickRange, TrackId,
    curve::{EasingDir, EasingKind, EasingSpec, Interpolation, KeyTangent, TangentMode},
    model::{
        CurveKey, CurveTrack, DiscreteTrack, Marker, MarkerTrack, TimelineDoc, TrackFlags,
        TrackKind, TrackProperties,
    },
    transaction::{EditDelta, EditOp},
    view::Viewport2D,
};
pub use nara_animation::{Easing, KeyframeValue, PropertyAnimationClip, PropertyPlaybackMode};
use nara_animation::{PropertyAnimationClipError, PropertyKeyframe, PropertyMarker, PropertyTrack};

mod bindings;
mod curves;
mod edit;
mod interaction;
mod playback;
use bindings::{Binding, hidden_lane};
pub use curves::key_from_channels;
use curves::{channels, curve_key, easing, editable_channels, with_zero_tangents};
pub use interaction::{FrameGrid, KeySelectionEdit, TimelineView};
use playback::{check_time, millis};
pub use playback::{ns_to_tick, tick, tick_to_ns};

#[derive(Debug, thiserror::Error)]
pub enum AnimationTimelineError {
    #[error(transparent)]
    Clip(#[from] PropertyAnimationClipError),
    #[error(transparent)]
    Timeline(#[from] dopesheet::CoreError),
    #[error("animation track {0} does not exist")]
    MissingTrack(usize),
    #[error("key {0} does not exist on this track")]
    MissingKey(usize),
    #[error("marker {0} does not exist")]
    MissingMarker(usize),
    #[error("select an F32 track to insert a scalar key")]
    NotScalar,
    #[error("the key value must match the track type and channel count")]
    InvalidChannels,
    #[error("per-key easing requires an interpolated track without explicit derivatives")]
    FixedInterpolation,
    #[error("time exceeds the Dopesheet tick range")]
    TimeOverflow,
    #[error("multiple keys on this track round to the same Dopesheet tick")]
    TickCollision,
    #[error("select at least one keyframe")]
    EmptySelection,
    #[error("the timeline no longer matches its property bindings")]
    InvalidBinding,
    #[error("the animation path has no filename")]
    MissingFilename,
    #[error("asset changed on disk: {0}. Revert to reload it before saving")]
    ExternalModification(PathBuf),
    #[cfg(any(unix, windows))]
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[cfg(not(any(unix, windows)))]
    #[error("animation disk save is unavailable on this target")]
    DiskSaveUnavailable,
}

use AnimationTimelineError as Error;
type Result<T> = std::result::Result<T, Error>;

#[derive(Debug, Clone, PartialEq)]
pub enum AnimationTimelineCommand {
    SetPlaybackMode(PropertyPlaybackMode),
    SetDurationMs(u64),
    SelectTrack(usize),
    SetPlayheadMs(u64),
    SetPlayhead(Duration),
    EditSelection(KeySelectionEdit),
    InsertAt {
        track_index: usize,
        time: Duration,
    },
    MoveTo {
        track_index: usize,
        key_index: usize,
        time: Duration,
    },
    UpsertScalarKey {
        track_index: usize,
        time_ms: u64,
        value: f32,
        easing: Easing,
    },
    InsertSampledKey {
        track_index: usize,
        time_ms: u64,
    },
    SetKeyValue {
        track_index: usize,
        key_index: usize,
        value: KeyframeValue,
    },
    SetKeyChannel {
        track_index: usize,
        key_index: usize,
        channel: usize,
        value: f32,
    },
    MoveKey {
        track_index: usize,
        key_index: usize,
        time_ms: u64,
    },
    RemoveKey {
        track_index: usize,
        key_index: usize,
    },
    CycleKeyEasing {
        track_index: usize,
        key_index: usize,
    },
    AddMarker {
        time_ms: u64,
        name: String,
    },
    RemoveMarker {
        index: usize,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AnimationTrackSummary {
    pub label: String,
    pub key_count: usize,
    pub scalar: bool,
    pub editable_channels: usize,
    pub editable_easing: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct AnimationKeySummary {
    pub time: Duration,
    pub value: KeyframeValue,
    pub easing: Easing,
    pub explicit_tangents: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AnimationMarkerSummary {
    pub time_ms: u64,
    pub name: String,
}

fn setting_values(clip: &PropertyAnimationClip, selected: Option<usize>) -> [(Tick, PayloadId); 3] {
    [
        (Tick::ZERO, PayloadId(clip.duration().as_nanos() as u64)),
        (Tick::new(1), PayloadId(clip.mode() as u64)),
        (Tick::new(2), PayloadId(selected.unwrap_or_default() as u64)),
    ]
}

fn check_ticks(keys: &[PropertyKeyframe]) -> Result<()> {
    if keys
        .windows(2)
        .any(|pair| tick(pair[0].time) == tick(pair[1].time))
    {
        return Err(Error::TickCollision);
    }
    Ok(())
}

fn marker(value: &PropertyMarker) -> Result<Marker> {
    Ok(Marker::new(
        TickRange::try_new(tick(value.time), Tick::ZERO)?,
        PayloadId(value.time.as_nanos() as u64),
        value.name.clone(),
    ))
}

pub struct AnimationTimelineSession {
    path: PathBuf,
    #[cfg(any(unix, windows))]
    baseline: Option<crate::asset_baseline::AssetBaseline>,
    source: PropertyAnimationClip,
    saved: PropertyAnimationClip,
    current: PropertyAnimationClip,
    dirty: bool,
    workspace: DopesheetWorkspace,
    bindings: Vec<Binding>,
    markers: TrackId,
    settings: TrackId,
    selected: Option<usize>,
    playhead: Duration,
    fresh_key: Option<(usize, usize)>,
}

impl AnimationTimelineSession {
    pub fn new(path: impl Into<PathBuf>, clip: PropertyAnimationClip) -> Result<Self> {
        check_time(clip.duration())?;
        let mut doc = TimelineDoc::new(DocId(1));
        let bindings = clip
            .tracks()
            .iter()
            .map(|track| Binding::build(&mut doc, track))
            .collect::<Result<Vec<_>>>()?;
        let markers = doc.add_track(None, TrackKind::Marker(MarkerTrack::default()))?;
        for value in clip.markers() {
            doc.add_marker(markers, marker(value)?)?;
        }
        // Clip settings and track selection share the curve history. The
        // playhead belongs to the view, even when an edit moves it.
        let mut settings = DiscreteTrack::default();
        for (at, payload) in setting_values(&clip, None) {
            settings.insert_key(at, payload)?;
        }
        let settings = hidden_lane(&mut doc, settings)?;
        Ok(Self {
            path: path.into(),
            #[cfg(any(unix, windows))]
            baseline: None,
            selected: (!bindings.is_empty()).then_some(0),
            playhead: Duration::ZERO,
            fresh_key: None,
            source: clip.clone(),
            saved: clip.clone(),
            current: clip,
            dirty: false,
            workspace: DopesheetWorkspace::from_doc(doc, Viewport2D::default())?,
            bindings,
            markers,
            settings,
        })
    }

    #[cfg(any(unix, windows))]
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref();
        let (baseline, bytes) = crate::asset_baseline::AssetBaseline::read(
            path,
            nara_animation::MAX_PROPERTY_ANIMATION_SOURCE_BYTES,
        )?;
        let text = std::str::from_utf8(&bytes)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
        let mut session = Self::new(path, PropertyAnimationClip::from_ron(text)?)?;
        session.baseline = Some(baseline);
        Ok(session)
    }

    #[cfg(any(unix, windows))]
    pub fn save(&mut self) -> Result<()> {
        let clip = self.to_clip()?;
        let text = clip.to_ron()?;
        crate::asset_baseline::AssetBaseline::publish_edit(
            &mut self.baseline,
            &self.path,
            text.as_bytes(),
            Error::MissingFilename,
            Error::ExternalModification,
        )?;
        self.fresh_key = None;
        self.saved = clip;
        self.dirty = false;
        Ok(())
    }

    #[cfg(not(any(unix, windows)))]
    pub fn save(&mut self) -> Result<()> {
        Err(Error::DiskSaveUnavailable)
    }

    pub fn revert(&mut self) -> Result<()> {
        #[cfg(any(unix, windows))]
        if self.baseline.is_some() {
            *self = Self::open(&self.path)?;
            return Ok(());
        }
        *self = Self::new(self.path.clone(), self.saved.clone())?;
        Ok(())
    }

    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    #[must_use]
    pub fn is_dirty(&self) -> bool {
        self.dirty
    }

    #[must_use]
    pub fn selected_track_index(&self) -> Option<usize> {
        self.selected
    }

    #[must_use]
    pub fn track_summaries(&self) -> Vec<AnimationTrackSummary> {
        self.current
            .tracks()
            .iter()
            .map(|track| {
                let first = &track.keyframes()[0];
                let target = track
                    .target_child
                    .map_or_else(String::new, |id| format!("{id} · "));
                AnimationTrackSummary {
                    label: format!("{target}{}.{}", track.component, track.path),
                    key_count: track.keyframes().len(),
                    editable_channels: editable_channels(&first.value),
                    scalar: matches!(first.value, KeyframeValue::F32(_)),
                    editable_easing: channels(&first.value) != 0 && first.tangents.is_none(),
                }
            })
            .collect()
    }

    #[must_use]
    pub fn selected_key_index(&self, tick_id: u64) -> Option<usize> {
        self.key_at_tick(self.selected?, tick_id).ok()
    }

    #[must_use]
    pub fn selected_track_keys(&self) -> Vec<AnimationKeySummary> {
        self.selected.map_or_else(Vec::new, |i| self.track_keys(i))
    }

    /// Read another lane without moving selection or recording a navigation edit.
    #[must_use]
    pub fn track_keys(&self, index: usize) -> Vec<AnimationKeySummary> {
        let Some(track) = self.current.tracks().get(index) else {
            return Vec::new();
        };
        track
            .keyframes()
            .iter()
            .map(|key| AnimationKeySummary {
                time: key.time,
                value: key.value.clone(),
                easing: key.easing,
                explicit_tangents: key.tangents.is_some(),
            })
            .collect()
    }

    #[must_use]
    pub fn marker_summaries(&self) -> Vec<AnimationMarkerSummary> {
        self.current
            .markers()
            .iter()
            .map(|m| AnimationMarkerSummary {
                time_ms: millis(m.time),
                name: m.name.clone(),
            })
            .collect()
    }

    pub fn rebuild_snapshot_row_count(&mut self) -> Result<usize> {
        Ok(self.workspace.rebuild_snapshot()?.visible_rows.len())
    }

    #[must_use]
    pub fn can_undo(&self) -> bool {
        self.workspace.can_undo()
    }

    #[must_use]
    pub fn can_redo(&self) -> bool {
        self.workspace.can_redo()
    }

    #[must_use]
    pub fn undo_label(&self) -> Option<&str> {
        self.workspace.undo_label()
    }

    #[must_use]
    pub fn redo_label(&self) -> Option<&str> {
        self.workspace.redo_label()
    }

    pub fn undo(&mut self) -> Result<bool> {
        if self.workspace.undo()?.is_none() {
            return Ok(false);
        }
        self.refresh()
    }

    pub fn redo(&mut self) -> Result<bool> {
        if self.workspace.redo()?.is_none() {
            return Ok(false);
        }
        self.refresh()
    }

    fn refresh(&mut self) -> Result<bool> {
        self.fresh_key = None;
        self.current = self.to_clip()?;
        self.dirty = self.current != self.saved;
        let settings = self.settings()?.payloads();
        let selected = settings[2].0 as usize;
        self.playhead = self.playhead.min(self.current.duration());
        self.selected = (!self.bindings.is_empty()).then_some(selected);
        Ok(true)
    }

    pub fn clip(&self) -> &PropertyAnimationClip {
        &self.current
    }

    fn track(&self, index: usize) -> Result<&PropertyTrack> {
        self.current
            .tracks()
            .get(index)
            .ok_or(Error::MissingTrack(index))
    }
}

fn replace_keys(template: &PropertyTrack, keys: Vec<PropertyKeyframe>) -> Result<PropertyTrack> {
    Ok(PropertyTrack::new(
        template.target_child,
        template.component.clone(),
        template.path.clone(),
        keys,
    )?)
}

#[cfg(test)]
#[path = "../tests/unit/animation_timeline.rs"]
mod tests;
