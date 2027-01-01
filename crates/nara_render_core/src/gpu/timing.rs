mod counters;
mod readback;
mod recording;

pub use counters::GpuCounterSample;
pub(super) use counters::{CounterRecording, GpuCounterPool};
#[cfg(test)]
use readback::roll_up_passes;

use std::{
    collections::VecDeque,
    sync::{
        Arc,
        atomic::{AtomicU32, Ordering},
    },
    time::Duration,
};

use nara_app::profiling::{ChromeTraceRecorder, GpuTraceSpan, TraceInstant};
#[cfg(all(test, not(target_family = "wasm")))]
use std::num::NonZeroU32;

use crate::{
    RenderFramePacket, RenderFrameSourceGeneration, RenderTarget, gpu::GpuScopeKind, graph::PassId,
};

use super::{
    GpuContext, GpuEpoch, GpuMap, GpuMapBuffer, GpuSubmission, GpuWorkStatus, SubmissionTicket,
    WgpuRenderError, work::GpuBoundary,
};

const SLOT_COUNT: usize = 4;
const COMPLETED_TIMING_LIMIT: usize = 32;
pub const MAX_PROFILED_SCOPES: usize = 256;

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct ScopeMask([u128; MAX_PROFILED_SCOPES.div_ceil(128)]);

impl ScopeMask {
    fn insert(&mut self, index: u16) {
        self.0[usize::from(index / 128)] |= 1u128 << (index % 128);
    }

    fn contains(&self, index: u16) -> bool {
        self.0[usize::from(index / 128)] & (1u128 << (index % 128)) != 0
    }
}

const ENCODER_QUERY_COUNT: u32 = 2 * MAX_PROFILED_SCOPES as u32;
const MAX_PASS_BOUNDARY_PASSES: usize = 1024;
const PASS_BOUNDARY_QUERY_COUNT: u32 = 2 * MAX_PASS_BOUNDARY_PASSES as u32;
const QUERY_SIZE: u64 = wgpu::QUERY_SIZE as u64;
const _: () = {
    assert!(PASS_BOUNDARY_QUERY_COUNT <= wgpu::QUERY_SET_MAX_QUERIES);
    assert!(ENCODER_QUERY_COUNT <= wgpu::QUERY_SET_MAX_QUERIES);
    assert!(MAX_PROFILED_SCOPES <= u8::MAX as usize + 1);
};

/// GPU time between the first and last timestamps of a render submission.
/// On pass-only adapters this spans measured render and compute passes, including
/// gaps between them. A submission without passes reports zero. Presentation is
/// excluded. The asynchronous result carries its original frame identity.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GpuFrameTiming {
    pub source: RenderFrameSourceGeneration,
    pub frame_index: u64,
    pub duration: Duration,
}

/// GPU time for a compiled graph node in submission order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GpuPassTiming {
    pub target: RenderTarget,
    pub id: PassId,
    /// Start relative to the first GPU timestamp of this submission.
    pub start_offset: Option<Duration>,
    pub duration: Option<Duration>,
}

/// The profiled prefix of the graph nodes submitted with a frame.
#[derive(Debug, Clone)]
pub struct GpuPassTimings {
    pub frame: GpuFrameTiming,
    pub passes: Arc<[GpuPassTiming]>,
    pub submitted_at: TraceInstant,
    scopes: GpuScopeTimings,
}

impl GpuPassTimings {
    /// Returns the complete scope tree for this graph sample.
    pub const fn scopes(&self) -> &GpuScopeTimings {
        &self.scopes
    }

