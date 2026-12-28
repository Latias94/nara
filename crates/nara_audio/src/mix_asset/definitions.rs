use super::*;
use crate::MasteringProfile;
use nara_asset::AssetProductRef;
use nara_core::AssetId;

pub(super) fn master_name() -> String {
    "master".into()
}
#[derive(Clone, Debug, PartialEq)]
#[cfg_attr(
    feature = "authoring",
    derive(serde::Serialize, serde::Deserialize),
    serde(deny_unknown_fields)
)]
#[cfg_attr(feature = "authoring", serde(default))]
pub struct MasterDef {
    pub volume: f32,
    pub effects: Vec<BusEffectConfig>,
    /// None retains the device's safety profile.
    pub profile: Option<MasteringProfile>,
}
impl Default for MasterDef {
    fn default() -> Self {
        Self {
            volume: 1.,
            effects: vec![],
            profile: None,
        }
    }
}
impl MasterDef {
    pub(crate) fn limiter(&self) -> Option<LookaheadLimiterSettings> {
        self.profile.and_then(MasteringProfile::settings)
    }
}
impl Default for AudioBusDef {
    fn default() -> Self {
        Self {
            name: String::new(),
            parent: master_name(),
            volume: 1.,
            effects: vec![],
            send_levels: BTreeMap::new(),
            ducking: None,
            voice_limit: None,
        }
    }
}
#[derive(Clone, Debug, PartialEq)]
#[cfg_attr(
    feature = "authoring",
    derive(serde::Serialize, serde::Deserialize),
    serde(deny_unknown_fields)
)]
pub struct AudioAuxDef {
    pub name: String,
    #[cfg_attr(feature = "authoring", serde(default = "master_name"))]
    pub output: String,
    #[cfg_attr(feature = "authoring", serde(default = "unity"))]
    pub volume: f32,
    #[cfg_attr(feature = "authoring", serde(default))]
    pub effects: Vec<BusEffectConfig>,
}
#[derive(Clone, Debug, PartialEq)]
#[cfg_attr(
    feature = "authoring",
    derive(serde::Serialize, serde::Deserialize),
    serde(deny_unknown_fields)
)]
#[derive(Copy, Eq, PartialOrd, Ord, Default)]
pub enum SendTapPoint {
    PreFader = 0,
    #[default]
    PostFader = 1,
    PostPathGain = 2,
}
#[derive(Clone, Debug, PartialEq)]
#[cfg_attr(
    feature = "authoring",
    derive(serde::Serialize, serde::Deserialize),
    serde(deny_unknown_fields)
)]
pub struct AudioSendDef {
    pub source: String,
    pub target_aux: String,
    #[cfg_attr(feature = "authoring", serde(default))]
    pub tap: SendTapPoint,
    #[cfg_attr(feature = "authoring", serde(default = "unity"))]
    pub gain: f32,
}
#[derive(Clone, Debug, PartialEq)]
#[cfg_attr(
    feature = "authoring",
    derive(serde::Serialize, serde::Deserialize),
    serde(deny_unknown_fields)
)]
pub struct SidechainDef {
    pub detector: String,
    pub target: String,
    pub threshold_db: f32,
    pub reduction_db: f32,
    pub attack_ms: f32,
    pub release_ms: f32,
}
#[derive(Clone, Debug, PartialEq)]
#[cfg_attr(
    feature = "authoring",
    derive(serde::Serialize, serde::Deserialize),
    serde(deny_unknown_fields)
)]
pub struct ConcurrencyGroupDef {
    pub name: String,
    pub voice_limit: u16,
    pub buses: Vec<String>,
}
#[derive(Clone, Debug, PartialEq)]
#[cfg_attr(
    feature = "authoring",
    derive(serde::Serialize, serde::Deserialize),
    serde(deny_unknown_fields)
)]
#[derive(Copy, Default, Eq, Ord, PartialOrd)]
pub enum MusicSourceMode {
    #[default]
    Resident = 0,
    Streaming = 1,
}
#[derive(Clone, Debug, PartialEq)]
#[cfg_attr(
    feature = "authoring",
    derive(serde::Serialize, serde::Deserialize),
    serde(deny_unknown_fields)
)]
pub struct MusicStemDef {
    pub name: String,
    pub clip: AssetId,
    #[cfg_attr(feature = "authoring", serde(default))]
    pub mode: MusicSourceMode,
}
pub type MusicStingerDef = MusicStemDef;
#[derive(Clone, Debug, PartialEq)]
#[cfg_attr(
    feature = "authoring",
    derive(serde::Serialize, serde::Deserialize),
    serde(deny_unknown_fields)
)]
#[derive(Copy)]
pub struct TempoDef {
    pub bpm_numerator: u32,
    pub bpm_denominator: u32,
    pub beats_per_bar: u16,
}
impl Default for TempoDef {
    fn default() -> Self {
        Self {
            bpm_numerator: 120,
            bpm_denominator: 1,
            beats_per_bar: 4,
        }
    }
}
#[derive(Clone, Debug, PartialEq)]
#[cfg_attr(
    feature = "authoring",
    derive(serde::Serialize, serde::Deserialize),
    serde(deny_unknown_fields)
)]
pub struct MusicMarkerDef {
    pub name: String,
    pub frame: u64,
}
#[derive(Clone, Debug, PartialEq)]
#[cfg_attr(
    feature = "authoring",
    derive(serde::Serialize, serde::Deserialize),
    serde(deny_unknown_fields)
)]
pub struct MusicSegmentDef {
    pub name: String,
    pub start_frame: u64,
    pub end_frame: u64,
    #[cfg_attr(feature = "authoring", serde(default))]
    pub loop_start: Option<u64>,
    #[cfg_attr(feature = "authoring", serde(default))]
    pub loop_end: Option<u64>,
    #[cfg_attr(feature = "authoring", serde(default))]
    pub markers: Vec<MusicMarkerDef>,
}
#[derive(Clone, Debug, PartialEq)]
#[cfg_attr(
    feature = "authoring",
    derive(serde::Serialize, serde::Deserialize),
    serde(deny_unknown_fields)
)]
pub struct MusicStateDef {
    pub name: String,
    pub segment: String,
    #[cfg_attr(
        feature = "authoring",
        serde(deserialize_with = "super::authoring::unique_map")
    )]
    pub weights: BTreeMap<String, f32>,
}
#[derive(Clone, Debug, PartialEq)]
#[cfg_attr(
    feature = "authoring",
    derive(serde::Serialize, serde::Deserialize),
    serde(deny_unknown_fields)
)]
pub struct MusicTransitionDef {
    pub from: String,
    pub to: String,
    #[cfg_attr(feature = "authoring", serde(default))]
    pub fade_ms: f32,
}
#[derive(Clone, Debug, PartialEq)]
#[cfg_attr(
    feature = "authoring",
    derive(serde::Serialize, serde::Deserialize),
    serde(deny_unknown_fields)
)]
#[derive(Default)]
#[cfg_attr(feature = "authoring", serde(default))]
pub struct MusicDirectorDef {
    pub tempo: TempoDef,
    pub initial_state: String,
    pub stems: Vec<MusicStemDef>,
    pub segments: Vec<MusicSegmentDef>,
    pub states: Vec<MusicStateDef>,
    pub transitions: Vec<MusicTransitionDef>,
    pub stingers: Vec<MusicStingerDef>,
}
impl MusicDirectorDef {
    pub(crate) fn canonicalize(&mut self) -> Result<(), AudioMixError> {
        let bad = AudioMixError::InvalidParameter;
        if self.tempo.bpm_numerator == 0
            || self.tempo.bpm_denominator == 0
            || self.tempo.beats_per_bar == 0
        {
            return Err(bad("tempo"));
        }
        macro_rules! named {
            ($list:expr,$max:expr,$kind:literal) => {{
                check_count($kind, $list.len(), $max)?;
                $list.sort_by(|a, b| a.name.cmp(&b.name));
                let mut names = BTreeSet::new();
                for item in &$list {
                    insert_name(&mut names, $kind, &item.name)?;
                }
                names
            }};
        }
        let stems = named!(self.stems, 32, "stem");
        named!(self.stingers, 64, "stinger");
        if self
            .stingers
            .iter()
            .any(|s| s.mode != MusicSourceMode::Resident)
        {
            return Err(bad("stingers require resident clips"));
        }
        for s in &mut self.segments {
            let valid = match (s.loop_start, s.loop_end) {
                (Some(a), Some(b)) => s.start_frame <= a && a < b && b <= s.end_frame,
                (None, None) => true,
                _ => false,
            };
            if !valid || s.start_frame >= s.end_frame {
                return Err(bad("segment range"));
            }
            named!(s.markers, 64, "marker");
            if s.markers
                .iter()
                .any(|m| !(s.start_frame..s.end_frame).contains(&m.frame))
            {
                return Err(bad("marker frame"));
            }
        }
        let segments = named!(self.segments, 128, "segment");
        let states = named!(self.states, 64, "state");
        if !(states.is_empty() && self.initial_state.is_empty()
            || states.contains(self.initial_state.as_str()))
        {
            return Err(bad("initial state"));
        }
        for state in &self.states {
            if !segments.contains(state.segment.as_str())
                || state.weights.keys().any(|k| !stems.contains(k.as_str()))
            {
                return Err(bad("state reference"));
            }
            for &weight in state.weights.values() {
                finite_range("stem weight", weight, 0.0..=1.0)?;
            }
        }
        check_count("transitions", self.transitions.len(), 256)?;
        self.transitions
            .sort_by(|a, b| (&a.from, &a.to).cmp(&(&b.from, &b.to)));
        let mut keys = BTreeSet::new();
        for t in &self.transitions {
            if !states.contains(t.from.as_str())
                || !states.contains(t.to.as_str())
                || !keys.insert((&t.from, &t.to))
            {
                return Err(bad("transition"));
            }
            finite_range("transition fade", t.fade_ms, 0.0..=60_000.)?;
        }
        Ok(())
    }
}
impl AudioMixAsset {
    /// A product can require both decoding modes. Keep both obligations until link validation.
    pub fn audio_references(&self) -> BTreeSet<(AssetProductRef, MusicSourceMode)> {
        self.source()
            .music
            .iter()
            .flat_map(|m| m.stems.iter().chain(&m.stingers))
            .map(|s| (AssetProductRef::primary(s.clip), s.mode))
            .collect()
    }
    pub fn audio_edges(&self) -> Vec<nara_asset::AssetDependencyEdge> {
        use nara_asset::{AssetDependencyEdge, AssetDependencyKind, NpakEntryKind};
        let refs = self.audio_references();
        self.audio_dependencies()
            .into_iter()
            .map(|target| {
                let kind = if refs.contains(&(target, MusicSourceMode::Resident)) {
                    AssetDependencyKind::Hard
                } else {
                    AssetDependencyKind::Weak
                };
                AssetDependencyEdge::new(target, Some(NpakEntryKind::Audio), kind)
            })
            .collect()
    }
    pub fn audio_dependencies(&self) -> Vec<AssetProductRef> {
        let mut deps: Vec<_> = self
            .audio_references()
            .into_iter()
            .map(|(id, _)| id)
            .collect();
        deps.dedup();
        deps
    }
}
