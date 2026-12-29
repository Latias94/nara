//! Single-producer ordered transport for the Kira main track. Control owns preparation,
//! admission and destruction. The audio thread only moves prepared resources.
mod command;
mod credits;
mod renderer;
mod retirement;
pub(crate) mod routing;
mod telemetry;
mod timeline;

pub use command::{RenderAdmissionError, RenderStamp};
#[cfg(test)]
pub use command::{RenderCommand, RenderEvent};
pub use credits::AudioRenderControl;
pub(crate) use credits::PreparedStart;
pub use renderer::AudioRenderEffect;
pub use timeline::MockOutputTimeline;

pub const COMMAND_CAPACITY: usize = 512;
pub const CRITICAL_RESERVE: usize = 32;
pub const RETIREMENT_CAPACITY: usize = 256;
pub const COMMANDS_PER_BLOCK: usize = 128;
pub const BOUNDARIES_PER_BLOCK: usize = 32;
const VOICES: usize = RETIREMENT_CAPACITY;

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests;

/// While awaiting control preparation the limiter already uses the new rate.
/// Stale inserts run dry, and returns are silent until the next adoption boundary.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg(test)]
pub enum FormatState {
    AwaitingDsp,
    Prepared,
    Running,
}

#[cfg(test)]
mod commands_tests;
