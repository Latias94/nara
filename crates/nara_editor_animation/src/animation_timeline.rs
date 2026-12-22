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
pub use nara_animation::{
    Easing, KeyframeValue, PropertyAnimationClip, PropertyAnimationError, PropertyPlaybackMode,
};
use nara_animation::{PropertyAnimationClipError, PropertyKeyframe, PropertyMarker, PropertyTrack};

mod interaction;
pub use interaction::{FrameGrid, KeySelectionEdit, TimelineView};

const NS_PER_SECOND: i128 = 1_000_000_000;

#[must_use]
pub fn ns_to_tick(ns: u64) -> Tick {
    let ticks =
        (i128::from(ns) * i128::from(FLICKS_PER_SECOND) + NS_PER_SECOND / 2) / NS_PER_SECOND;
    Tick::new(ticks.min(i128::from(i64::MAX)) as i64)
}

#[must_use]
pub fn tick_to_ns(tick: Tick) -> u64 {
    let rate = i128::from(FLICKS_PER_SECOND);
    ((i128::from(tick.as_i64().max(0)) * NS_PER_SECOND + rate / 2) / rate) as u64
}

#[must_use]
pub fn tick(time: Duration) -> Tick {
    ns_to_tick(u64::try_from(time.as_nanos()).unwrap_or(u64::MAX))
}

fn millis(time: Duration) -> u64 {
    time.as_millis() as u64
}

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