    #[cfg(feature = "render-diagnostics")]
    pub(super) fn retain_targets(&mut self, keep: impl Fn(RenderTarget) -> bool) {
        if self.passes.iter().all(|pass| keep(pass.target))
            && self
                .scopes
                .flat()
                .iter()
                .all(|scope| scope.target.is_none_or(&keep))
        {
            return;
        }
        self.passes = self
            .passes
            .iter()
            .copied()
            .filter(|pass| keep(pass.target))
            .collect();
        let mut indices = vec![None; self.scopes.flat().len()];
        let mut kept = Vec::new();
        let mut empty_scopes = ScopeMask::default();
        let mut incomplete_scopes = ScopeMask::default();
        for &scope in self.scopes.flat() {
            if !scope.target.is_none_or(&keep) {
                continue;
            }
            let parent = match scope.parent {
                Some(parent) => match indices[usize::from(parent)] {
                    Some(parent) => Some(parent),
                    None => continue,
                },
                None => None,
            };
            let index = kept.len() as u16;
            if self.scopes.empty_scopes.contains(scope.index) {
                empty_scopes.insert(index);
            }
            if self.scopes.incomplete_scopes.contains(scope.index) {
                incomplete_scopes.insert(index);
            }
            indices[usize::from(scope.index)] = Some(index);
            kept.push(GpuTimingScope {
                index,
                parent,
                ..scope
            });
        }
        self.scopes.scopes = kept.into();
        self.scopes.empty_scopes = empty_scopes;
        self.scopes.incomplete_scopes = incomplete_scopes;
    }

    /// Converts just the compiled graph nodes to trace events.
    pub fn to_trace_spans(&self, recorder: &ChromeTraceRecorder) -> Vec<GpuTraceSpan> {
        self.scopes.trace_spans(recorder, |scope| {
            matches!(scope.kind, GpuScopeKind::Pass(_))
        })
    }
}

/// One interval in submission order. The CPU interval measures command encoding.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GpuTimingScope {
    /// Direct child scopes or pass samples omitted when a profiling budget filled up.
    pub dropped_children: u32,
    pub index: u16,
    pub parent: Option<u16>,
    pub depth: u8,
    pub kind: GpuScopeKind,
    pub label: &'static str,
    pub target: Option<RenderTarget>,
    pub cpu_start: TraceInstant,
    pub cpu_duration: Duration,
    /// Absent when this scope and its descendants have no valid GPU samples.
    pub gpu_start_offset: Option<Duration>,
    pub gpu_duration: Option<Duration>,
}

/// A bounded scope tree stored in preorder. Scope indices are local to this sample.
#[derive(Debug, Clone)]
pub struct GpuScopeTimings {
    scopes: Arc<[GpuTimingScope]>,
    /// Bit `i` is set when scope `i` and all its descendants executed zero GPU passes
    /// in `PassBoundary` mode, so `gpu_duration == None` is expected rather than missing.
    empty_scopes: ScopeMask,
    /// Bit `i` is set when scope `i` had GPU passes whose timestamps failed or were dropped.
    incomplete_scopes: ScopeMask,
    frame_index: u64,
    submitted_at: TraceInstant,
}

impl GpuScopeTimings {
    /// Project a completed submission without assigning unmeasured child work to its parent.
    #[cfg(feature = "gpu-resource-stats")]
    pub fn pass_tree(
        &self,
        frame_key: nara_telemetry::FrameKey,
        ticket: nara_telemetry::SubmissionTicket,
        gpu_duration_ns: nara_telemetry::Measurement<u64>,
    ) -> nara_telemetry::GpuPassTree {
        use nara_telemetry::{ClockAlignment, GpuPassTree, GpuScope};
        let mut dropped_scopes = 0u32;
        let mut missing = std::collections::HashSet::new();
        let mut has_missing_measured = false;
        let mut scopes = Vec::with_capacity(self.scopes.len());
        for s in self.flat() {
            dropped_scopes = dropped_scopes.saturating_add(s.dropped_children);
            let is_empty = self.empty_scopes.contains(s.index);
            let is_incomplete = self.incomplete_scopes.contains(s.index) || s.dropped_children != 0;
            let nanos = |d: Duration| u64::try_from(d.as_nanos()).ok();
            let interval = s
                .gpu_start_offset
                .and_then(nanos)
                .zip(s.gpu_duration.and_then(nanos));
            let Some((start_ns, duration_ns)) =
                interval.filter(|(start, duration)| start.checked_add(*duration).is_some())
            else {
                if !is_empty {
                    has_missing_measured = true;
                    if let Some(parent) = s.parent {
                        missing.insert(parent);
                    }
                }
                continue;
            };
            scopes.push(GpuScope {
                index: s.index,
                parent: s.parent,
                name: s.label.into(),
                start_ns,
                duration_ns,
                has_missing_children: is_incomplete,
            });
        }
        for scope in &mut scopes {
            scope.has_missing_children |= missing.contains(&scope.index);
        }
        GpuPassTree {
            ticket,
            frame_key,
            gpu_duration_ns,
            complete: dropped_scopes == 0
                && !has_missing_measured
                && self.incomplete_scopes == ScopeMask::default(),
            scopes,
            alignment: ClockAlignment::EstimatedSubmission,
            dropped_scopes,
        }
    }

