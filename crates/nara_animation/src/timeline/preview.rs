//! Headless transport. Frames describe requested effects without owning a world or an audio sink.
use super::{
    ActivationInterval, AudioCueMarker, CameraCutMarker, SignalMarker, TimelineAsset,
    TimelineTarget, TimelineTrack, sampling::sample_keyframes,
};
use crate::KeyframeValue;
use std::sync::Arc;

pub const MAX_PREVIEW_RECORDS: usize = 16_384;
pub const MAX_PREVIEW_BYTES: usize = 8 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum TimelinePreviewError {
    #[error("timeline preview record limit exceeded")]
    RecordLimit,
    #[error("timeline preview byte limit exceeded")]
    ByteLimit,
}

fn target_bytes(target: &TimelineTarget) -> usize {
    match target {
        TimelineTarget::Named(name) => name.len(),
        _ => 0,
    }
}

// Charge fixed storage conservatively, including sorting and bus map overhead.
fn preflight(
    asset: &TimelineAsset,
    time: f32,
    forward: bool,
    seen: impl Fn(f32) -> bool,
) -> Result<(), TimelinePreviewError> {
    let mut records = MAX_PREVIEW_RECORDS;
    let mut bytes = MAX_PREVIEW_BYTES;
    let mut charge = |payload: usize| -> Result<(), TimelinePreviewError> {
        records = records
            .checked_sub(1)
            .ok_or(TimelinePreviewError::RecordLimit)?;
        bytes = bytes
            .checked_sub(384 + payload)
            .ok_or(TimelinePreviewError::ByteLimit)?;
        Ok(())
    };
    for track in asset.tracks() {
        match track {
            TimelineTrack::Property {
                target,
                component_type,
                field_path,
                keyframes,
            } => {
                let i = keyframes
                    .partition_point(|k| k.time_secs <= time)
                    .saturating_sub(1);
                let extra = match &keyframes[i].value {
                    KeyframeValue::String(s) => s.len(),
                    _ => 0,
                };
                charge(target_bytes(target) + component_type.len() + field_path.len() + extra)?;
            }
            TimelineTrack::Activation {
                target, intervals, ..
            } => {
                let i = intervals.partition_point(|v| v.end_secs <= time);
                if intervals.get(i).is_some_and(|v| v.start_secs <= time) {
                    charge(target_bytes(target))?;
                }
            }
            TimelineTrack::CameraCut { markers } => {
                let end = markers.partition_point(|m| m.time_secs <= time);
                if let Some(cut) = markers[..end].last() {
                    charge(target_bytes(&cut.camera))?;
                }
            }
            TimelineTrack::Signal { name, markers } if forward => {
                let mut shared = name.len();
                let start = markers.partition_point(|m| seen(m.time_secs));
                for marker in markers[start..].iter().take_while(|m| m.time_secs <= time) {
                    charge(
                        shared + marker.name.len() + marker.payload.as_ref().map_or(0, String::len),
                    )?;
                    shared = 0;
                }
            }
            TimelineTrack::AudioCue { markers } if forward => {
                let start = markers.partition_point(|m| seen(m.time_secs));
                for cue in markers[start..].iter().take_while(|m| m.time_secs <= time) {
                    charge(2 * cue.bus.len() + target_bytes(&cue.target))?;
                }
            }
            _ => {}
        }
    }
    Ok(())
}

use std::collections::{BTreeMap, BTreeSet};

/// Safe areas are centered fractions of the viewport dimensions.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CameraSafeFrame {
    pub aspect: f32,
    pub action_safe: f32,
    pub title_safe: f32,
}

