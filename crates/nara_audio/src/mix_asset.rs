use std::collections::{BTreeMap, BTreeSet, TryReserveError};

use nara_asset::{AssetLoadContext, AssetLoader, NpakEntryKind, RuntimeAssetMode};

use crate::{
    AudioBusId, BusEffectConfig, DspParameterError, LookaheadLimiterSettings, MAX_AUDIO_BUSES,
    MAX_EFFECTS_PER_BUS, MAX_SEND_TRACKS, ReverbSendConfig, dsp::finite_range,
    mixer::DEFAULT_BUSES,
};

#[cfg(feature = "authoring")]
mod authoring;
mod cooked;
pub(crate) mod definitions;
pub use definitions::*;

#[cfg(feature = "authoring")]
pub use authoring::register_audio_mix_importer;

const VERSION: u16 = 1;
const MAX_NAME_BYTES: usize = 128;
const MAX_SNAPSHOTS: usize = 32;
pub const MAX_AUDIO_MIX_SOURCE_BYTES: usize = 2 * 1024 * 1024;
pub const MAX_AUDIO_MIX_COOKED_BYTES: usize = 8 * 1024 * 1024;

/// Source model for `.audiomix.ron` v1 and for mixes built in Rust.
///
/// Gain and send levels are linear. `master`, `sfx`, `bgm`, and `voice` are implicit snapshot and
/// ducking targets. Specify a bus definition to add inserts or initial routing to a built-in bus.
/// A mix supports 32 snapshots and names of up to 128 UTF-8 bytes.
#[derive(Clone, Debug, PartialEq)]
#[cfg_attr(feature = "authoring", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "authoring", serde(deny_unknown_fields))]
pub struct AudioMixSource {
    pub version: u16,
    #[cfg_attr(feature = "authoring", serde(default))]
    pub master: MasterDef,
    #[cfg_attr(feature = "authoring", serde(default))]
    pub auxes: Vec<AudioAuxDef>,
    #[cfg_attr(feature = "authoring", serde(default))]
    pub sends: Vec<AudioSendDef>,
    #[cfg_attr(feature = "authoring", serde(default))]
    pub sidechains: Vec<SidechainDef>,
    #[cfg_attr(feature = "authoring", serde(default))]
    pub groups: Vec<ConcurrencyGroupDef>,
    #[cfg_attr(feature = "authoring", serde(default))]
    pub music: Option<MusicDirectorDef>,
    #[cfg_attr(feature = "authoring", serde(default))]
    pub reverb_sends: Vec<ReverbSendDef>,
    #[cfg_attr(feature = "authoring", serde(default))]
    pub buses: Vec<AudioBusDef>,
    #[cfg_attr(
        feature = "authoring",
        serde(default, deserialize_with = "authoring::unique_map")
    )]
    pub snapshots: BTreeMap<String, AudioMixSnapshot>,
}

impl Default for AudioMixSource {
    fn default() -> Self {
        Self {
            version: VERSION,
            master: Default::default(),
            auxes: Default::default(),
            sends: Default::default(),
            sidechains: Default::default(),
            groups: Default::default(),
            music: Default::default(),
            reverb_sends: Vec::new(),
            buses: Vec::new(),
            snapshots: BTreeMap::new(),
        }
    }
}

#[cfg(feature = "authoring")]
fn unity() -> f32 {
    1.0
}

/// Names a wet-only reverb return.
#[derive(Clone, Debug, PartialEq)]
#[cfg_attr(feature = "authoring", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "authoring", serde(deny_unknown_fields))]
pub struct ReverbSendDef {
    pub name: String,
    #[cfg_attr(feature = "authoring", serde(default))]
    pub config: ReverbSendConfig,
}

/// A bus's initial gain, insert chain, send levels, and sidechain.
#[derive(Clone, Debug, PartialEq)]
#[cfg_attr(feature = "authoring", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "authoring", serde(deny_unknown_fields))]
pub struct AudioBusDef {
    #[cfg_attr(feature = "authoring", serde(default = "master_name"))]
    pub parent: String,
    #[cfg_attr(feature = "authoring", serde(default))]
    pub voice_limit: Option<u16>,
    pub name: String,
    #[cfg_attr(feature = "authoring", serde(default = "unity"))]
    pub volume: f32,
    #[cfg_attr(feature = "authoring", serde(default))]
    pub effects: Vec<BusEffectConfig>,
    #[cfg_attr(
        feature = "authoring",
        serde(default, deserialize_with = "authoring::unique_map")
    )]
    pub send_levels: BTreeMap<String, f32>,
    #[cfg_attr(feature = "authoring", serde(default))]
    pub ducking: Option<BusDuckingDef>,
}