    /// Returns the recorded prefix, starting with the frame scope.
    pub fn flat(&self) -> &[GpuTimingScope] {
        &self.scopes
    }

    pub fn root(&self) -> Option<&GpuTimingScope> {
        self.scopes.first()
    }

    pub fn children(&self, parent: u16) -> impl Iterator<Item = &GpuTimingScope> {
        let depth = self
            .scopes
            .get(usize::from(parent))
            .map(|scope| scope.depth);
        self.scopes
            .iter()
            .skip(usize::from(parent) + 1)
            .take_while(move |scope| depth.is_some_and(|depth| scope.depth > depth))
            .filter(move |scope| scope.parent == Some(parent))
    }

    /// Uses CPU queue submission as an approximate origin for the GPU timeline.
    /// Each event also carries the actual CPU encoding interval on the recorder's clock.
    pub fn to_trace_spans(&self, recorder: &ChromeTraceRecorder) -> Vec<GpuTraceSpan> {
        self.trace_spans(recorder, |_| true)
    }

    fn trace_spans(
        &self,
        recorder: &ChromeTraceRecorder,
        include: impl Fn(&GpuTimingScope) -> bool,
    ) -> Vec<GpuTraceSpan> {
        let frame_start = recorder.timestamp_us(self.submitted_at);
        self.scopes
            .iter()
            .filter(|scope| include(scope))
            .filter_map(|scope| {
                let start = scope.gpu_start_offset?;
                let duration = scope.gpu_duration?;
                let offset_us = u64::try_from(start.as_micros()).ok()?;
                let end_us = u64::try_from(start.checked_add(duration)?.as_micros()).ok()?;
                Some(GpuTraceSpan {
                    label: scope.label.into(),
                    target: scope
                        .target
                        .map_or_else(String::new, |target| format!("{target:?}")),
                    start_us: frame_start.saturating_add(offset_us),
                    duration_us: end_us - offset_us,
                    frame_index: self.frame_index,
                    scope_index: scope.index,
                    parent: scope.parent,
                    depth: scope.depth,
                    cpu_start_us: recorder.timestamp_us(scope.cpu_start),
                    cpu_duration_us: scope.cpu_duration.as_micros().min(u128::from(u64::MAX))
                        as u64,
                })
            })
            .collect()
    }
}

