//! Frame, stage, and system instrumentation through `tracing`.
//!
//! Install a span-timing subscriber before creating the app and adding plugins. Spans under
//! `nara_app::profiling` cover each frame and schedule invocation, including individual fixed
//! ticks. Bevy emits `system` and `system_commands` spans for system work and command application.
//! A subscriber can retain, aggregate, or export the timings without changing the executor.

use nara_ecs::{World, bevy_ecs::schedule::InternedScheduleLabel};

use crate::{FixedTime, FrameExecutionStart};

pub(crate) fn frame_span(world: &World) -> tracing::Span {
    let frame = world
        .get_resource::<FrameExecutionStart>()
        .map(|start| start.frame());
    tracing::info_span!("frame", frame)
}

pub(crate) fn stage_span(world: &World, stage: InternedScheduleLabel) -> tracing::Span {
    let frame = world
        .get_resource::<FrameExecutionStart>()
        .map(|start| start.frame());
    let tick = world.get_resource::<FixedTime>().map(FixedTime::tick);
    tracing::info_span!("stage", ?stage, frame, tick)
}
