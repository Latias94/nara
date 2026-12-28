mod hits;
mod timeline;
mod transition;

pub use hits::{resolve_hits, sample_hits};
pub use timeline::advance;
pub(crate) use transition::try_transition;
pub use transition::{commit_transition, plan_transition};