/// A bounded ring of timestamp readbacks and a history of completed samples by submission.
/// A busy device can skip a sample without blocking.
pub struct GpuTimestampProfiler {
    epoch: GpuEpoch,
    slots: [Slot; SLOT_COUNT],
    write_mode: TimestampWriteMode,
    defers_resolve: bool,
    query_count: u32,
    sample_period_ns: f64,
    completed: CompletedTimings,
    failures: VecDeque<SubmissionTicket>,
    overflow: VecDeque<(SubmissionTicket, u32)>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TickFloor {
    Unseen,
    ZeroOnly,
    Monotonic(u64),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum TimestampWriteMode {
    Encoder,
    PassBoundary,
}

#[derive(Clone)]
struct PassQueryAllocator {
    queries: wgpu::QuerySet,
    next_pass: Arc<AtomicU32>,
    max_passes: u32,
}

struct PassSample {
    scope: Option<u16>,
    pass_index: u32,
}

impl PassQueryAllocator {
    fn claim(&self, samples: &mut Vec<PassSample>, scope: Option<u16>) -> Option<u32> {
        // wgpu-core resets a contiguous query range for each compute pass.
        let pass_index = self
            .next_pass
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |p| {
                (p < self.max_passes).then_some(p + 1)
            })
            .ok()?;
        samples.push(PassSample { scope, pass_index });
        Some(2 * pass_index)
    }
}

#[derive(Clone)]
struct CompletedTiming {
    frame: GpuFrameTiming,
    passes: Option<GpuPassTimings>,
}

#[derive(Default)]
struct CompletedTimings {
    stream: VecDeque<(SubmissionTicket, CompletedTiming)>,
    recent: VecDeque<(SubmissionTicket, CompletedTiming)>,
    latest: Option<CompletedTiming>,
}

#[test]
fn completion_export_preserves_ticket_cache() {
    let mut c = CompletedTimings::default();
    let ticket = SubmissionTicket {
        epoch: GpuEpoch::next().unwrap(),
        serial: 9,
    };
    let frame = GpuFrameTiming {
        source: RenderFrameSourceGeneration::try_acquire().unwrap(),
        frame_index: 7,
        duration: Duration::from_nanos(33),
    };
    c.publish(
        ticket,
        CompletedTiming {
            frame,
            passes: None,
        },
    );
    assert_eq!(c.stream.drain(..).count(), 1);
    assert_eq!(c.for_submission(ticket).unwrap().frame, frame);
}
impl CompletedTimings {
    fn latest_submission(
        &self,
    ) -> Option<(SubmissionTicket, GpuFrameTiming, Option<&GpuPassTimings>)> {
        let (ticket, sample) = self.recent.iter().max_by_key(|(ticket, _)| *ticket)?;
        Some((*ticket, sample.frame, sample.passes.as_ref()))
    }
    fn publish(&mut self, ticket: SubmissionTicket, sample: CompletedTiming) {
        if self.latest.as_ref().is_none_or(|current| {
            (current.frame.source, current.frame.frame_index)
                < (sample.frame.source, sample.frame.frame_index)
        }) {
            self.latest = Some(sample.clone());
        }
        if self.recent.len() == COMPLETED_TIMING_LIMIT {
            self.recent.pop_front();
        }
        if self.stream.len() == COMPLETED_TIMING_LIMIT {
            self.stream.pop_front();
        }
        self.stream.push_back((ticket, sample.clone()));
        self.recent.push_back((ticket, sample));
    }

