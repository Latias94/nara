//! Origin epochs pin captured views until their last presentation lease retires.
mod domains;
mod extract;
mod history;
mod receipts;
mod shift;
mod systems;
#[cfg(test)]
mod tests;
mod types;

pub(crate) use domains::OriginDomains;
#[cfg(feature = "2d")]
pub(crate) use domains::structural;
pub(crate) use shift::{PresentationShift, add, subtract};
pub(crate) use systems::{CaptureRebase, install};
pub use types::{PickOriginLease, PickUnavailable};

use nara_ecs::{EntityHashSet, Resource};
use nara_render_frame::{RenderPresentationStamp as Stamp, RenderTarget};
use std::{
    collections::HashMap,
    sync::{Arc, Weak},
};
use types::{Capture, Checkpoint};

/// Cumulative displacement at each live capture. A packet pins one epoch, even
/// across many rebases. Unreferenced intermediate epochs need no replay log.
#[derive(Default, Resource)]
pub struct OriginHistory {
    epoch: Arc<u64>,
    prefix: [f64; 3],
    captured: EntityHashSet,
    scratch: EntityHashSet,
    samples: Vec<Checkpoint>,
    offset: [f64; 3],
    candidates: HashMap<(RenderTarget, Stamp), Weak<Capture>>,
    displayed: HashMap<RenderTarget, (Stamp, Arc<Capture>)>,
    retained: HashMap<RenderTarget, (Stamp, Arc<Capture>)>,
    committed_generation: u64,
}
