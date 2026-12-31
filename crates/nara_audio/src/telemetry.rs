//! Numeric render diagnostics. Transport positions and latency use output sample frames
//! unless a field explicitly specifies milliseconds. Unknown hardware counters stay absent.
use crate::{AudioEpoch, AudioMixer, LookaheadLimiterSettings};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct VoiceId {
    pub slot: u16,
    pub generation: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct AudioSourceKey(pub u64);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct AudioBusKey(pub u16);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ConcurrencyGroupId(pub u16);

#[derive(Debug, Clone, Copy, PartialEq, Default)]
#[cfg_attr(feature = "authoring", derive(serde::Serialize, serde::Deserialize))]
pub enum MasteringProfile {
    #[default]
    ProductionSafe,
    LowLatency,
    Custom(LookaheadLimiterSettings),
    Measurement,
}

#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct MasterMeterSnapshot {
    pub pre_limiter_peak: f32,
    pub post_limiter_peak: f32,
    pub gain_reduction_db: f32,
    pub nonfinite_samples: u64,
    pub hard_clip_samples: u64,
    pub limiter_delay_frames: u32,
    pub rendered_frame: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VoiceAdmissionOutcome {
    Admitted,
    Promoted,
    Virtualized,
    Demoted,
    Stolen,
    Deferred,
    Rejected,
    Cancelled,
    Deduplicated,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VoiceDecisionReason {
    Accepted,
    BelowAudibilityThreshold,
    PausedRoute,
    MutedRoute,
    GlobalPhysicalLimit,
    VirtualLimit,
    BusLimit,
    GroupLimit,
    EmitterLimit,
    Cooldown,
    ProtectedReservation,
    LowerPriority,
    EqualPriority,
    DecoderLimit,
    StreamOpenFailed,
    StreamSourceChanged,
    StreamDecodeFailed,
    StreamWorkerFailed,
    InvalidStreamSettings,
    SoundPreparationFailed,
    DspMemoryLimit,
    RetirementLimit,
    CommandRingFull,
    AssetNotResident,
    InvalidRoute,
    PendingGesture,
    ExpiredIntent,
    RollbackDuplicate,
    RollbackInvalidated,
    StaleEpoch,
    StaleGeneration,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct VoiceAdmissionDecision {
    pub request_id: u64,
    pub source: AudioSourceKey,
    pub voice: Option<VoiceId>,
    pub outcome: VoiceAdmissionOutcome,
    pub reason: VoiceDecisionReason,
    pub victim: Option<VoiceId>,
    pub candidate_priority: u8,
    pub incumbent_priority: Option<u8>,
    pub effective_gain: f32,
    pub bus: AudioBusKey,
    pub group: Option<ConcurrencyGroupId>,
    pub sim_tick: Option<u64>,
    pub render_frame: u64,
    pub epoch: AudioEpoch,
}

#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct AudioTransportSnapshot {
    pub sample_rate: u32,
    pub rendered_frame: u64,
    pub estimated_audible_frame: Option<u64>,
    pub estimated_latency_ms: Option<f32>,
}

#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct AudioVoiceSummary {
    pub physical: u32,
    pub virtual_voices: u32,
    pub retiring: u32,
    pub promotions: u64,
    pub demotions: u64,
    pub stolen: u64,
    pub rejected: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct AudioMusicSnapshot {
    pub state_id: Option<u32>,
    pub pending_id: Option<u32>,
    pub transition_frame: Option<u64>,
    pub beat: u64,
    pub bar: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct AudioRollbackSnapshot {
    /// Successful bindings, including voices still waiting for a gesture or render block.
    pub admissions: u64,
    pub confirmed_tick: Option<u64>,
    pub pending: u32,
    pub deduplicated: u64,
    pub cancelled: u64,
    pub duplicate_starts: u64,
    pub grace_fades: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct AudioAcousticsSnapshot {
    pub ray_budget: u32,
    pub rays_used: u32,
    pub deferred: u32,
    pub active_zones: u32,
    pub wet_sends: u32,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct AudioRealtimeSnapshot {
    pub command_capacity: usize,
    pub command_backlog: usize,
    pub command_high_watermark: usize,
    pub late_commands: u64,
    pub rejected_commands: u64,
    pub retirement_backlog: usize,
    pub native_connected: Option<bool>,
    pub reopens: Option<u64>,
    pub reopen_failures: Option<u64>,
    pub underruns: Option<u64>,
    pub underrun_frames: Option<u64>,
    pub buffered_frames: Option<u32>,
    pub target_buffer_frames: Option<u32>,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum AudioWhyDecision {
    Voice {
        event_id: u64,
        requested_frame: u64,
        decision: VoiceAdmissionDecision,
        group_limit: Option<u32>,
        active_in_group: Option<u32>,
        candidate_gain_db: Option<f32>,
    },
    SidechainActive {
        event_id: u64,
        bus_id: AudioBusKey,
        sidechain_bus_id: AudioBusKey,
        threshold_db: f32,
        detector_db: f32,
        gain_reduction_db: f32,
        attack_frames: u32,
        release_frames: u32,
    },
}

impl AudioWhyDecision {
    pub fn event_id(&self) -> u64 {
        match self {
            Self::Voice { event_id, .. } | Self::SidechainActive { event_id, .. } => *event_id,
        }
    }
}

impl Default for AudioRealtimeSnapshot {
    fn default() -> Self {
        Self {
            command_capacity: crate::realtime::COMMAND_CAPACITY,
            command_backlog: 0,
            command_high_watermark: 0,
            late_commands: 0,
            rejected_commands: 0,
            retirement_backlog: 0,
            native_connected: None,
            reopens: None,
            reopen_failures: None,
            underruns: None,
            underrun_frames: None,
            buffered_frames: None,
            target_buffer_frames: None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct AudioCausalSnapshot {
    pub available: bool,
    pub audio_epoch: Option<AudioEpoch>,
    pub transport: AudioTransportSnapshot,
    pub voices: AudioVoiceSummary,
    pub profile: MasteringProfile,
    pub master: MasterMeterSnapshot,
    pub realtime: AudioRealtimeSnapshot,
    pub music: AudioMusicSnapshot,
    pub rollback: AudioRollbackSnapshot,
    pub acoustics: AudioAcousticsSnapshot,
}

impl AudioCausalSnapshot {
    pub fn unavailable() -> Self {
        Self::default()
    }
}

impl AudioMixer {
    /// Output, command and mastering measurements from the main-track renderer.
    pub fn causal_snapshot(&self) -> AudioCausalSnapshot {
        let device = self.backend_diagnostics();
        let Ok(render) = self.render_control() else {
            return AudioCausalSnapshot::unavailable();
        };
        let master = render.meter();
        let mut realtime = render.snapshot();
        realtime.native_connected = device.native_connected;
        realtime.reopens = device.reopens;
        realtime.reopen_failures = device.reopen_failures;
        if device.native_connected.is_some() {
            realtime.underruns = Some(device.underrun_count);
        }
        if device.context_state.is_some() {
            realtime.underruns = Some(device.underrun_count);
            realtime.underrun_frames = Some(device.underrun_frames);
            realtime.buffered_frames = Some(device.buffered_frames as u32);
            realtime.target_buffer_frames = Some(device.target_buffer_frames as u32);
        }
        AudioCausalSnapshot {
            available: true,
            audio_epoch: Some(render.epoch()),
            transport: AudioTransportSnapshot {
                sample_rate: render.sample_rate(),
                rendered_frame: master.rendered_frame,
                estimated_latency_ms: device.estimated_output_latency_ms.map(|v| v as f32),
                estimated_audible_frame: device.estimated_output_latency_ms.map(|ms| {
                    master
                        .rendered_frame
                        .saturating_sub((ms * render.sample_rate() as f64 / 1000.).round() as u64)
                        .saturating_sub(master.limiter_delay_frames as u64)
                        .saturating_sub(self.graph_latency_frames())
                }),
            },
            profile: self.mastering_profile(),
            master,
            realtime,
            voices: self.voice_totals().voices,
            rollback: AudioRollbackSnapshot {
                duplicate_starts: self
                    .rollback_duplicates
                    .load(std::sync::atomic::Ordering::Acquire),
                ..self.rollback
            },
            acoustics: self.acoustics,
            music: self
                .music
                .upgrade()
                .map(|m| m.snapshot())
                .unwrap_or_default(),
        }
    }

    /// Accepts an admission event ID or a live graph key from [Self::sidechain_target_id].
    pub fn causal_why(&self, target_id: u64) -> Option<AudioWhyDecision> {
        if target_id >> 63 != 0 {
            return self.sidechain_why(target_id);
        }
        self.voice_decisions()
            .into_iter()
            .find(|d| d.request_id == target_id)
            .map(|decision| {
                let (group_limit, active_in_group) = self.decision_group(decision.group);
                AudioWhyDecision::Voice {
                    event_id: target_id,
                    requested_frame: decision.render_frame,
                    decision,
                    group_limit,
                    active_in_group,
                    candidate_gain_db: (decision.effective_gain > 0.)
                        .then(|| 20. * decision.effective_gain.log10()),
                }
            })
    }
}
