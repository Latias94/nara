use super::{COMMAND_CAPACITY, VOICES};
use crate::{LookaheadLimiterSettings, MasterMeterSnapshot, MasteringProfile};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};

impl MasteringProfile {
    pub(crate) fn settings(self) -> Option<LookaheadLimiterSettings> {
        let (lookahead_ms, attack_ms) = match self {
            Self::ProductionSafe => (5., 2.),
            Self::LowLatency => (1., 0.5),
            Self::Measurement => return None,
            Self::Custom(settings) => return Some(settings),
        };
        Some(LookaheadLimiterSettings {
            ceiling_db: -1.,
            lookahead_ms,
            attack_ms,
            release_ms: 60.,
            enabled: true,
        })
    }
}

pub(super) struct Shared {
    #[cfg(all(test, feature = "device"))]
    pub exit_signal: std::sync::OnceLock<std::thread::Thread>,
    pub epoch: std::sync::Arc<AtomicU64>,
    pub plan: AtomicU64,
    pub prepared: AtomicU32,
    pub adopted: AtomicU32,
    pub format: AtomicU64,
    pub position_ns: AtomicU64,
    pub horizon: AtomicU64,
    pub stopped: Box<[AtomicU32]>,
    pub cancelled: Box<[AtomicBool]>,
    pub maintenance: AtomicBool,
    pub silence: AtomicBool,
    pub fatal: std::sync::Arc<AtomicBool>,
    pub late: AtomicU64,
    pub stale: AtomicU64,
    pub physical: AtomicU32,
    pub meter: Meter,
}

impl Default for Shared {
    fn default() -> Self {
        Self {
            #[cfg(all(test, feature = "device"))]
            exit_signal: Default::default(),
            epoch: AtomicU64::new(1).into(),
            plan: AtomicU64::new(1),
            prepared: AtomicU32::new(0),
            adopted: AtomicU32::new(0),
            format: AtomicU64::new(48_000),
            position_ns: AtomicU64::new(0),
            horizon: AtomicU64::new(0),
            stopped: (0..VOICES).map(|_| AtomicU32::new(0)).collect(),
            cancelled: (0..COMMAND_CAPACITY)
                .map(|_| AtomicBool::new(false))
                .collect(),
            maintenance: AtomicBool::new(false),
            silence: AtomicBool::new(false),
            fatal: Default::default(),
            late: AtomicU64::new(0),
            stale: AtomicU64::new(0),
            physical: AtomicU32::new(0),
            meter: Meter::default(),
        }
    }
}

#[derive(Default)]
pub(super) struct Meter {
    pre: AtomicU32,
    post: AtomicU32,
    reduction: AtomicU32,
    invalid: AtomicU64,
    clips: AtomicU64,
    delay: AtomicU32,
    frames: AtomicU64,
}

impl Meter {
    pub fn set_delay(&self, frames: u32) {
        self.delay.store(frames, Ordering::Relaxed);
    }
    pub fn publish(&self, s: MasterMeterSnapshot) {
        self.pre
            .fetch_max(s.pre_limiter_peak.to_bits(), Ordering::Relaxed);
        self.post
            .fetch_max(s.post_limiter_peak.to_bits(), Ordering::Relaxed);
        self.reduction
            .fetch_max(s.gain_reduction_db.to_bits(), Ordering::Relaxed);
        self.invalid
            .fetch_add(s.nonfinite_samples, Ordering::Relaxed);
        self.clips.fetch_add(s.hard_clip_samples, Ordering::Relaxed);
        self.delay.store(s.limiter_delay_frames, Ordering::Relaxed);
        self.frames.store(s.rendered_frame, Ordering::Release);
    }

    pub fn read(&self) -> MasterMeterSnapshot {
        MasterMeterSnapshot {
            rendered_frame: self.frames.load(Ordering::Acquire),
            pre_limiter_peak: f32::from_bits(self.pre.load(Ordering::Relaxed)),
            post_limiter_peak: f32::from_bits(self.post.load(Ordering::Relaxed)),
            gain_reduction_db: f32::from_bits(self.reduction.load(Ordering::Relaxed)),
            nonfinite_samples: self.invalid.load(Ordering::Relaxed),
            hard_clip_samples: self.clips.load(Ordering::Relaxed),
            limiter_delay_frames: self.delay.load(Ordering::Relaxed),
        }
    }
}
impl Shared {
    pub(super) fn output_epoch(&self) -> crate::AudioEpoch {
        crate::AudioEpoch::new(
            std::num::NonZeroU64::new(self.epoch.load(std::sync::atomic::Ordering::Acquire))
                .expect("nonzero output epoch"),
        )
    }
}