    fn for_submission(&self, ticket: SubmissionTicket) -> Option<&CompletedTiming> {
        self.recent
            .iter()
            .find_map(|(key, sample)| (*key == ticket).then_some(sample))
    }
}

struct Slot {
    queries: wgpu::QuerySet,
    next_pass: Arc<AtomicU32>,
    tick_floor: TickFloor,
    pass_samples: Vec<PassSample>,
    resolved: wgpu::Buffer,
    readback: GpuMapBuffer,
    pending: Option<PendingSlot>,
}

impl Slot {
    fn rebuild_queries(&mut self, device: &wgpu::Device, count: u32) {
        self.queries = device.create_query_set(&wgpu::QuerySetDescriptor {
            label: Some("nara_gpu_frame_time"),
            ty: wgpu::QueryType::Timestamp,
            count,
        });
        self.tick_floor = TickFloor::Unseen;
    }
}

enum PendingSlot {
    AwaitingFrame {
        submission: GpuSubmission,
        count: u32,
        source: RenderFrameSourceGeneration,
        frame_index: u64,
        submitted_at: TraceInstant,
        scopes: Vec<GpuTimingScope>,
    },
    AwaitingReadback(PendingTiming),
    /// Submission is still running on the GPU after mapping failed; keep slot busy until done.
    Retiring {
        submission: GpuSubmission,
        reset_queries: bool,
    },
}

impl PendingSlot {
    fn ticket(&self) -> Option<SubmissionTicket> {
        match self {
            Self::AwaitingFrame { submission, .. } => Some(submission.ticket()),
            Self::AwaitingReadback(pending) => Some(pending.ticket),
            Self::Retiring { .. } => None,
        }
    }
}

struct PendingTiming {
    ticket: SubmissionTicket,
    source: RenderFrameSourceGeneration,
    frame_index: u64,
    submitted_at: TraceInstant,
    map: GpuMap,
    #[cfg(not(target_family = "wasm"))]
    resolve_index: Option<wgpu::SubmissionIndex>,
    scopes: Vec<GpuTimingScope>,
}

pub(super) struct TimestampRecording {
    index: usize,
    write_mode: TimestampWriteMode,
    allocator: PassQueryAllocator,
    pass_samples: Vec<PassSample>,
    scopes: Vec<GpuTimingScope>,
    active: Option<u16>,
    dropped: u32,
    profile_subpasses: bool,
}

pub(super) struct TimestampCheckpoint {
    scopes: usize,
    pass_samples: usize,
    next_pass: u32,
    dropped: u32,
    active: Option<u16>,
    dropped_children: u32,
}

#[cfg(not(target_family = "wasm"))]
pub(super) struct CompletedParallelTiming {
    scope: Option<GpuTimingScope>,
    pass_samples: Vec<PassSample>,
    dropped_passes: u32,
    owner_scope: Option<u16>,
}

/// Reserve preorder before dispatch. Workers claim query pairs as passes open.
#[cfg(not(target_family = "wasm"))]
pub(super) struct ParallelTimestampRange {
    recording: CompletedParallelTiming,
    allocator: PassQueryAllocator,
    mode: TimestampWriteMode,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum TimestampError {
    Disabled,
    UnsupportedAdapter,
    InvalidTimestampPeriod,
}

#[cfg(feature = "gpu-resource-stats")]
impl TimestampError {
    pub(super) fn measurement(self) -> nara_telemetry::Measurement<u64> {
        use nara_telemetry::{Measurement, ReasonCode};
        match self {
            Self::Disabled => Measurement::Disabled,
            Self::UnsupportedAdapter => Measurement::Unavailable(ReasonCode::UnsupportedAdapter),
            Self::InvalidTimestampPeriod => {
                Measurement::Unavailable(ReasonCode::InvalidTimestampPeriod)
            }
        }
    }
}

#[cfg(all(test, feature = "gpu-resource-stats"))]
#[test]
fn disabled_policy_is_distinct_from_unsupported_adapter() {
    use nara_telemetry::{Measurement, ReasonCode};
    assert_eq!(
        TimestampError::Disabled.measurement(),
        Measurement::Disabled
    );
    assert_eq!(
        TimestampError::UnsupportedAdapter.measurement(),
        Measurement::Unavailable(ReasonCode::UnsupportedAdapter)
    );
    assert_eq!(
        TimestampError::InvalidTimestampPeriod.measurement(),
        Measurement::Unavailable(ReasonCode::InvalidTimestampPeriod)
    );
}

impl GpuTimestampProfiler {
    /// Drains completed samples for tracing. The latest observation remains available.
    pub fn drain_completed(
        &mut self,
    ) -> impl Iterator<Item = (SubmissionTicket, GpuFrameTiming, Option<GpuPassTimings>)> + '_ {
        self.completed
            .stream
            .drain(..)
            .map(|(ticket, timing)| (ticket, timing.frame, timing.passes))
    }

    pub fn new(context: &GpuContext) -> Option<Self> {
        Self::try_new(context, super::device::timestamp_policy_enabled()).ok()
    }

