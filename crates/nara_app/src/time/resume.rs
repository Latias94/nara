use nara_ecs::Resource;
use std::num::NonZeroU32;
use std::time::Duration;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ResumeSimulationPolicy {
    #[default]
    Freeze,
    BoundedCatchUp,
    ExternalAuthoritativeTime,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Resource)]
pub struct ResumeSimulationSettings {
    pub policy: ResumeSimulationPolicy,
    pub max_catch_up: Duration,
    pub max_steps: NonZeroU32,
}

impl Default for ResumeSimulationSettings {
    fn default() -> Self {
        Self {
            policy: ResumeSimulationPolicy::Freeze,
            max_catch_up: Duration::from_millis(50),
            max_steps: NonZeroU32::new(3).unwrap(),
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Resource)]
pub struct ResumeSimulationReport {
    pub resume_serial: u64,
    pub policy: ResumeSimulationPolicy,
    pub suspended_duration: Duration,
    pub admitted_virtual_delta: Duration,
    pub discarded_duration: Duration,
    pub awaiting_authority: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Resource)]
pub enum SimulationAvailability {
    Active,
    Suspended,
    ResumePending,
    AwaitingAuthority,
    Closing,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum ResumeSimulationError {
    #[error("simulation is closing")]
    Closing,
    #[error("invalid simulation transition from {0:?}")]
    InvalidTransition(SimulationAvailability),
    #[error("resume serial is stale")]
    StaleSerial,
    #[error("resume serial exhausted")]
    SerialExhausted,
}