/// A sidechain with attack and release expressed in milliseconds.
#[derive(Clone, Debug, PartialEq)]
#[cfg_attr(feature = "authoring", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "authoring", serde(deny_unknown_fields))]
pub struct BusDuckingDef {
    pub trigger: String,
    pub threshold: f32,
    pub duck_gain: f32,
    pub attack_ms: f32,
    pub release_ms: f32,
}

/// Sparse overrides for a mix. Omitted controls keep their current targets.
#[derive(Clone, Debug, Default, PartialEq)]
#[cfg_attr(feature = "authoring", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "authoring", serde(default, deny_unknown_fields))]
pub struct AudioMixSnapshot {
    #[cfg_attr(
        feature = "authoring",
        serde(deserialize_with = "authoring::unique_map")
    )]
    pub buses: BTreeMap<String, AudioBusSnapshot>,
    pub master_limiter_enabled: Option<bool>,
}

/// Overrides for a named bus, including `master`. Master has no outgoing send routes.
#[derive(Clone, Debug, Default, PartialEq)]
#[cfg_attr(feature = "authoring", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "authoring", serde(default, deny_unknown_fields))]
pub struct AudioBusSnapshot {
    pub volume: Option<f32>,
    pub muted: Option<bool>,
    /// Overrides indexed into the bus's ordered insert chain.
    #[cfg_attr(
        feature = "authoring",
        serde(deserialize_with = "authoring::unique_map")
    )]
    pub effects: BTreeMap<u16, BusEffectSnapshot>,
    #[cfg_attr(
        feature = "authoring",
        serde(deserialize_with = "authoring::unique_map")
    )]
    pub send_levels: BTreeMap<String, f32>,
}

/// Smoothly changes an insert's mix and/or bypass. Bypass retains the mix for re-enabling.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
#[cfg_attr(feature = "authoring", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "authoring", serde(default, deny_unknown_fields))]
pub struct BusEffectSnapshot {
    pub cutoff_hz: Option<f32>,
    pub mix: Option<f32>,
    pub bypassed: Option<bool>,
}

/// A validated mix graph. Send and bus definitions are stored in name order.
#[derive(Clone, Debug, PartialEq)]
pub struct AudioMixAsset(AudioMixSource);

impl AudioMixAsset {
    /// Cook admission uses the engine reference rate. Devices repeat the
    /// preparation check against their actual format and live DSP reservations.
    fn from_document(source: AudioMixSource) -> Result<Self, AudioMixError> {
        let graph = crate::AudioMixGraph::compile(&source)?;
        graph.prepare(48_000)?;
        Ok(Self(graph.into_source()))
    }
    #[must_use]
    pub fn source(&self) -> &AudioMixSource {
        &self.0
    }

    #[must_use]
    pub fn snapshot(&self, name: &str) -> Option<&AudioMixSnapshot> {
        self.0.snapshots.get(name)
    }
}

impl TryFrom<AudioMixSource> for AudioMixAsset {
    type Error = AudioMixError;

    fn try_from(source: AudioMixSource) -> Result<Self, Self::Error> {
        Self::from_document(source)
    }
}