fn check_time(time: Duration) -> Result<()> {
    if time > Duration::from_nanos(tick_to_ns(Tick::new(i64::MAX))) {
        return Err(Error::TimeOverflow);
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

// Each row lists In, Out, InOut in that order. CubicIn also has an exact
// single-span Bezier representation, used by the tangent cycle below.
const FAMILIES: [(EasingKind, [Easing; 3]); 7] = {
    use Easing::*;
    [
        (EasingKind::Quad, [QuadIn, QuadOut, QuadInOut]),
        (EasingKind::Cubic, [CubicIn, CubicOut, CubicInOut]),
        (EasingKind::Sine, [SineIn, SineOut, SineInOut]),
        (EasingKind::Expo, [ExpoIn, ExpoOut, ExpoInOut]),
        (EasingKind::Back, [BackIn, BackOut, BackInOut]),
        (EasingKind::Elastic, [ElasticIn, ElasticOut, ElasticInOut]),
        (EasingKind::Bounce, [BounceIn, BounceOut, BounceInOut]),
    ]
};
const DIRECTIONS: [EasingDir; 3] = [EasingDir::In, EasingDir::Out, EasingDir::InOut];

fn interpolation(easing: Easing) -> Interpolation {
    match easing {
        Easing::Step => Interpolation::Constant,
        Easing::Linear => Interpolation::Linear,
        Easing::CubicIn => Interpolation::CubicBezier,
        _ => {
            for (kind, family) in FAMILIES {
                if let Some(index) = family.iter().position(|&e| e == easing) {
                    return Interpolation::Easing(EasingSpec {
                        kind,
                        dir: DIRECTIONS[index],
                    });
                }
            }
            unreachable!("all Nara easing families are listed")
        }
    }
}

fn easing(interpolation: Interpolation) -> Result<Easing> {
    match interpolation {
        Interpolation::Constant => Ok(Easing::Step),
        Interpolation::Linear => Ok(Easing::Linear),
        Interpolation::CubicBezier => Ok(Easing::CubicIn),
        Interpolation::Easing(spec) => {
            let (_, family) = FAMILIES
                .iter()
                .find(|(kind, _)| *kind == spec.kind)
                .ok_or(Error::InvalidBinding)?;
            Ok(family[match spec.dir {
                EasingDir::In => 0,
                EasingDir::Out => 1,
                EasingDir::InOut => 2,
            }])
        }
    }
}

fn channels(value: &KeyframeValue) -> usize {
    match value {
        KeyframeValue::F32(_) => 1,
        KeyframeValue::Vec2(_) => 2,
        KeyframeValue::Vec3(_) => 3,
        KeyframeValue::Vec4(_) | KeyframeValue::Color(_) | KeyframeValue::Quat(_) => 4,
        KeyframeValue::Bool(_) | KeyframeValue::I64(_) | KeyframeValue::String(_) => 0,
    }
}

fn editable_channels(value: &KeyframeValue) -> usize {
    if matches!(value, KeyframeValue::Quat(_)) {
        0
    } else {
        channels(value)
    }
}

pub fn key_from_channels(template: &KeyframeValue, values: &[f32]) -> Result<KeyframeValue> {
    use KeyframeValue::*;
    Ok(match (template, values) {
        (F32(_), &[v]) => F32(v),
        (Vec2(_), &[x, y]) => Vec2(nara_core::Vec2::new(x, y)),
        (Vec3(_), &[x, y, z]) => Vec3(nara_core::Vec3::new(x, y, z)),
        (Vec4(_), &[x, y, z, w]) => Vec4(nara_core::Vec4::new(x, y, z, w)),
        (Color(_), &[r, g, b, a]) => Color(nara_core::Color::rgba(r, g, b, a)),
        _ => return Err(Error::InvalidChannels),
    })
}

fn zero(template: &KeyframeValue) -> Result<KeyframeValue> {
    key_from_channels(template, &[0.; 4][..editable_channels(template)])
}

fn component(value: &KeyframeValue, channel: usize) -> f64 {
    f64::from(match value {
        KeyframeValue::F32(v) => *v,
        KeyframeValue::Vec2(v) => v[channel],
        KeyframeValue::Vec3(v) => v[channel],
        KeyframeValue::Vec4(v) => v[channel],
        KeyframeValue::Quat(v) => v.to_array()[channel],
        KeyframeValue::Color(v) => [v.r, v.g, v.b, v.a][channel],
        _ => unreachable!("discrete values use payloads"),
    })
}

fn curve_key(keys: &[PropertyKeyframe], index: usize, channel: usize) -> CurveKey {
    let key = &keys[index];
    let time = tick(key.time);
    let value = component(&key.value, channel);
    let mut tangent = KeyTangent {
        interpolation: interpolation(key.easing),
        tangent_mode: match key.easing {
            Easing::Linear | Easing::Step => TangentMode::Vector,
            Easing::CubicIn => TangentMode::Free,
            _ => TangentMode::AutoClamped,
        },
        ..Default::default()
    };
    // One third of the span makes Bezier time linear. Hermite derivatives are
    // in units per second, while Dopesheet handles use relative ticks.
    if let Some(previous) = index.checked_sub(1).map(|i| &keys[i]) {
        tangent.in_dt = (tick(previous.time).as_i64() - time.as_i64()) as f64 / 3.0;
        if previous.easing == Easing::CubicIn {
            tangent.in_dv = component(&previous.value, channel) - value;
            tangent.tangent_mode = TangentMode::Free;
        }
    }
    if let Some(next) = keys.get(index + 1) {
        tangent.out_dt = (tick(next.time).as_i64() - time.as_i64()) as f64 / 3.0;
    }
    if let Some(handles) = &key.tangents {
        tangent.interpolation = Interpolation::CubicBezier;
        tangent.tangent_mode = TangentMode::Free;
        tangent.in_dv =
            component(&handles.incoming, channel) * tangent.in_dt / FLICKS_PER_SECOND as f64;
        tangent.out_dv =
            component(&handles.outgoing, channel) * tangent.out_dt / FLICKS_PER_SECOND as f64;
    }
    CurveKey::new(time, value, tangent)
}

// Original IDs retain imported derivatives. A hidden discrete lane stores only
// sub-tick exceptions, in the same transaction as the synchronized curves.
struct Binding {
    tracks: Vec<TrackId>,
    original_ids: Vec<KeyId>,
    exact_times: Option<TrackId>,
}

impl Binding {
    fn build(doc: &mut TimelineDoc, source: &PropertyTrack) -> Result<Self> {
        let keys = source.keyframes();
        if keys
            .windows(2)
            .any(|pair| tick(pair[0].time) == tick(pair[1].time))
        {
            return Err(Error::TickCollision);
        }
        let mut tracks = Vec::new();
        let mut original_ids = Vec::new();
        for channel in 0..channels(&keys[0].value) {
            let mut curve = CurveTrack::default();
            for index in 0..keys.len() {
                let id = curve.insert_key(curve_key(keys, index, channel))?;
                if channel == 0 {
                    original_ids.push(id);
                }
            }
            tracks.push(doc.add_track(None, TrackKind::Curve(curve))?);
        }
        if tracks.is_empty() {
            let mut discrete = DiscreteTrack::default();
            for (index, key) in keys.iter().enumerate() {
                discrete.insert_key(tick(key.time), PayloadId(index as u64))?;
            }
            tracks.push(doc.add_track(None, TrackKind::Discrete(discrete))?);
        }
        let exact_times = if editable_channels(&keys[0].value) > 0 {
            let mut lane = DiscreteTrack::default();
            for (at, payload) in sub_tick_times(keys) {
                lane.insert_key(at, payload)?;
            }
            Some(hidden_lane(doc, lane)?)
        } else {
            None
        };
        Ok(Self {
            tracks,
            original_ids,
            exact_times,
        })
    }
}

fn hidden_lane(doc: &mut TimelineDoc, lane: DiscreteTrack) -> Result<TrackId> {
    let id = doc.add_track(None, TrackKind::Discrete(lane))?;
    doc.set_track_properties(
        id,
        TrackProperties {
            flags: TrackFlags::HIDDEN,
            ..Default::default()
        },
    )?;
    Ok(id)
}

fn sub_tick_times(keys: &[PropertyKeyframe]) -> impl Iterator<Item = (Tick, PayloadId)> + '_ {
    keys.iter().filter_map(|key| {
        let at = tick(key.time);
        let ns = key.time.as_nanos() as u64;
        (tick_to_ns(at) != ns).then_some((at, PayloadId(ns)))
    })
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
        settings.insert_key(Tick::ZERO, PayloadId(clip.duration().as_nanos() as u64))?;
        settings.insert_key(Tick::new(1), PayloadId(clip.mode() as u64))?;
        settings.insert_key(Tick::new(2), PayloadId(0))?;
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
        let name = self
            .path
            .file_name()
            .and_then(|name| name.to_str())
            .ok_or(Error::MissingFilename)?;
        crate::asset_baseline::AssetBaseline::publish(
            &mut self.baseline,
            &self.path,
            name,
            text.as_bytes(),
        )
        .map_err(|error| match error.kind() {
            std::io::ErrorKind::AlreadyExists | std::io::ErrorKind::NotFound => {
                Error::ExternalModification(self.path.clone())
            }
            _ => Error::Io(error),
        })?;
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
    pub fn playhead_ms(&self) -> u64 {
        millis(self.playhead)
    }

    #[must_use]
    pub fn playhead(&self) -> Duration {
        self.playhead
    }

    #[must_use]
    pub fn duration_ms(&self) -> u64 {
        millis(self.current.duration())
    }

    #[must_use]
    pub fn mode(&self) -> PropertyPlaybackMode {
        self.current.mode()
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
        let track = self.current.tracks().get(self.selected?)?;
        track
            .keyframes()
            .binary_search_by_key(&tick_id, |k| tick(k.time).as_i64() as u64)
            .ok()
    }

    #[must_use]
    pub fn selected_track_keys(&self) -> Vec<AnimationKeySummary> {
        let Some(index) = self.selected else {
            return Vec::new();
        };
        self.track_keys(index)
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

    fn kind(&self, track: TrackId) -> Result<&TrackKind> {
        Ok(self
            .workspace
            .doc()
            .track(track)
            .ok_or(Error::InvalidBinding)?
            .kind())
    }

    fn settings(&self) -> Result<&DiscreteTrack> {
        self.discrete_lane(self.settings)
    }

    fn discrete_lane(&self, id: TrackId) -> Result<&DiscreteTrack> {
        match self.kind(id)? {
            TrackKind::Discrete(settings) => Ok(settings),
            _ => Err(Error::InvalidBinding),
        }
    }

    fn markers(&self) -> Result<impl Iterator<Item = &Marker>> {
        let TrackKind::Marker(track) = self.kind(self.markers)? else {
            return Err(Error::InvalidBinding);
        };
        Ok(track
            .markers()
            .iter()
            .filter_map(|&id| self.workspace.doc().marker(id)))
    }

    /// The runtime sampler consumes elapsed time, including loop and return legs.
    pub fn sample(&self, track_index: usize, elapsed: Duration) -> Result<KeyframeValue> {
        Ok(self
            .track(track_index)?
            .sample(self.current.sample_time(elapsed))
            .into_owned())
    }

    pub fn clip(&self) -> &PropertyAnimationClip {
        &self.current
    }

    /// Recombine synchronized channel tracks and keep original sub-tick timestamps.
    pub fn to_clip(&self) -> Result<PropertyAnimationClip> {
        let settings = self.settings()?.payloads();
        let duration = Duration::from_nanos(settings[0].0);
        let mode = match settings[1].0 {
            0 => PropertyPlaybackMode::Once,
            1 => PropertyPlaybackMode::Loop,
            2 => PropertyPlaybackMode::PingPong,
            _ => return Err(Error::InvalidBinding),
        };
        let mut tracks = Vec::with_capacity(self.bindings.len());
        for (binding, template) in self.bindings.iter().zip(self.source.tracks()) {
            let original = template.keyframes();
            let mut keys = Vec::new();
            match self.kind(binding.tracks[0])? {
                TrackKind::Discrete(track) => {
                    for payload in track.payloads() {
                        keys.push(original[payload.0 as usize].clone());
                    }
                }
                TrackKind::Curve(curve) => {
                    for (i, &time) in curve.times().iter().enumerate() {
                        let id = curve.dense_to_key()[i];
                        let source = original
                            .binary_search_by_key(&time, |key| tick(key.time))
                            .ok()
                            .filter(|&j| binding.original_ids[j] == id);
                        let template = &original[0].value;
                        if editable_channels(template) == 0 {
                            let mut key = original[source.ok_or(Error::InvalidBinding)?].clone();
                            if key.tangents.is_none() {
                                key.easing = easing(curve.tangents()[i].interpolation)?;
                            }
                            keys.push(key);
                            continue;
                        }
                        let mut values = [0.; 4];
                        for (channel, &track) in binding.tracks.iter().enumerate() {
                            let TrackKind::Curve(lane) = self.kind(track)? else {
                                return Err(Error::InvalidBinding);
                            };
                            if lane.times().get(i) != Some(&time) {
                                return Err(Error::InvalidBinding);
                            }
                            values[channel] = lane.values()[i] as f32;
                        }
                        let value = key_from_channels(template, &values[..binding.tracks.len()])?;
                        let lane =
                            self.discrete_lane(binding.exact_times.ok_or(Error::InvalidBinding)?)?;
                        let ns = lane
                            .times()
                            .binary_search(&time)
                            .map_or_else(|_| tick_to_ns(time), |j| lane.payloads()[j].0);
                        let exact = Duration::from_nanos(ns);
                        let mut key = PropertyKeyframe::new(exact, value, Easing::Linear);
                        if original[0].tangents.is_some() {
                            // Moving an imported Hermite key keeps its derivatives by ID.
                            if let Some(j) = source
                                .or_else(|| binding.original_ids.iter().position(|&key| key == id))
                            {
                                key.tangents.clone_from(&original[j].tangents);
                            } else {
                                let zero = zero(template)?;
                                key = key.with_tangents(zero.clone(), zero);
                            }
                        }
                        if key.tangents.is_none() {
                            key.easing = easing(curve.tangents()[i].interpolation)?;
                        }
                        keys.push(key);
                    }
                }
                _ => return Err(Error::InvalidBinding),
            }
            tracks.push(replace_keys(template, keys)?);
        }
        let markers = self
            .markers()?
            .map(|m| PropertyMarker {
                time: Duration::from_nanos(m.payload.0),
                name: m.label.clone(),
            })
            .collect();
        Ok(PropertyAnimationClip::new(duration, mode, tracks, markers)?)
    }

    /// Commit one edit or scrub the playhead without affecting content history.
    pub fn apply(&mut self, command: AnimationTimelineCommand) -> Result<bool> {
        use AnimationTimelineCommand as Cmd;
        use std::borrow::Cow;
        let editing = match &command {
            Cmd::SetKeyValue {
                track_index,
                key_index,
                ..
            } => Some((*track_index, *key_index)),
            _ => None,
        };
        let mut copies = Vec::new();
        let mut fresh_key = None;
        let mut selected = self.selected;
        let mut playhead = self.playhead;
        let mut ops = Vec::new();
        let mut duration = self.current.duration();
        let mut mode = self.mode();
        let mut tracks = Cow::Borrowed(self.current.tracks());
        let mut markers = Cow::Borrowed(self.current.markers());
        let label = match command {
            Cmd::SelectTrack(index) => {
                self.track(index)?;
                selected = Some(index);
                "Select track"
            }
            Cmd::SetPlayheadMs(ms) => return Ok(self.seek(Duration::from_millis(ms))),
            Cmd::SetPlayhead(time) => return Ok(self.seek(time)),
            Cmd::SetPlaybackMode(value) => {
                mode = value;
                "Change playback mode"
            }
            Cmd::SetDurationMs(ms) => {
                duration = Duration::from_millis(ms);
                "Change clip duration"
            }
            Cmd::EditSelection(edit) => {
                let plan = self.plan_selection(edit, tracks.to_mut(), &mut ops)?;
                duration = duration.max(plan.end);
                playhead = plan.focus.unwrap_or(playhead);
                copies = plan.copies;
                plan.label
            }
            Cmd::InsertSampledKey {
                track_index,
                time_ms,
            } => {
                return self.apply(Cmd::InsertAt {
                    track_index,
                    time: Duration::from_millis(time_ms),
                });
            }
            Cmd::InsertAt { track_index, time } => {
                let track = self.track(track_index)?;
                check_time(time)?;
                let mut keys = track.keyframes().to_vec();
                if editable_channels(&keys[0].value) == 0 {
                    return Err(Error::InvalidChannels);
                }
                let index = match keys.binary_search_by_key(&tick(time), |k| tick(k.time)) {
                    Ok(_) => return Ok(self.seek(time)),
                    Err(index) => index,
                };
                let value = track.sample(time).into_owned();
                let mut key =
                    PropertyKeyframe::new(time, value, keys[index.saturating_sub(1)].easing);
                if keys[0].tangents.is_some() {
                    let zero = zero(&key.value)?;
                    key = key.with_tangents(zero.clone(), zero);
                }
                keys.insert(index, key);
                duration = duration.max(time);
                playhead = time;
                fresh_key = Some((track_index, index));
                tracks.to_mut()[track_index] = self.plan_keys(track_index, keys, &mut ops)?;
                "Insert key"
            }
            Cmd::SetKeyChannel {
                track_index,
                key_index,
                channel,
                value,
            } => {
                let key = self
                    .track(track_index)?
                    .keyframes()
                    .get(key_index)
                    .ok_or(Error::MissingKey(key_index))?;
                let mut values: Vec<_> = (0..editable_channels(&key.value))
                    .map(|i| component(&key.value, i) as f32)
                    .collect();
                *values.get_mut(channel).ok_or(Error::InvalidChannels)? = value;
                return self.apply(Cmd::SetKeyValue {
                    track_index,
                    key_index,
                    value: key_from_channels(&key.value, &values)?,
                });
            }
            Cmd::SetKeyValue {
                track_index,
                key_index,
                value,
            } => {
                let mut keys = self.track(track_index)?.keyframes().to_vec();
                let key = keys
                    .get_mut(key_index)
                    .ok_or(Error::MissingKey(key_index))?;
                if editable_channels(&value) == 0
                    || std::mem::discriminant(&value) != std::mem::discriminant(&key.value)
                {
                    return Err(Error::InvalidChannels);
                }
                key.value = value;
                playhead = key.time;
                tracks.to_mut()[track_index] = self.plan_keys(track_index, keys, &mut ops)?;
                "Update key"
            }
            Cmd::MoveKey {
                track_index,
                key_index,
                time_ms,
            } => {
                return self.apply(Cmd::MoveTo {
                    track_index,
                    key_index,
                    time: Duration::from_millis(time_ms),
                });
            }
            Cmd::MoveTo {
                track_index,
                key_index,
                time,
            } => {
                let mut keys = self.track(track_index)?.keyframes().to_vec();
                let key = keys
                    .get_mut(key_index)
                    .ok_or(Error::MissingKey(key_index))?;
                if editable_channels(&key.value) == 0 {
                    return Err(Error::InvalidChannels);
                }
                let old = tick(key.time);
                check_time(time)?;
                if old == tick(time) {
                    return Ok(self.seek(time));
                }
                key.time = time;
                keys.sort_by_key(|k| k.time);
                if keys
                    .windows(2)
                    .any(|pair| tick(pair[0].time) == tick(pair[1].time))
                {
                    return Err(Error::TickCollision);
                }
                duration = duration.max(time);
                playhead = time;
                tracks.to_mut()[track_index] =
                    self.plan_key_changes(track_index, keys, &mut ops, &[(old, tick(time))])?;
                "Move key"
            }
            Cmd::UpsertScalarKey {
                track_index,
                time_ms,
                value,
                easing,
            } => {
                let track = self.track(track_index)?;
                let mut keys = track.keyframes().to_vec();
                if !matches!(keys[0].value, KeyframeValue::F32(_)) {
                    return Err(Error::NotScalar);
                }
                let time = Duration::from_millis(time_ms);
                check_time(time)?;
                playhead = time;
                let value = KeyframeValue::F32(value);
                let label = match keys.binary_search_by_key(&tick(time), |k| tick(k.time)) {
                    Ok(index) => {
                        keys[index].value = value;
                        keys[index].easing = easing;
                        "Update key"
                    }
                    Err(index) => {
                        let mut key = PropertyKeyframe::new(time, value, easing);
                        if keys[0].tangents.is_some() {
                            let zero = KeyframeValue::F32(0.0);
                            key = key.with_tangents(zero.clone(), zero);
                        }
                        keys.insert(index, key);
                        duration = duration.max(time);
                        "Insert key"
                    }
                };
                tracks.to_mut()[track_index] = self.plan_keys(track_index, keys, &mut ops)?;
                label
            }
            Cmd::RemoveKey {
                track_index,
                key_index,
            } => {
                let mut keys = self.track(track_index)?.keyframes().to_vec();
                if key_index >= keys.len() {
                    return Err(Error::MissingKey(key_index));
                }
                keys.remove(key_index);
                tracks.to_mut()[track_index] = self.plan_keys(track_index, keys, &mut ops)?;
                "Remove key"
            }
            Cmd::CycleKeyEasing {
                track_index,
                key_index,
            } => {
                let mut keys = self.track(track_index)?.keyframes().to_vec();
                let key = keys
                    .get_mut(key_index)
                    .ok_or(Error::MissingKey(key_index))?;
                if key.tangents.is_some() || channels(&key.value) == 0 {
                    return Err(Error::FixedInterpolation);
                }
                key.easing = match key.easing {
                    Easing::Linear => Easing::QuadInOut,
                    Easing::QuadInOut => Easing::CubicIn,
                    Easing::CubicIn => Easing::Step,
                    _ => Easing::Linear,
                };
                tracks.to_mut()[track_index] = self.plan_keys(track_index, keys, &mut ops)?;
                "Cycle key easing"
            }
            Cmd::AddMarker { time_ms, name } => {
                let time = Duration::from_millis(time_ms);
                check_time(time)?;
                let value = PropertyMarker { time, name };
                ops.push(EditOp::AddMarker {
                    track: self.markers,
                    marker: marker(&value)?,
                });
                markers.to_mut().push(value);
                duration = duration.max(time);
                "Add marker"
            }
            Cmd::RemoveMarker { index } => {
                let value = markers.get(index).ok_or(Error::MissingMarker(index))?;
                // Dopesheet orders simultaneous markers by ID, Nara by name.
                let found = self
                    .markers()?
                    .find(|m| m.payload.0 == value.time.as_nanos() as u64 && m.label == value.name)
                    .ok_or(Error::InvalidBinding)?;
                ops.push(EditOp::RemoveMarker {
                    track: self.markers,
                    id: found.id,
                });
                markers.to_mut().remove(index);
                "Remove marker"
            }
        };
        check_time(duration)?;
        let next =
            PropertyAnimationClip::new(duration, mode, tracks.into_owned(), markers.into_owned())?;
        if next == self.current && selected == self.selected {
            return Ok(self.seek(playhead));
        }
        let settings = self.settings()?;
        let values = [
            duration.as_nanos() as u64,
            mode as u64,
            selected.unwrap_or_default() as u64,
        ];
        for (index, payload) in values.into_iter().enumerate() {
            if settings.payloads()[index].0 != payload {
                ops.push(EditOp::UpdateDiscreteKey {
                    track: self.settings,
                    id: settings.dense_to_key()[index],
                    tick: settings.times()[index],
                    payload: PayloadId(payload),
                });
            }
        }
        // Replace the provisional insertion with the validated edited insertion.
        // Replanning against the previous head also rebuilds both neighbouring handles.
        if let Some((track, _)) = self.fresh_key.filter(|key| Some(*key) == editing) {
            self.workspace.undo()?;
            let insert = (|| -> Result<()> {
                let mut replacement = Vec::new();
                self.plan_keys(
                    track,
                    next.tracks()[track].keyframes().to_vec(),
                    &mut replacement,
                )?;
                let settings = self.settings()?;
                if settings.payloads()[0].0 != values[0] {
                    replacement.push(EditOp::UpdateDiscreteKey {
                        track: self.settings,
                        id: settings.dense_to_key()[0],
                        tick: Tick::ZERO,
                        payload: PayloadId(values[0]),
                    });
                }
                let delta = EditDelta::new(self.workspace.doc(), replacement);
                self.workspace.apply_edit(&delta, "Insert key")?;
                Ok(())
            })();
            if let Err(error) = insert {
                self.workspace.redo()?;
                return Err(error);
            }
        } else {
            let delta = EditDelta::new(self.workspace.doc(), ops);
            self.workspace.apply_edit(&delta, label)?;
        }
        self.fresh_key = fresh_key;
        self.dirty = next != self.saved;
        self.current = next;
        self.selected = selected;
        self.seek(playhead);
        if !copies.is_empty() {
            self.select_copies(copies);
        }
        Ok(true)
    }

    fn seek(&mut self, time: Duration) -> bool {
        let next = time.min(self.current.duration());
        std::mem::replace(&mut self.playhead, next) != next
    }

    fn track(&self, index: usize) -> Result<&PropertyTrack> {
        self.current
            .tracks()
            .get(index)
            .ok_or(Error::MissingTrack(index))
    }

    // Diff by tick so existing handles survive updates. Neighbouring Bezier
    // handles can also change when a key is inserted, removed or re-eased.
    fn plan_keys(
        &self,
        index: usize,
        keys: Vec<PropertyKeyframe>,
        ops: &mut Vec<EditOp>,
    ) -> Result<PropertyTrack> {
        self.plan_key_changes(index, keys, ops, &[])
    }

    fn plan_key_changes(
        &self,
        index: usize,
        keys: Vec<PropertyKeyframe>,
        ops: &mut Vec<EditOp>,
        moved: &[(Tick, Tick)],
    ) -> Result<PropertyTrack> {
        let next = replace_keys(self.track(index)?, keys)?;
        let keys = next.keyframes();
        if let Some(track) = self.bindings[index].exact_times {
            let lane = self.discrete_lane(track)?;
            let exact: Vec<_> = sub_tick_times(keys).collect();
            for (i, &at) in lane.times().iter().enumerate() {
                if exact.binary_search_by_key(&at, |&(time, _)| time).is_err() {
                    ops.push(EditOp::RemoveDiscreteKey {
                        track,
                        id: lane.dense_to_key()[i],
                    });
                }
            }
            for (tick, payload) in exact {
                match lane.times().binary_search(&tick) {
                    Ok(i) if lane.payloads()[i] == payload => {}
                    Ok(i) => ops.push(EditOp::UpdateDiscreteKey {
                        track,
                        id: lane.dense_to_key()[i],
                        tick,
                        payload,
                    }),
                    Err(_) => ops.push(EditOp::InsertDiscreteKey {
                        track,
                        tick,
                        payload,
                    }),
                }
            }
        }
        for (channel, &track) in self.bindings[index].tracks.iter().enumerate() {
            match self.kind(track)? {
                TrackKind::Curve(curve) => {
                    for (i, &time) in curve.times().iter().enumerate() {
                        if !moved.iter().any(|&(old, _)| time == old)
                            && keys.binary_search_by_key(&time, |k| tick(k.time)).is_err()
                        {
                            ops.push(EditOp::RemoveCurveKey {
                                track,
                                id: curve.dense_to_key()[i],
                            });
                        }
                    }
                    // Vacate occupied destinations first when nudging adjacent keys.
                    let backward = moved.first().is_some_and(|(old, new)| old < new);
                    for offset in 0..keys.len() {
                        let i = if backward {
                            keys.len() - 1 - offset
                        } else {
                            offset
                        };
                        let key = curve_key(keys, i, channel);
                        let from = moved
                            .iter()
                            .find(|&&(_, new)| new == key.tick)
                            .map_or(key.tick, |&(old, _)| old);
                        if let Ok(j) = curve.times().binary_search(&from) {
                            let id = curve.dense_to_key()[j];
                            if curve.key(id) != Some(key) {
                                ops.push(EditOp::UpdateCurveKey { track, id, key });
                            }
                        } else {
                            ops.push(EditOp::InsertCurveKey { track, key });
                        }
                    }
                }
                TrackKind::Discrete(discrete) => {
                    for (i, &time) in discrete.times().iter().enumerate() {
                        if keys.binary_search_by_key(&time, |k| tick(k.time)).is_err() {
                            ops.push(EditOp::RemoveDiscreteKey {
                                track,
                                id: discrete.dense_to_key()[i],
                            });
                        }
                    }
                }
                _ => return Err(Error::InvalidBinding),
            }
        }
        Ok(next)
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
mod tests {
    use super::*;
    use AnimationTimelineCommand::*;

    const SOURCE: &str = r#"(
        duration_ns: 1000000001,
        tracks: [
            (component: "game.Test", path: "amount", keyframes: [
                (time_ns: 2, value: F32(1.0)), (time_ns: 500000000, value: F32(2.0)),
            ]),
            (component: "game.Test", path: "caption", keyframes: [
                (time_ns: 3, value: String("first")), (time_ns: 9, value: String("last")),
            ]),
            (component: "game.Test", path: "position", keyframes: [
                (time_ns: 0, value: Vec3((1.0, 2.0, 3.0))),
                (time_ns: 500000000, value: Vec3((3.0, 5.0, 7.0))),
            ]),
        ],
        markers: [(time_ns: 2, name: "intro")],
    )"#;

    fn session() -> AnimationTimelineSession {
        let clip = PropertyAnimationClip::from_ron(SOURCE).unwrap();
        AnimationTimelineSession::new("test.anim.ron", clip).unwrap()
    }

    #[test]
    fn multi_channel_selection_moves_and_duplicates_in_single_history_steps() {
        let mut editor = session();
        let before = editor.clip().clone();
        let at = ns_to_tick(500_000_000).as_i64() as u64;
        editor.select_key(0, at, false).unwrap();
        editor.select_key(2, at, true).unwrap();
        assert_eq!(editor.selected_key_count(), 2);
        assert!(editor.select_key(1, 999, false).is_err());
        assert_eq!(editor.selected_track_index(), Some(2));
        editor
            .apply(EditSelection(KeySelectionEdit::Nudge {
                grid: FrameGrid::Fps24,
                forward: true,
            }))
            .unwrap();
        let nudged = editor.clip().clone();
        for index in [0, 2] {
            assert!(editor.key_selected(index, 1));
            assert_eq!(
                tick(nudged.tracks()[index].keyframes()[1].time).as_i64(),
                at as i64 + FLICKS_PER_SECOND / 24
            );
        }
        assert_eq!(editor.to_clip().unwrap(), nudged);
        assert!(editor.undo().unwrap());
        assert_eq!(editor.clip(), &before);
        assert!(editor.redo().unwrap());
        assert_eq!(editor.clip(), &nudged);
        assert_eq!(editor.selected_key_count(), 2);
        editor
            .apply(EditSelection(KeySelectionEdit::Duplicate(FrameGrid::Fps30)))
            .unwrap();
        let duplicated = editor.clip().clone();
        for index in [0, 2] {
            let keys = duplicated.tracks()[index].keyframes();
            assert_eq!(keys.len(), 3);
            assert_eq!(keys[1].value, keys[2].value);
            assert!(editor.key_selected(index, 2));
        }
        editor
            .apply(EditSelection(KeySelectionEdit::Delete))
            .unwrap();
        assert_eq!(editor.clip(), &nudged);
        assert!(editor.undo().unwrap());
        assert_eq!(editor.clip(), &duplicated);
        assert!(editor.undo().unwrap());
        assert_eq!(editor.clip(), &nudged);
        assert!(editor.redo().unwrap());
        assert_eq!(editor.clip(), &duplicated);
        assert!(editor.redo().unwrap());
        assert_eq!(editor.clip(), &nudged);
    }

    #[test]
    fn failed_batch_keeps_sub_millisecond_handles_and_redo() {
        let mut editor = session();
        editor
            .select_key(0, ns_to_tick(2).as_i64() as u64, false)
            .unwrap();
        editor.select_key(2, 0, true).unwrap();
        editor.apply(upsert(4.)).unwrap();
        editor.undo().unwrap();
        let before = editor.clip().clone();
        let edit = KeySelectionEdit::Nudge {
            grid: FrameGrid::Free,
            forward: false,
        };
        assert!(editor.apply(EditSelection(edit)).is_err());
        assert!(editor.key_selected(0, 0));
        assert!(editor.key_selected(2, 0));
        assert_eq!(editor.clip(), &before);
        assert!(editor.redo().unwrap());
    }

    #[test]
    fn frame_grid_uses_exact_ticks_and_free_time_is_lossless() {
        let original = Duration::from_nanos(123_456);
        assert_eq!(FrameGrid::Free.snap(original).unwrap(), original);
        for grid in [FrameGrid::Fps24, FrameGrid::Fps30, FrameGrid::Fps60] {
            let fps = i64::from(grid.fps().unwrap());
            let input = Duration::from_millis((1000 / fps) as u64);
            let snapped = grid.snap(input).unwrap();
            assert_eq!(tick(snapped).as_i64(), FLICKS_PER_SECOND / fps);
            assert_eq!(grid.snap(snapped).unwrap(), snapped);
            let mut editor = session();
            editor
                .apply(InsertAt {
                    track_index: 0,
                    time: snapped,
                })
                .unwrap();
            assert_eq!(editor.to_clip().unwrap(), *editor.clip());
            assert_eq!(editor.selected_track_keys()[1].time, snapped);
        }
    }

    #[test]
    fn viewport_keeps_cursor_time_and_clamps_at_clip_edges() {
        let mut view = TimelineView::default();
        let anchor = view.fraction(160.);
        view.zoom_at(160., 2.).unwrap();
        assert_eq!(view.x(anchor), 160.);
        view.pan(-1000.).unwrap();
        assert_eq!(view.fraction(0.), 0.);
        view.pan(1000.).unwrap();
        assert_eq!(view.fraction(view.width()), 1.);
        let before = view;
        assert!(view.zoom_at(0., f64::NAN).is_err());
        assert_eq!(view, before);
        view.zoom_at(320., 0.1).unwrap();
        assert_eq!(view, TimelineView::default());
    }

    fn upsert(value: f32) -> AnimationTimelineCommand {
        UpsertScalarKey {
            track_index: 0,
            time_ms: 1500,
            value,
            easing: Easing::Linear,
        }
    }

    #[test]
    fn nearest_ticks_saturate_and_preserve_source_precision() {
        assert_eq!(ns_to_tick(1_000_000_000), Tick::new(FLICKS_PER_SECOND));
        assert_eq!(ns_to_tick(u64::MAX), Tick::new(i64::MAX));
        assert_eq!(tick_to_ns(Tick::new(-1)), 0);
        for ns in [0, 1, 2, 17, 999_999_999, 4_500_000_000] {
            assert!(tick_to_ns(ns_to_tick(ns)).abs_diff(ns) <= 1);
        }
        let mut editor = session();
        assert!(editor.rebuild_snapshot_row_count().unwrap() >= 6);
        assert_eq!(editor.to_clip().unwrap(), editor.source);
        for (_, family) in FAMILIES {
            for value in family {
                assert_eq!(easing(interpolation(value)).unwrap(), value);
            }
        }
    }

    #[test]
    fn unified_spatial_tracks_keep_their_paths_through_dopesheet_edits() {
        for (component, path, value, channels) in [
            ("nara.Transform", "translation", "Vec3((1.0, 2.0, 3.0))", 3),
            ("nara.Transform", "rotation_z", "F32(12.0)", 1),
            (
                "nara.Transform",
                "rotation_euler",
                "Vec3((1.0, 2.0, 12.0))",
                3,
            ),
            ("nara.Transform", "scale", "Vec3((1.0, -2.0, 3.0))", 3),
            ("nara.RenderOrder2d", "sub_order", "F32(1.25)", 1),
        ] {
            let clip = PropertyAnimationClip::from_ron(&format!(
                r#"(duration_ns:100000000, tracks:[(component:"{component}",path:"{path}",
                    keyframes:[(time_ns:0,value:{value})])])"#,
            ))
            .unwrap();
            let mut editor =
                AnimationTimelineSession::new("spatial.anim.ron", clip.clone()).unwrap();
            let summary = &editor.track_summaries()[0];
            assert_eq!(summary.label, format!("{component}.{path}"));
            assert_eq!(summary.editable_channels, channels);
            assert!(
                editor
                    .apply(InsertSampledKey {
                        track_index: 0,
                        time_ms: 50
                    })
                    .unwrap()
            );
            let rebuilt = editor.to_clip().unwrap();
            assert_eq!(rebuilt.tracks()[0].component.as_str(), component);
            assert_eq!(rebuilt.tracks()[0].path.to_string(), path);
            assert_eq!(
                rebuilt.tracks()[0].keyframes()[1].value,
                clip.tracks()[0].keyframes()[0].value
            );
            assert!(editor.undo().unwrap());
            assert_eq!(editor.to_clip().unwrap(), clip);
            assert!(editor.redo().unwrap());
            assert_eq!(editor.to_clip().unwrap(), rebuilt);
        }
    }

    #[test]
    fn rejected_changes_are_atomic_and_preserve_redo() {
        let mut editor = session();
        assert!(editor.apply(upsert(4.0)).unwrap());
        assert_eq!(editor.duration_ms(), 1500);
        assert_eq!(editor.undo_label(), Some("Insert key"));
        assert!(editor.apply(upsert(5.0)).unwrap());
        assert!(!editor.apply(upsert(5.0)).unwrap());
        assert_eq!(editor.selected_track_keys().len(), 3);
        assert!(editor.undo().unwrap());
        assert_eq!(
            editor.selected_track_keys()[2].value,
            KeyframeValue::F32(4.0)
        );
        assert!(editor.undo().unwrap());
        assert_eq!(editor.duration_ms(), 1000);
        assert!(!editor.is_dirty());
        assert_eq!(editor.playhead_ms(), editor.duration_ms());
        assert_eq!(editor.redo_label(), Some("Insert key"));
        assert!(editor.apply(upsert(f32::NAN)).is_err());
        assert!(editor.apply(SetDurationMs(100)).is_err());
        assert!(editor.apply(SetDurationMs(u64::MAX)).is_err());
        assert!(editor.redo().unwrap());
        editor
            .apply(SetPlaybackMode(PropertyPlaybackMode::Loop))
            .unwrap();
        assert!(!editor.can_redo());
        assert_eq!(editor.to_clip().unwrap().mode(), PropertyPlaybackMode::Loop);
        editor.undo().unwrap();
        assert_eq!(editor.mode(), PropertyPlaybackMode::Once);
    }

    #[test]
    fn duration_changes_validate_endpoints_and_restore_exact_nanoseconds() {
        let mut editor = session();
        assert!(editor.apply(SetDurationMs(500)).unwrap());
        assert_eq!(
            editor.to_clip().unwrap().duration(),
            Duration::from_millis(500)
        );
        assert!(editor.apply(SetDurationMs(499)).is_err());
        assert!(editor.undo().unwrap());
        assert_eq!(editor.to_clip().unwrap(), editor.source);
        assert!(editor.redo().unwrap());
        assert_eq!(editor.duration_ms(), 500);
    }

    #[test]
    fn scrubbing_skips_history_and_preserves_redo() {
        let mut editor = session();
        editor.apply(SelectTrack(1)).unwrap();
        editor.apply(SetPlayheadMs(3000)).unwrap();
        assert_eq!(editor.playhead_ms(), 1000);
        assert_eq!(editor.selected_track_index(), Some(1));
        assert!(!editor.is_dirty());
        assert!(editor.undo().unwrap());
        assert!(!editor.can_undo());
        editor.apply(SetPlayheadMs(300)).unwrap();
        assert_eq!(editor.selected_track_index(), Some(0));
        editor.redo().unwrap();
        assert_eq!(editor.selected_track_index(), Some(1));
        assert!(editor.apply(SelectTrack(99)).is_err());
        assert!(!editor.is_dirty());
    }

    #[test]
    fn cycle_and_remove_update_all_channels_and_keep_discrete_payloads() {
        let mut editor = session();
        for expected in [
            Easing::QuadInOut,
            Easing::CubicIn,
            Easing::Step,
            Easing::Linear,
        ] {
            editor
                .apply(CycleKeyEasing {
                    track_index: 2,
                    key_index: 0,
                })
                .unwrap();
            for &id in &editor.bindings[2].tracks {
                let TrackKind::Curve(curve) = editor.kind(id).unwrap() else {
                    panic!("expected a vector channel");
                };
                assert_eq!(curve.tangents()[0].interpolation, interpolation(expected));
            }
            let clip = editor.to_clip().unwrap();
            assert_eq!(clip.tracks()[2].keyframes()[0].easing, expected);
        }
        for track_index in [1, 2] {
            let remove = RemoveKey {
                track_index,
                key_index: 0,
            };
            editor.apply(remove.clone()).unwrap();
            assert!(editor.apply(remove).is_err());
            let clip = editor.to_clip().unwrap();
            assert_eq!(
                clip.tracks()[track_index].keyframes(),
                &editor.source.tracks()[track_index].keyframes()[1..]
            );
            editor.undo().unwrap();
            assert_eq!(editor.to_clip().unwrap(), editor.source);
        }
    }

    #[test]
    fn simultaneous_markers_follow_nara_order_and_undo_duration_growth() {
        let mut editor = session();
        for name in ["z", "a"] {
            editor
                .apply(AddMarker {
                    time_ms: 2000,
                    name: name.into(),
                })
                .unwrap();
        }
        let duplicate = AddMarker {
            time_ms: 2000,
            name: "a".into(),
        };
        assert!(editor.apply(duplicate).is_err());
        editor.apply(RemoveMarker { index: 1 }).unwrap();
        assert_eq!(editor.to_clip().unwrap().markers()[1].name, "z");
        for _ in 0..3 {
            editor.undo().unwrap();
        }
        assert_eq!(editor.to_clip().unwrap(), editor.source);
    }

    #[test]
    fn imported_derivatives_and_large_integers_survive_edit_history() {
        let source = r#"(
            duration_ns: 1000000000,
            tracks: [
                (component: "game.Test", path: "amount", keyframes: [
                    (time_ns: 0, value: F32(1.0), tangents: Some((
                        incoming: F32(-1.0), outgoing: F32(3.0)))),
                ]),
                (component: "game.Test", path: "counter", keyframes: [
                    (time_ns: 0, value: I64(9223372036854775807)),
                ]),
            ],
        )"#;
        let clip = PropertyAnimationClip::from_ron(source).unwrap();
        let mut editor = AnimationTimelineSession::new("test.anim.ron", clip.clone()).unwrap();
        let cycle = CycleKeyEasing {
            track_index: 0,
            key_index: 0,
        };
        assert!(matches!(
            editor.apply(cycle),
            Err(Error::FixedInterpolation)
        ));
        editor.apply(upsert(9.0)).unwrap();
        assert_eq!(editor.to_clip().unwrap(), editor.current);
        editor.undo().unwrap();
        assert_eq!(editor.to_clip().unwrap(), clip);
        editor.redo().unwrap();
        assert_eq!(editor.to_clip().unwrap().tracks()[1], clip.tracks()[1]);
    }

    #[test]
    fn keys_within_one_millisecond_retain_distinct_selection_and_values() {
        let text = SOURCE
            .replace("time_ns: 2, value", "time_ns: 1100000, value")
            .replace(
                "time_ns: 500000000, value: F32",
                "time_ns: 1500000, value: F32",
            );
        let mut editor = AnimationTimelineSession::new(
            "sub.anim.ron",
            PropertyAnimationClip::from_ron(&text).unwrap(),
        )
        .unwrap();
        let keys = editor.selected_track_keys();
        assert_ne!(tick(keys[0].time), tick(keys[1].time));
        editor.apply(SetPlayhead(keys[1].time)).unwrap();
        editor
            .apply(SetKeyValue {
                track_index: 0,
                key_index: 1,
                value: KeyframeValue::F32(8.),
            })
            .unwrap();
        assert_eq!(editor.playhead(), Duration::from_micros(1500));
        editor
            .apply(InsertSampledKey {
                track_index: 0,
                time_ms: 1,
            })
            .unwrap();
        let after = editor.selected_track_keys();
        assert_eq!(after.len(), 3);
        assert_eq!(after[1], keys[0]);
        assert_eq!(after[2].value, KeyframeValue::F32(8.));
    }

    #[test]
    fn indistinguishable_source_ticks_are_rejected_without_losing_a_key() {
        let text = SOURCE
            .replace("time_ns: 2, value", "time_ns: 1, value")
            .replace("time_ns: 500000000, value: F32", "time_ns: 2, value: F32");
        let clip = PropertyAnimationClip::from_ron(&text).unwrap();
        assert!(matches!(
            AnimationTimelineSession::new("test.anim.ron", clip),
            Err(Error::TickCollision)
        ));
    }

    #[cfg(any(unix, windows))]
    #[test]
    fn free_edits_at_fractional_tick_end_replay_exactly_across_save() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("end.anim.ron");
        let time = Duration::from_nanos(1_000_000_005);
        assert_eq!(tick_to_ns(tick(time)), 1_000_000_006);
        for command in [
            MoveTo {
                track_index: 0,
                key_index: 1,
                time,
            },
            InsertAt {
                track_index: 0,
                time,
            },
        ] {
            std::fs::write(&path, SOURCE.replace("1000000001", "1000000005")).unwrap();
            let mut editor = AnimationTimelineSession::open(&path).unwrap();
            let before = editor.clip().clone();
            assert!(editor.apply(command).unwrap());
            let after = editor.clip().clone();
            assert_eq!(after.duration(), time);
            assert_eq!(after.tracks()[0].keyframes().last().unwrap().time, time);
            assert_eq!(editor.to_clip().unwrap(), after);
            editor.save().unwrap();
            assert_eq!(
                AnimationTimelineSession::open(&path).unwrap().clip(),
                &after
            );
            assert!(editor.undo().unwrap());
            assert_eq!(editor.to_clip().unwrap(), before);
            assert!(editor.is_dirty());
            assert!(editor.redo().unwrap());
            assert_eq!(editor.to_clip().unwrap(), after);
            assert_eq!(editor.clip(), &after);
            assert!(!editor.is_dirty());
            assert!(!editor.can_redo());
        }
    }

    #[cfg(any(unix, windows))]
    #[test]
    fn save_reopen_revert_and_undo_across_save() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("clip.anim.ron");
        std::fs::write(&path, SOURCE).unwrap();
        let mut editor = AnimationTimelineSession::open(&path).unwrap();
        editor.apply(upsert(3.0)).unwrap();
        editor.save().unwrap();
        assert!(!editor.is_dirty());
        editor.undo().unwrap();
        assert!(editor.is_dirty());
        editor.revert().unwrap();
        assert!(!editor.can_redo());
        assert!(!editor.is_dirty());
        let reopened = AnimationTimelineSession::open(&path).unwrap();
        assert_eq!(editor.to_clip().unwrap(), reopened.to_clip().unwrap());
    }

    #[cfg(any(unix, windows))]
    #[test]
    fn relay_curve_insertion_is_one_undo_and_round_trips_with_disk_guard() {
        use nara_core::Vec3;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("cell-breathe.anim.ron");
        let source = r#"(
    duration_ns: 1600000000,
    mode: PingPong,
    tracks: [
        (component: "nara.Transform", path: "scale", keyframes: [
            (time_ns: 0, value: Vec3((1.0, 1.0, 1.0)), easing: SineInOut),
            (time_ns: 1600000000, value: Vec3((1.22, 1.22, 1.0))),
        ]),
    ],
)
"#;
        std::fs::write(&path, source).unwrap();
        let mut editor = AnimationTimelineSession::open(&path).unwrap();
        let original = editor.to_clip().unwrap();
        for (ms, expected) in [(0, 1.), (800, 1.11), (1600, 1.22), (2400, 1.11)] {
            let KeyframeValue::Vec3(value) = editor.sample(0, Duration::from_millis(ms)).unwrap()
            else {
                panic!()
            };
            assert!(value.abs_diff_eq(Vec3::new(expected, expected, 1.0), 1e-5));
        }
        editor
            .apply(InsertSampledKey {
                track_index: 0,
                time_ms: 800,
            })
            .unwrap();
        let sampled = original.tracks()[0].sample(Duration::from_millis(800));
        assert_eq!(&editor.selected_track_keys()[1].value, sampled.as_ref());
        let value = KeyframeValue::Vec3(Vec3::new(1.30, 0.90, 1.0));
        editor
            .apply(SetKeyValue {
                track_index: 0,
                key_index: 1,
                value: value.clone(),
            })
            .unwrap();
        let edited = editor.to_clip().unwrap();
        assert_eq!(edited.tracks()[0].keyframes()[1].value, value);
        assert_eq!(edited.tracks()[0].keyframes()[1].easing, Easing::SineInOut);
        assert_eq!(edited.mode(), PropertyPlaybackMode::PingPong);
        assert_eq!(edited.duration(), original.duration());
        editor.undo().unwrap();
        assert_eq!(editor.to_clip().unwrap(), original);
        assert!(!editor.is_dirty());
        editor.redo().unwrap();
        editor.save().unwrap();
        assert_eq!(
            AnimationTimelineSession::open(&path)
                .unwrap()
                .to_clip()
                .unwrap(),
            edited
        );
        std::fs::write(&path, source).unwrap();
        assert!(matches!(editor.save(), Err(Error::ExternalModification(_))));
    }

    #[test]
    fn channel_edits_and_moves_preserve_exact_source_times_and_other_channels() {
        let mut editor = session();
        editor
            .apply(SetKeyChannel {
                track_index: 2,
                key_index: 0,
                channel: 1,
                value: 9.,
            })
            .unwrap();
        let edited = editor.to_clip().unwrap();
        assert_eq!(
            edited.tracks()[2].keyframes()[0].value,
            KeyframeValue::Vec3(nara_core::Vec3::new(1., 9., 3.))
        );
        assert_eq!(edited.tracks()[0], editor.source.tracks()[0]);
        assert_eq!(edited.markers(), editor.source.markers());
        editor
            .apply(MoveKey {
                track_index: 2,
                key_index: 0,
                time_ms: 700,
            })
            .unwrap();
        let moved = editor.to_clip().unwrap();
        assert_eq!(
            moved.tracks()[2].keyframes()[1].value,
            edited.tracks()[2].keyframes()[0].value
        );
        assert_eq!(
            moved.tracks()[2].keyframes()[1].time,
            Duration::from_millis(700)
        );
        editor.undo().unwrap();
        assert_eq!(editor.to_clip().unwrap(), edited);
        editor.redo().unwrap();
        assert_eq!(editor.to_clip().unwrap(), moved);
    }

    #[test]
    fn four_channels_survive_hermite_moves_insert_delete_and_reopen() {
        use nara_core::{Color, Vec4};
        let template = session().source.tracks()[2].clone();
        for value in [
            KeyframeValue::Vec4(Vec4::new(1., 2., 3., 4.)),
            KeyframeValue::Color(Color::rgba(0.1, 0.2, 0.3, 0.4)),
        ] {
            let keys = [111_111_111, 800_000_007].map(|ns| {
                PropertyKeyframe::new(Duration::from_nanos(ns), value.clone(), Easing::Linear)
                    .with_tangents(value.clone(), value.clone())
            });
            let track = replace_keys(&template, keys.to_vec()).unwrap();
            let clip = PropertyAnimationClip::new(
                Duration::from_secs(1),
                PropertyPlaybackMode::Loop,
                vec![track],
                vec![],
            )
            .unwrap();
            let mut editor =
                AnimationTimelineSession::new("vector.anim.ron", clip.clone()).unwrap();
            editor
                .apply(InsertSampledKey {
                    track_index: 0,
                    time_ms: 400,
                })
                .unwrap();
            editor
                .apply(SetKeyChannel {
                    track_index: 0,
                    key_index: 1,
                    channel: 3,
                    value: 0.75,
                })
                .unwrap();
            let edited = editor.to_clip().unwrap();
            assert_eq!(edited, editor.current);
            assert_eq!(&edited.tracks()[0].keyframes()[0], &keys[0]);
            assert_eq!(&edited.tracks()[0].keyframes()[2], &keys[1]);
            assert_eq!(component(&edited.tracks()[0].keyframes()[1].value, 3), 0.75);
            editor
                .apply(RemoveKey {
                    track_index: 0,
                    key_index: 1,
                })
                .unwrap();
            assert_eq!(editor.to_clip().unwrap(), clip);
            editor
                .apply(MoveKey {
                    track_index: 0,
                    key_index: 0,
                    time_ms: 900,
                })
                .unwrap();
            let moved = editor.to_clip().unwrap();
            assert_eq!(moved, editor.current);
            assert_eq!(
                PropertyAnimationClip::from_ron(&moved.to_ron().unwrap()).unwrap(),
                moved
            );
            editor.undo().unwrap();
            assert_eq!(editor.to_clip().unwrap(), clip);
        }
    }
}