impl Default for CameraSafeFrame {
    fn default() -> Self {
        Self {
            aspect: 16.0 / 9.0,
            action_safe: 0.9,
            title_safe: 0.8,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum MaterialQualityTier {
    Low,
    Medium,
    High,
    Ultra,
}

/// Latest compile result per pass. A successful retry clears that pass's previous error.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct MaterialShaderDiagnostic {
    pub available_channels: BTreeSet<String>,
    pub errors: BTreeMap<String, String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct PreviewProperty {
    pub target: TimelineTarget,
    pub component_type: String,
    pub field_path: String,
    pub value: KeyframeValue,
}

#[derive(Debug, Clone, PartialEq)]
pub struct PreviewActivation {
    pub target: TimelineTarget,
    pub interval: ActivationInterval,
    pub age_secs: f32,
}

#[derive(Debug, Clone, PartialEq)]
pub struct TimelinePreviewFrame {
    /// On overflow the cursor is unchanged and the frame contains no effects.
    pub error: Option<TimelinePreviewError>,
    pub time_secs: f32,
    pub camera: Option<CameraCutMarker>,
    pub safe_frame: CameraSafeFrame,
    pub properties: Vec<PreviewProperty>,
    pub active_vfx: Vec<PreviewActivation>,
    /// Track name and marker, including any effect or camera shake request payload.
    pub signals: Vec<(Arc<str>, SignalMarker)>,
    pub audio_markers: Arc<[AudioCueMarker]>,
    pub audition_queue: Arc<[AudioCueMarker]>,
    /// Peak authored cue gain per bus in this traversal, measured before mute.
    pub bus_levels: BTreeMap<String, f32>,
}

pub struct SharedTimelinePreviewSession {
    asset: TimelineAsset,
    time: f64,
    origin_pending: bool,
    playing: bool,
    focused: bool,
    pub audio_muted: bool,
    pub safe_frame: CameraSafeFrame,
    pub diagnostics: BTreeMap<MaterialQualityTier, MaterialShaderDiagnostic>,
}

impl SharedTimelinePreviewSession {
    pub fn new(asset: TimelineAsset) -> Self {
        Self {
            asset,
            time: 0.0,
            origin_pending: true,
            playing: false,
            focused: true,
            audio_muted: false,
            safe_frame: CameraSafeFrame::default(),
            diagnostics: BTreeMap::new(),
        }
    }

    pub fn record_material_pass(
        &mut self,
        tier: MaterialQualityTier,
        channel: impl Into<String>,
        result: Result<(), String>,
    ) {
        let report = self.diagnostics.entry(tier).or_default();
        let channel = channel.into();
        match result {
            Ok(()) => {
                report.errors.remove(&channel);
                report.available_channels.insert(channel);
            }
            Err(reason) => {
                report.available_channels.remove(&channel);
                report.errors.insert(channel, reason);
            }
        }
    }

    pub fn time_secs(&self) -> f32 {
        self.time as f32
    }

    pub fn is_playing(&self) -> bool {
        self.playing && self.focused
    }

    pub fn play(&mut self) {
        self.playing = self.origin_pending || self.time < f64::from(self.asset.duration());
    }

    pub fn pause(&mut self) {
        self.playing = false;
    }

    pub fn set_window_focused(&mut self, focused: bool) {
        self.focused = focused;
    }

    pub fn restart(&mut self) {
        self.time = 0.0;
        self.origin_pending = true;
        self.play();
    }

    /// Automatic ticks respect pause. Explicit single steps also work while paused.
    pub fn tick(&mut self, dt: f32) -> TimelinePreviewFrame {
        self.step_fixed(if self.is_playing() { dt } else { 0.0 })
    }

    pub fn step_fixed(&mut self, dt: f32) -> TimelinePreviewFrame {
        let advance = self.focused && dt.is_finite() && dt > 0.0;
        let next = if advance {
            self.time + f64::from(dt)
        } else {
            self.time
        };
        self.sample(next, advance)
    }

    /// Forward traversals dispatch (previous, time]. Reverse and stationary scrubs only resample.
    /// Time-zero markers are armed once per fresh session or explicit restart.
    pub fn seek(&mut self, time: f32) -> TimelinePreviewFrame {
        let next = if self.focused && time.is_finite() {
            f64::from(time.max(0.0))
        } else {
            self.time
        };
        self.sample(next, next > self.time)
    }

    pub fn try_seek(&mut self, time: f32) -> Result<TimelinePreviewFrame, TimelinePreviewError> {
        let frame = self.seek(time);
        frame.error.map_or(Ok(frame), Err)
    }

    fn sample(&mut self, next: f64, forward: bool) -> TimelinePreviewFrame {
        // Accumulate in f64 but compare and sample at the exact displayed asset time.
        let previous = self.time_secs();
        let include_zero = self.origin_pending;
        let duration = f64::from(self.asset.duration());
        let mut frame = TimelinePreviewFrame {
            error: None,
            time_secs: previous,
            camera: None,
            safe_frame: self.safe_frame,
            properties: Vec::new(),
            active_vfx: Vec::new(),
            signals: Vec::new(),
            audio_markers: Arc::default(),
            audition_queue: Arc::default(),
            bus_levels: BTreeMap::new(),
        };
        let time = next.min(duration) as f32;
        let already_seen = |t: f32| !include_zero && t <= previous;
        if let Err(error) = preflight(&self.asset, time, forward, already_seen) {
            frame.error = Some(error);
            return frame;
        }
        frame.time_secs = time;
        let mut audio = Vec::new();
        self.time = next.min(duration);

        if forward {
            self.origin_pending = false;
            if time == self.asset.duration() {
                self.time = duration;
                self.pause();
            }
        }

        for track in self.asset.tracks() {
            match track {
                TimelineTrack::Property {
                    target,
                    component_type,
                    field_path,
                    keyframes,
                } => {
                    frame.properties.push(PreviewProperty {
                        target: target.clone(),
                        component_type: component_type.clone(),
                        field_path: field_path.clone(),
                        value: sample_keyframes(keyframes, f64::from(time)).into_owned(),
                    });
                }
                TimelineTrack::CameraCut { markers } => {
                    let end = markers.partition_point(|m| m.time_secs <= time);
                    if let Some(cut) = markers[..end].last()
                        && frame
                            .camera
                            .as_ref()
                            .is_none_or(|old| old.time_secs <= cut.time_secs)
                    {
                        frame.camera = Some(cut.clone());
                    }
                }
                TimelineTrack::Activation {
                    target, intervals, ..
                } => {
                    let index = intervals.partition_point(|i| i.end_secs <= time);
                    if let Some(&interval) = intervals.get(index)
                        && interval.start_secs <= time
                    {
                        frame.active_vfx.push(PreviewActivation {
                            target: target.clone(),
                            interval,
                            age_secs: time - interval.start_secs,
                        });
                    }
                }
                TimelineTrack::Signal { name, markers } => {
                    if !forward {
                        continue;
                    }
                    let start = markers.partition_point(|m| already_seen(m.time_secs));
                    if markers.get(start).is_none_or(|m| m.time_secs > time) {
                        continue;
                    }
                    let name: Arc<str> = Arc::from(name.as_str());
                    frame.signals.extend(
                        markers[start..]
                            .iter()
                            .take_while(|m| m.time_secs <= time)
                            .map(|m| (name.clone(), m.clone())),
                    );
                }
                TimelineTrack::AudioCue { markers } => {
                    if !forward {
                        continue;
                    }
                    let start = markers.partition_point(|m| already_seen(m.time_secs));
                    for cue in markers[start..].iter().take_while(|m| m.time_secs <= time) {
                        let level = frame.bus_levels.entry(cue.bus.clone()).or_default();
                        *level = level.max(cue.volume);
                        audio.push(cue.clone());
                    }
                }
            }
        }
        frame
            .signals
            .sort_by(|a, b| (a.1.time_secs + 0.).total_cmp(&(b.1.time_secs + 0.)));
        audio.sort_by(|a, b| (a.time_secs + 0.).total_cmp(&(b.time_secs + 0.)));
        frame.audio_markers = audio.into();
        if !self.audio_muted {
            frame.audition_queue.clone_from(&frame.audio_markers);
        }
        frame
    }
}