#[derive(Debug, thiserror::Error)]
pub enum AudioMixError {
    #[error("audio graph cycle {path:?}")]
    Cycle {
        path: Vec<crate::GraphEdgeDescription>,
    },
    #[error("invalid audio route from {from} to {target}")]
    InvalidRoute { from: String, target: String },
    #[error("invalid audio graph parameter {0}")]
    InvalidParameter(&'static str),
    #[error("audio graph latency {frames} exceeds {limit} frames")]
    LatencyExceeded { frames: usize, limit: usize },
    #[error("graph DSP budget exceeded ({required} > {available})")]
    DspBudgetExceeded { required: usize, available: usize },
    #[error("unsupported audio mix version {0}")]
    UnsupportedVersion(u16),
    #[error("invalid NAMX audio mix ({0})")]
    InvalidCooked(&'static str),
    #[error("audio mix input is {actual} bytes, exceeding the {limit}-byte limit")]
    TooLarge { actual: usize, limit: usize },
    #[error("could not allocate audio mix data ({0})")]
    Allocation(#[from] TryReserveError),
    #[error("audio mix has more than {limit} {collection}")]
    Capacity {
        collection: &'static str,
        limit: usize,
    },
    #[error(
        "{kind} name '{name}' must contain a non-whitespace character and fit in {MAX_NAME_BYTES} bytes"
    )]
    InvalidName { kind: &'static str, name: String },
    #[error("duplicate {kind} name '{name}' in audio mix")]
    DuplicateName { kind: &'static str, name: String },
    #[error("the master bus is defined through the audio mix's master fields")]
    ReservedMasterBus,
    #[error("the master bus has no outgoing send routes")]
    MasterSend,
    #[error("a snapshot requests a final master limiter that the mix does not install")]
    MissingMasterLimiter,
    #[error("audio mix references unknown bus '{0}'")]
    UnknownBus(String),
    #[error("audio mix references unknown send '{0}'")]
    UnknownSend(String),
    #[error("audio mix references unknown DSP insert {index} on bus '{bus}'")]
    UnknownEffect { bus: String, index: u16 },
    #[error("audio bus '{0}' cannot duck itself")]
    SelfDucking(String),
    #[error(transparent)]
    InvalidDspEffect(#[from] DspParameterError),
    #[cfg(feature = "authoring")]
    #[error("audio mix source is not UTF-8 ({0})")]
    SourceUtf8(#[from] std::str::Utf8Error),
    #[cfg(feature = "authoring")]
    #[error("invalid audio mix source ({0})")]
    InvalidSource(#[from] ron::error::SpannedError),
    #[cfg(not(feature = "authoring"))]
    #[error("loading .audiomix.ron requires the authoring feature")]
    SourceRequiresAuthoring,
}

pub(crate) fn validate(source: &AudioMixSource) -> Result<(), AudioMixError> {
    if source.version != VERSION {
        return Err(AudioMixError::UnsupportedVersion(source.version));
    }
    check_count("send tracks", source.reverb_sends.len(), MAX_SEND_TRACKS)?;
    check_count("buses", source.buses.len(), MAX_AUDIO_BUSES)?;
    check_count("snapshots", source.snapshots.len(), MAX_SNAPSHOTS)?;
    finite_range("master_volume", source.master.volume, 0.0..=2.0)?;
    if let Some(limiter) = source.master.limiter() {
        limiter.validate()?;
    }
    validate_effects(&source.master.effects)?;

    let mut send_names = BTreeSet::new();
    for send in &source.reverb_sends {
        insert_name(&mut send_names, "send", &send.name)?;
        send.config.validate()?;
    }
    let master = AudioBusId::MASTER;
    let mut bus_effect_counts = BTreeMap::from([(master.as_str(), source.master.effects.len())]);
    for bus in &DEFAULT_BUSES {
        bus_effect_counts.insert(bus.as_str(), 0);
    }
    let mut defined_buses = BTreeSet::new();
    for bus in &source.buses {
        insert_name(&mut defined_buses, "bus", &bus.name)?;
        if bus.name == master.as_str() {
            return Err(AudioMixError::ReservedMasterBus);
        }
        finite_range("bus volume", bus.volume, 0.0..=2.0)?;
        validate_effects(&bus.effects)?;
        validate_send_levels(&bus.send_levels, &send_names)?;
        bus_effect_counts.insert(bus.name.as_str(), bus.effects.len());
    }
    check_count(
        "buses including built-ins",
        bus_effect_counts.len() - 1,
        MAX_AUDIO_BUSES,
    )?;

    for bus in &source.buses {
        if let Some(ducking) = &bus.ducking {
            if !bus_effect_counts.contains_key(ducking.trigger.as_str()) {
                return Err(AudioMixError::UnknownBus(ducking.trigger.clone()));
            }
            if ducking.trigger == bus.name {
                return Err(AudioMixError::SelfDucking(bus.name.clone()));
            }
            finite_range("ducking threshold", ducking.threshold, 0.0..=f32::MAX)?;
            finite_range("duck_gain", ducking.duck_gain, 0.0..=1.0)?;
            finite_range("ducking attack_ms", ducking.attack_ms, 0.0..=60_000.0)?;
            finite_range("ducking release_ms", ducking.release_ms, 0.0..=60_000.0)?;
        }
    }
    for aux in &source.auxes {
        validate_name("aux", &aux.name)?;
        if bus_effect_counts
            .insert(&aux.name, aux.effects.len())
            .is_some()
        {
            return Err(AudioMixError::DuplicateName {
                kind: "node",
                name: aux.name.clone(),
            });
        }
        finite_range("aux volume", aux.volume, 0.0..=2.0)?;
        validate_effects(&aux.effects)?;
    }
    for (name, snapshot) in &source.snapshots {
        validate_name("snapshot", name)?;
        validate_snapshot(
            snapshot,
            &bus_effect_counts,
            &send_names,
            source.master.limiter().is_some(),
        )?;
    }
    Ok(())
}

fn validate_snapshot(
    snapshot: &AudioMixSnapshot,
    bus_effect_counts: &BTreeMap<&str, usize>,
    send_names: &BTreeSet<&str>,
    has_limiter: bool,
) -> Result<(), AudioMixError> {
    check_count(
        "snapshot bus overrides",
        snapshot.buses.len(),
        MAX_AUDIO_BUSES + 9,
    )?;
    if snapshot.master_limiter_enabled.is_some() && !has_limiter {
        return Err(AudioMixError::MissingMasterLimiter);
    }
    for (name, bus) in &snapshot.buses {
        let count = bus_effect_counts
            .get(name.as_str())
            .ok_or_else(|| AudioMixError::UnknownBus(name.clone()))?;
        if let Some(volume) = bus.volume {
            finite_range("snapshot volume", volume, 0.0..=2.0)?;
        }
        if name == AudioBusId::MASTER.as_str() && !bus.send_levels.is_empty() {
            return Err(AudioMixError::MasterSend);
        }
        validate_send_levels(&bus.send_levels, send_names)?;
        check_count(
            "snapshot insert overrides",
            bus.effects.len(),
            MAX_EFFECTS_PER_BUS,
        )?;
        for (&index, effect) in &bus.effects {
            if usize::from(index) >= *count {
                return Err(AudioMixError::UnknownEffect {
                    bus: name.clone(),
                    index,
                });
            }
            if let Some(hz) = effect.cutoff_hz {
                crate::dsp::validate_frequency("cutoff_hz", hz)?;
            }
            if let Some(mix) = effect.mix {
                crate::dsp::validate_mix(mix)?;
            }
        }
    }
    Ok(())
}

fn validate_effects(effects: &[BusEffectConfig]) -> Result<(), AudioMixError> {
    check_count("DSP inserts per bus", effects.len(), MAX_EFFECTS_PER_BUS)?;
    for effect in effects {
        effect.validate()?;
    }
    Ok(())
}

fn validate_send_levels(
    levels: &BTreeMap<String, f32>,
    reverb_sends: &BTreeSet<&str>,
) -> Result<(), AudioMixError> {
    check_count("send levels per bus", levels.len(), MAX_SEND_TRACKS)?;
    for (send, &level) in levels {
        if !reverb_sends.contains(send.as_str()) {
            return Err(AudioMixError::UnknownSend(send.clone()));
        }
        finite_range("send level", level, 0.0..=2.0)?;
    }
    Ok(())
}

pub(crate) fn check_count(
    collection: &'static str,
    count: usize,
    limit: usize,
) -> Result<(), AudioMixError> {
    if count > limit {
        return Err(AudioMixError::Capacity { collection, limit });
    }
    Ok(())
}

fn check_bytes(actual: usize, limit: usize) -> Result<(), AudioMixError> {
    if actual > limit {
        return Err(AudioMixError::TooLarge { actual, limit });
    }
    Ok(())
}

fn validate_name(kind: &'static str, name: &str) -> Result<(), AudioMixError> {
    if name.len() > MAX_NAME_BYTES || name.trim().is_empty() {
        return Err(AudioMixError::InvalidName {
            kind,
            name: name.chars().take(MAX_NAME_BYTES).collect(),
        });
    }
    Ok(())
}

pub(crate) fn insert_name<'a>(
    names: &mut BTreeSet<&'a str>,
    kind: &'static str,
    name: &'a str,
) -> Result<(), AudioMixError> {
    validate_name(kind, name)?;
    if !names.insert(name) {
        return Err(AudioMixError::DuplicateName {
            kind,
            name: name.to_owned(),
        });
    }
    Ok(())
}

/// Loads NAMX v1 assets and, with `authoring`, `.audiomix.ron` sources.
#[derive(Clone, Copy, Debug, Default)]
pub struct AudioMixLoader;

impl AssetLoader for AudioMixLoader {
    type Asset = AudioMixAsset;
    type Error = AudioMixError;

    fn cooked_kind(&self) -> Option<NpakEntryKind> {
        Some(NpakEntryKind::AudioMix)
    }

    fn load(
        &self,
        bytes: &[u8],
        context: &mut AssetLoadContext<'_>,
    ) -> Result<AudioMixAsset, AudioMixError> {
        let mix = match context.mode() {
            RuntimeAssetMode::Cooked => AudioMixAsset::from_cooked(bytes),
            #[cfg(feature = "authoring")]
            RuntimeAssetMode::Source => authoring::from_source_bytes(bytes),
            #[cfg(not(feature = "authoring"))]
            RuntimeAssetMode::Source => Err(AudioMixError::SourceRequiresAuthoring),
        }?;
        for edge in mix.audio_edges() {
            context.record_dependency(edge);
        }
        Ok(mix)
    }
}
