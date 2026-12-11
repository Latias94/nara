use std::{ops::ControlFlow, time::Duration};

use bevy_ecs::{entity::Entity, message::Messages};
use nara_asset::Handle;

use super::{PropertyAnimationClip, PropertyAnimationEvent, PropertyMarker, PropertyPlaybackMode};

const MARKER_LIMIT_PER_TICK: usize = 1024;

pub(super) fn write_markers(
    events: &mut Messages<PropertyAnimationEvent>,
    entity: Entity,
    clip_handle: Handle<PropertyAnimationClip>,
    clip: &PropertyAnimationClip,
    first: bool,
    before: Duration,
    after: Duration,
) {
    visit_markers(clip, clip.mode(), first, before, after, |_, marker| {
        events.write(PropertyAnimationEvent::Marker {
            entity,
            clip: clip_handle,
            name: marker.name.clone(),
        });
    });
}

pub(crate) fn visit_markers(
    clip: &PropertyAnimationClip,
    mode: PropertyPlaybackMode,
    first: bool,
    before: Duration,
    after: Duration,
    mut visit: impl FnMut(u128, &PropertyMarker),
) {
    let mut budget = MarkerBudget::new(MARKER_LIMIT_PER_TICK, MARKER_LIMIT_PER_TICK);
    scan_markers(
        clip,
        mode,
        first,
        before,
        after,
        &mut budget,
        |offset, marker| {
            visit(offset, marker);
            ControlFlow::Continue(true)
        },
    );
}

/// Bounds accepted events and crossed marker candidates independently across scans.
pub(crate) struct MarkerBudget {
    emissions_left: usize,
    scans_left: usize,
}

impl MarkerBudget {
    pub(crate) const fn new(emissions: usize, scans: usize) -> Self {
        Self {
            emissions_left: emissions,
            scans_left: scans,
        }
    }

    fn available(&self) -> bool {
        self.emissions_left != 0 && self.scans_left != 0
    }
}

/// Visits crossed markers in clip traversal order. The visitor counts an emission or stops.
pub(crate) fn scan_markers(
    clip: &PropertyAnimationClip,
    mode: PropertyPlaybackMode,
    first: bool,
    before: Duration,
    after: Duration,
    budget: &mut MarkerBudget,
    mut visit: impl FnMut(u128, &PropertyMarker) -> ControlFlow<(), bool>,
) {
    let markers = clip.markers();
    if markers.is_empty() || !budget.available() {
        return;
    }
    let from = before.as_nanos();
    let to = after.as_nanos();
    let end = clip.duration().as_nanos();
    let cycle = if mode == PropertyPlaybackMode::PingPong {
        end * 2
    } else {
        end
    };
    let (first_cycle, final_cycle) = if cycle != 0 && mode != PropertyPlaybackMode::Once {
        // A marker at a looping clip's end belongs to the preceding cycle.
        (from.saturating_sub(1) / cycle, to / cycle)
    } else {
        (0, 0)
    };
    let crosses_start = |offset| offset > from || first && offset == 0;
    let mut scan = |offset, marker: &PropertyMarker| {
        budget.scans_left -= 1;
        let ControlFlow::Continue(emitted) = visit(offset, marker) else {
            return false;
        };
        budget.emissions_left -= usize::from(emitted);
        budget.available()
    };
    for index in first_cycle..=final_cycle {
        let start = index * cycle;
        let forward = |marker: &PropertyMarker| start + marker.time.as_nanos();
        let lower = markers.partition_point(|marker| !crosses_start(forward(marker)));
        for marker in &markers[lower..] {
            let offset = forward(marker);
            if offset > to {
                break;
            }
            if !scan(offset, marker) {
                return;
            }
        }
        if mode == PropertyPlaybackMode::PingPong {
            let interior_start = markers.partition_point(|marker| marker.time.is_zero());
            let interior_end = markers.partition_point(|marker| marker.time < clip.duration());
            let interior = &markers[interior_start..interior_end];
            let backward = |marker: &PropertyMarker| start + cycle - marker.time.as_nanos();
            let upper = interior.partition_point(|marker| crosses_start(backward(marker)));
            for marker in interior[..upper].iter().rev() {
                let offset = backward(marker);
                if offset > to {
                    break;
                }
                if !scan(offset, marker) {
                    return;
                }
            }
        }
    }
}