    pub(super) fn try_new(context: &GpuContext, enabled: bool) -> Result<Self, TimestampError> {
        // A shared device may advertise timestamps even when this host opted out.
        if !enabled {
            return Err(TimestampError::Disabled);
        }
        let device = context.device();
        let features = device.features();
        if !features.contains(wgpu::Features::TIMESTAMP_QUERY) {
            return Err(TimestampError::UnsupportedAdapter);
        }
        let sample_period_ns = f64::from(context.queue().get_timestamp_period());
        if !sample_period_ns.is_finite() || sample_period_ns <= 0.0 {
            return Err(TimestampError::InvalidTimestampPeriod);
        }
        let write_mode = if features.contains(wgpu::Features::TIMESTAMP_QUERY_INSIDE_ENCODERS) {
            TimestampWriteMode::Encoder
        } else {
            TimestampWriteMode::PassBoundary
        };
        let defers_resolve = write_mode == TimestampWriteMode::PassBoundary
            && context.adapter().get_info().backend == wgpu::Backend::Metal;
        let query_count = match write_mode {
            TimestampWriteMode::Encoder => ENCODER_QUERY_COUNT,
            TimestampWriteMode::PassBoundary => PASS_BOUNDARY_QUERY_COUNT,
        };
        let size = QUERY_SIZE * u64::from(query_count);
        let slots = std::array::from_fn(|_| Slot {
            next_pass: Arc::new(AtomicU32::new(0)),
            tick_floor: TickFloor::Unseen,
            pass_samples: Vec::new(),
            queries: device.create_query_set(&wgpu::QuerySetDescriptor {
                label: Some("nara_gpu_frame_time"),
                ty: wgpu::QueryType::Timestamp,
                count: query_count,
            }),
            resolved: device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("nara_gpu_time_resolved"),
                size,
                usage: wgpu::BufferUsages::QUERY_RESOLVE | wgpu::BufferUsages::COPY_SRC,
                mapped_at_creation: false,
            }),
            readback: context.create_map_buffer(&wgpu::BufferDescriptor {
                label: Some("nara_gpu_time_readback"),
                size,
                usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
                mapped_at_creation: false,
            }),
            pending: None,
        });
        Ok(Self {
            epoch: context.epoch(),
            slots,
            write_mode,
            defers_resolve,
            query_count,
            sample_period_ns,
            completed: CompletedTimings::default(),
            failures: VecDeque::new(),
            overflow: VecDeque::new(),
        })
    }

    pub(super) fn begin_recording(
        &mut self,
        encoder: &mut wgpu::CommandEncoder,
        profile_passes: bool,
        profile_subpasses: bool,
    ) -> Option<TimestampRecording> {
        let index = self.slots.iter().position(|slot| slot.pending.is_none())?;
        let slot = &mut self.slots[index];
        slot.next_pass.store(0, Ordering::Relaxed);
        slot.pass_samples.clear();
        let mut recording = TimestampRecording {
            index,
            write_mode: self.write_mode,
            allocator: PassQueryAllocator {
                queries: slot.queries.clone(),
                next_pass: Arc::clone(&slot.next_pass),
                max_passes: MAX_PASS_BOUNDARY_PASSES as u32,
            },
            pass_samples: std::mem::take(&mut slot.pass_samples),
            scopes: Vec::new(),
            active: None,
            dropped: 0,
            profile_subpasses,
        };
        if profile_passes || profile_subpasses {
            recording.begin_scope(encoder, GpuScopeKind::Frame);
        } else {
            recording.write_timestamp(encoder, 0);
        }
        Some(recording)
    }

    /// Apple Silicon Metal drains hardware counter samples asynchronously relative to
    /// blit `resolveCounters` within the same submission. Deferring resolve until the
    /// sampling submission's completion callback has fired guarantees all samples are
    /// flushed, while non-Metal adapters (such as Browser WebGPU or Vulkan pass-only)
    /// resolve inline without a second submission.
    pub(super) fn defers_resolve(&self) -> bool {
        self.defers_resolve
    }

    pub(super) fn resolve_recording(
        &self,
        recording: &TimestampRecording,
        encoder: &mut wgpu::CommandEncoder,
    ) {
        let count = recording.used_queries();
        if count == 0 {
            return;
        }
        let slot = &self.slots[recording.index];
        Self::encode_resolve(slot, count, encoder);
    }

    fn encode_resolve(slot: &Slot, count: u32, encoder: &mut wgpu::CommandEncoder) {
        encoder.resolve_query_set(&slot.queries, 0..count, &slot.resolved, 0);
        encoder.copy_buffer_to_buffer(
            &slot.resolved,
            0,
            slot.readback.buffer(),
            0,
            u64::from(count) * QUERY_SIZE,
        );
    }

    fn record_failure(&mut self, ticket: SubmissionTicket) {
        if self.failures.len() == COMPLETED_TIMING_LIMIT {
            self.failures.pop_front();
        }
        self.failures.push_back(ticket);
    }

    pub(super) fn submit_recording(
        &mut self,
        recording: TimestampRecording,
        frame: (&RenderFramePacket, TraceInstant),
        context: &GpuContext,
        owner: &GpuBoundary<'_>,
        ticket: &GpuSubmission,
    ) {
        let (packet, submitted_at) = frame;
        if self.overflow.len() == COMPLETED_TIMING_LIMIT {
            self.overflow.pop_front();
        }
        self.overflow
            .push_back((ticket.ticket(), recording.dropped));
        let defers_resolve = self.defers_resolve();
        let count = recording.used_queries();
        let slot = &mut self.slots[recording.index];
        slot.pass_samples = recording.pass_samples;
        if defers_resolve || count == 0 {
            slot.pending = Some(PendingSlot::AwaitingFrame {
                submission: ticket.clone(),
                count,
                source: packet.source_generation(),
                frame_index: packet.frame_index(),
                submitted_at,
                scopes: recording.scopes,
            });
            return;
        }
        if let Ok(map) =
            context.map_buffer_owned(owner, ticket, &slot.readback, wgpu::MapMode::Read)
        {
            slot.pending = Some(PendingSlot::AwaitingReadback(PendingTiming {
                ticket: ticket.ticket(),
                source: packet.source_generation(),
                frame_index: packet.frame_index(),
                submitted_at,
                map,
                #[cfg(not(target_family = "wasm"))]
                resolve_index: None,
                scopes: recording.scopes,
            }));
        } else {
            slot.pending = Some(PendingSlot::Retiring {
                submission: ticket.clone(),
                reset_queries: self.write_mode == TimestampWriteMode::PassBoundary && count > 0,
            });
            self.record_failure(ticket.ticket());
        }
    }

    #[cfg(feature = "gpu-resource-stats")]
    pub(super) fn status(&self, ticket: SubmissionTicket) -> nara_telemetry::Measurement<u64> {
        use nara_telemetry::{Measurement::*, ReasonCode::*};
        if let Some(sample) = self.completed.for_submission(ticket) {
            Measured(sample.frame.duration.as_nanos() as u64)
        } else if self.failures.contains(&ticket) {
            Unavailable(MapFailed)
        } else if self.is_pending(ticket) {
            Pending
        } else if self.overflow.iter().any(|(id, _)| *id == ticket) {
            Expired(HistoryEvicted)
        } else {
            Overflowed(SlotExhausted)
        }
    }

    pub(super) fn is_pending(&self, ticket: SubmissionTicket) -> bool {
        self.slots
            .iter()
            .any(|s| s.pending.as_ref().and_then(PendingSlot::ticket) == Some(ticket))
    }
    pub fn dropped_scopes(&self, ticket: SubmissionTicket) -> u32 {
        self.overflow
            .iter()
            .find(|(t, _)| *t == ticket)
            .map_or(0, |v| v.1)
    }

    pub(super) fn latest_submission(
        &self,
    ) -> Option<(SubmissionTicket, GpuFrameTiming, Option<&GpuPassTimings>)> {
        self.completed.latest_submission()
    }
    /// Returns the completed sample with the greatest (source, frame_index) observed so far.
    #[must_use]
    pub const fn latest(&self) -> Option<GpuFrameTiming> {
        match &self.completed.latest {
            Some(timing) => Some(timing.frame),
            None => None,
        }
    }

    pub(super) fn for_submission(
        &self,
        ticket: SubmissionTicket,
    ) -> Option<(GpuFrameTiming, Option<&GpuPassTimings>)> {
        let sample = self.completed.for_submission(ticket)?;
        Some((sample.frame, sample.passes.as_ref()))
    }

    /// Returns the compiled pass timings for the latest completed sample, when requested.
    pub const fn latest_passes(&self) -> Option<&GpuPassTimings> {
        match &self.completed.latest {
            Some(timing) => timing.passes.as_ref(),
            None => None,
        }
    }
}

struct UnmapBuffer<'a>(&'a wgpu::Buffer);

impl Drop for UnmapBuffer<'_> {
    fn drop(&mut self) {
        self.0.unmap();
    }
}

fn read_mapped<T>(
    buffer: &GpuMapBuffer,
    map: &GpuMap,
    epoch: GpuEpoch,
    read: impl FnOnce(&[u8]) -> Option<T>,
) -> Option<T> {
    let buffer = buffer.buffer();
    let _unmap = UnmapBuffer(buffer);
    if map.status(epoch) != GpuWorkStatus::Complete {
        return None;
    }
    let data = buffer.get_mapped_range(..).ok()?;
    let value = read(&data)?;
    (map.status(epoch) == GpuWorkStatus::Complete).then_some(value)
}

pub use nara_render_settings::{
    GPU_COUNTER_COUNT, GpuCounterRange, GpuCounterReservationError, GpuProfilerConfig,
};
#[cfg(test)]
#[path = "../../tests/unit/gpu/timing.rs"]
mod tests;
