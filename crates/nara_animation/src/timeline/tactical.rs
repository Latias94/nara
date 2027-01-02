use super::{
    AudioCueMarker, CameraCutMarker, SignalMarker, TimelineAsset, TimelineError, TimelineTarget,
    TimelineTrack,
};
use nara_core::AssetId;

/// One attack on the timeline clock. The game resolves the attack signal payload to a
/// named clip or graph state and handles damage. Camera and audio use native markers.
#[derive(Clone, Debug)]
pub struct TacticalActionSequence {
    pub cut_in: TimelineTarget,
    pub overview: TimelineTarget,
    pub attack_clip: String,
    pub impact_audio: AssetId,
    pub damage_signal: String,
    pub cut_in_secs: f32,
    /// Time from the start of the attack clip to contact.
    pub windup_secs: f32,
    pub hit_stop_secs: f32,
    pub hit_stop_scale: f32,
    pub priority: u8,
    pub recovery_secs: f32,
    pub return_blend_secs: f32,
}

impl TacticalActionSequence {
    pub const TRACK: &'static str = "nara.tactical";
    pub const ATTACK: &'static str = "attack_clip";
    pub const HIT_STOP: &'static str = "hit_stop";

    #[must_use]
    pub fn new(
        cut_in: TimelineTarget,
        overview: TimelineTarget,
        attack_clip: impl Into<String>,
        impact_audio: AssetId,
    ) -> Self {
        Self {
            cut_in,
            overview,
            attack_clip: attack_clip.into(),
            impact_audio,
            damage_signal: "damage".into(),
            cut_in_secs: 0.15,
            windup_secs: 0.3,
            hit_stop_secs: 0.065,
            hit_stop_scale: 0.0,
            priority: 1,
            recovery_secs: 0.2,
            return_blend_secs: 0.35,
        }
    }

    pub fn compile(self) -> Result<TimelineAsset, TimelineError> {
        let impact = self.cut_in_secs + self.windup_secs;
        let release = impact + self.hit_stop_secs;
        let back = release + self.recovery_secs;
        let duration = back + self.return_blend_secs;
        if !duration.is_finite()
            || self.cut_in_secs < 0.0
            || impact <= self.cut_in_secs
            || release <= impact
            || self.recovery_secs < 0.0
            || duration <= back
        {
            return Err(TimelineError::InvalidDuration);
        }
        if self.attack_clip.trim().is_empty() || self.damage_signal.trim().is_empty() {
            return Err(TimelineError::EmptyName);
        }
        if !(0.0..=1.0).contains(&self.hit_stop_scale) {
            return Err(TimelineError::InvalidTrack(1, "invalid hit-stop scale"));
        }
        let signal = |time_secs, name: &str, payload| SignalMarker {
            time_secs,
            name: name.into(),
            payload,
        };
        TimelineAsset::new(
            duration,
            vec![
                TimelineTrack::CameraCut {
                    markers: vec![
                        CameraCutMarker {
                            time_secs: 0.0,
                            camera: self.cut_in,
                            blend_secs: self.cut_in_secs,
                        },
                        CameraCutMarker {
                            time_secs: back,
                            camera: self.overview,
                            blend_secs: self.return_blend_secs,
                        },
                    ],
                },
                TimelineTrack::Signal {
                    name: Self::TRACK.into(),
                    markers: vec![
                        signal(self.cut_in_secs, Self::ATTACK, Some(self.attack_clip)),
                        signal(
                            impact,
                            Self::HIT_STOP,
                            Some(format!(
                                "{},{},{}",
                                self.hit_stop_scale + 0.0,
                                self.hit_stop_secs,
                                self.priority
                            )),
                        ),
                    ],
                },
                TimelineTrack::AudioCue {
                    markers: vec![AudioCueMarker {
                        time_secs: impact,
                        clip: self.impact_audio,
                        bus: "sfx".into(),
                        volume: 1.0,
                        pitch: 1.0,
                        target: TimelineTarget::SelfEntity,
                    }],
                },
                TimelineTrack::Signal {
                    name: "gameplay".into(),
                    markers: vec![signal(impact, &self.damage_signal, None)],
                },
            ],
        )
    }

    /// Resolve the same portable marker once per participant, e.g. attacker and defender.
    /// Entity IDs are never baked into a timeline.
    #[cfg(feature = "runtime")]
    #[must_use]
    pub fn hit_stop(
        event: &super::TimelineSignalEvent,
        actor: nara_ecs::Entity,
    ) -> Option<crate::HitStopRequest> {
        if event.track != Self::TRACK || event.marker.name != Self::HIT_STOP {
            return None;
        }
        let mut fields = event.marker.payload.as_deref()?.split(',');
        let request = crate::HitStopRequest {
            channel: crate::TimeScaleChannel::Actor,
            entity: Some(actor),
            scale: fields.next()?.parse().ok()?,
            duration_secs: fields.next()?.parse().ok()?,
            priority: fields.next()?.parse().ok()?,
        };
        (fields.next().is_none() && request.valid() && request.scale <= 1.0).then_some(request)
    }
}
