mod hits;
mod timeline;
mod transition;

pub use hits::{resolve_hits, retire_sweeps_through, sample_hits, sample_with_frozen};
pub use timeline::advance;
pub(crate) use transition::try_transition;
pub use transition::{commit_transition, plan_transition};
