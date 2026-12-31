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
pub const MAX_PROFILED_SCOPES: usize = 128;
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
        let mut empty_scopes = 0u128;
        let mut incomplete_scopes = 0u128;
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
            let old_bit = 1u128 << scope.index;
            let index = kept.len() as u16;
            let new_bit = 1u128 << index;
            if self.scopes.empty_scopes & old_bit != 0 {
                empty_scopes |= new_bit;
            }
            if self.scopes.incomplete_scopes & old_bit != 0 {
                incomplete_scopes |= new_bit;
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
    empty_scopes: u128,
    /// Bit `i` is set when scope `i` had GPU passes whose timestamps failed or were dropped.
    incomplete_scopes: u128,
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
            let bit = 1u128 << s.index;
            let is_empty = self.empty_scopes & bit != 0;
            let is_incomplete = self.incomplete_scopes & bit != 0 || s.dropped_children != 0;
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
            complete: dropped_scopes == 0 && !has_missing_measured && self.incomplete_scopes == 0,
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

#[cfg(not(target_family = "wasm"))]
impl ParallelTimestampRange {
    pub(super) fn begin(&mut self, encoder: &mut wgpu::CommandEncoder) {
        if let Some(scope) = &mut self.recording.scope {
            scope.cpu_start = TraceInstant::now();
            if self.mode == TimestampWriteMode::Encoder {
                encoder.write_timestamp(&self.allocator.queries, 2 * u32::from(scope.index));
            }
        }
    }

    pub(super) fn allocate_pass_timestamps(&mut self) -> Option<(&wgpu::QuerySet, u32, u32)> {
        if self.mode == TimestampWriteMode::Encoder {
            return None;
        }
        let r = &mut self.recording;
        let Some(start) = self.allocator.claim(&mut r.pass_samples, r.owner_scope) else {
            r.dropped_passes = r.dropped_passes.saturating_add(1);
            return None;
        };
        Some((&self.allocator.queries, start, start + 1))
    }

    pub(super) fn finish(mut self, encoder: &mut wgpu::CommandEncoder) -> CompletedParallelTiming {
        if let Some(scope) = &mut self.recording.scope {
            if self.mode == TimestampWriteMode::Encoder {
                encoder.write_timestamp(&self.allocator.queries, 2 * u32::from(scope.index) + 1);
            }
            scope.cpu_duration = TraceInstant::now().saturating_duration_since(scope.cpu_start);
        }
        self.recording
    }
}

impl TimestampRecording {
    pub(super) fn profiles_subpasses(&self) -> bool {
        self.profile_subpasses && self.active.is_some()
    }

    pub(super) fn writes_encoder_timestamps(&self) -> bool {
        self.write_mode == TimestampWriteMode::Encoder
    }

    fn used_queries(&self) -> u32 {
        if self.writes_encoder_timestamps() {
            2 * self.scopes.len().max(1) as u32
        } else {
            2 * self.allocator.next_pass.load(Ordering::Relaxed)
        }
    }

    fn record_dropped(&mut self, owner: Option<u16>, count: u32) {
        self.dropped = self.dropped.saturating_add(count);
        if let Some(index) = owner {
            let parent = &mut self.scopes[usize::from(index)];
            parent.dropped_children = parent.dropped_children.saturating_add(count);
        }
    }

    pub(super) fn allocate_pass_timestamps(&mut self) -> Option<(&wgpu::QuerySet, u32, u32)> {
        if self.writes_encoder_timestamps() {
            return None;
        }
        let Some(start) = self.allocator.claim(&mut self.pass_samples, self.active) else {
            self.record_dropped(self.active, 1);
            return None;
        };
        Some((&self.allocator.queries, start, start + 1))
    }

    fn allocate_scope(&mut self, kind: GpuScopeKind) -> Option<u16> {
        if self.scopes.len() == MAX_PROFILED_SCOPES {
            self.record_dropped(self.active, 1);
            return None;
        }
        let parent = self.active;
        let parent_scope = parent.and_then(|index| self.scopes.get(usize::from(index)));
        let index = self.scopes.len() as u16;
        self.scopes.push(GpuTimingScope {
            dropped_children: 0,
            index,
            parent,
            depth: parent_scope.map_or(0, |scope| scope.depth + 1),
            kind,
            label: kind.label(),
            target: match kind {
                GpuScopeKind::Target(target) => Some(target),
                _ => parent_scope.and_then(|scope| scope.target),
            },
            cpu_start: TraceInstant::now(),
            cpu_duration: Duration::ZERO,
            gpu_start_offset: None,
            gpu_duration: None,
        });
        Some(index)
    }

    #[cfg(not(target_family = "wasm"))]
    pub(super) fn reserve_parallel_range(
        &mut self,
        label: &'static str,
    ) -> Option<ParallelTimestampRange> {
        let index = if self.profiles_subpasses() {
            self.allocate_scope(GpuScopeKind::Subpass(label))
        } else {
            None
        };
        if index.is_none() && self.writes_encoder_timestamps() {
            return None;
        }
        Some(ParallelTimestampRange {
            recording: CompletedParallelTiming {
                scope: index.map(|i| self.scopes[usize::from(i)]),
                owner_scope: index.or(self.active),
                pass_samples: Vec::new(),
                dropped_passes: 0,
            },
            allocator: self.allocator.clone(),
            mode: self.write_mode,
        })
    }

    #[cfg(not(target_family = "wasm"))]
    pub(super) fn merge_parallel_scope(&mut self, timing: CompletedParallelTiming) {
        if let Some(scope) = timing.scope {
            self.scopes[usize::from(scope.index)] = scope;
        }
        self.pass_samples.extend(timing.pass_samples);
        self.record_dropped(timing.owner_scope, timing.dropped_passes);
    }

    pub(super) fn begin_nested_scope(
        &mut self,
        encoder: &mut wgpu::CommandEncoder,
        kind: GpuScopeKind,
    ) -> Option<u16> {
        if kind == GpuScopeKind::Frame
            || self.active.is_none()
            || (!self.profile_subpasses && matches!(kind, GpuScopeKind::Subpass(_)))
        {
            return None;
        }
        self.begin_scope(encoder, kind)
    }

    fn begin_scope(
        &mut self,
        encoder: &mut wgpu::CommandEncoder,
        kind: GpuScopeKind,
    ) -> Option<u16> {
        let index = self.allocate_scope(kind)?;
        self.active = Some(index);
        self.write_timestamp(encoder, 2 * u32::from(index));
        Some(index)
    }

    pub(super) fn end_scope(&mut self, encoder: &mut wgpu::CommandEncoder, index: u16) {
        if let Some(scope) = self.scopes.get_mut(usize::from(index)) {
            scope.cpu_duration = TraceInstant::now().saturating_duration_since(scope.cpu_start);
            self.active = scope.parent;
            self.write_timestamp(encoder, 2 * u32::from(index) + 1);
        }
    }

    fn write_timestamp(&self, encoder: &mut wgpu::CommandEncoder, index: u32) {
        if self.writes_encoder_timestamps() {
            encoder.write_timestamp(&self.allocator.queries, index);
        }
    }

    pub(super) fn end_frame(&mut self, encoder: &mut wgpu::CommandEncoder) {
        if self.scopes.is_empty() {
            self.write_timestamp(encoder, 1);
        } else {
            self.end_scope(encoder, 0);
        }
    }

    /// Isolated target encoders can be discarded while the frame remains open.
    pub(super) fn checkpoint(&self) -> TimestampCheckpoint {
        TimestampCheckpoint {
            scopes: self.scopes.len(),
            pass_samples: self.pass_samples.len(),
            next_pass: self.allocator.next_pass.load(Ordering::Relaxed),
            dropped: self.dropped,
            active: self.active,
            dropped_children: self
                .active
                .map_or(0, |i| self.scopes[usize::from(i)].dropped_children),
        }
    }

    pub(super) fn discard_target(&mut self, checkpoint: TimestampCheckpoint) {
        // All target jobs have joined before the encoder and query reservations are discarded.
        self.scopes.truncate(checkpoint.scopes);
        self.pass_samples.truncate(checkpoint.pass_samples);
        self.allocator
            .next_pass
            .store(checkpoint.next_pass, Ordering::Relaxed);
        self.dropped = checkpoint.dropped;
        self.active = checkpoint.active;
        if let Some(i) = self.active {
            self.scopes[usize::from(i)].dropped_children = checkpoint.dropped_children;
        }
    }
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

    /// Advances non-blocking timing state transitions (retiring failed slots, encoding
    /// deferred Metal resolve blits for completed frames, and reading completed maps).
    /// Never blocks; returns the latest pending resolve submission index so callers with
    /// an explicit sync barrier can wait on it without polluting [`Renderer::poll_gpu`].
    pub(super) fn collect_with_context(
        &mut self,
        context: &GpuContext,
        owner: &GpuBoundary<'_>,
    ) -> Option<wgpu::SubmissionIndex> {
        let epoch = context.epoch();
        if self.epoch != epoch {
            return None;
        }
        let mut failed_tickets = Vec::new();
        for slot in &mut self.slots {
            match &slot.pending {
                Some(PendingSlot::Retiring { submission, .. }) => {
                    if submission.status() == GpuWorkStatus::Pending {
                        continue;
                    }
                    if let Some(PendingSlot::Retiring { reset_queries, .. }) = slot.pending.take()
                        && reset_queries
                    {
                        slot.rebuild_queries(context.device(), self.query_count);
                    }
                    continue;
                }
                Some(PendingSlot::AwaitingFrame { submission, .. }) => {
                    if submission.status() == GpuWorkStatus::Pending {
                        continue;
                    }
                }
                _ => continue,
            }
            let Some(PendingSlot::AwaitingFrame {
                submission,
                count,
                source,
                frame_index,
                submitted_at,
                mut scopes,
            }) = slot.pending.take()
            else {
                continue;
            };
            if submission.status() != GpuWorkStatus::Complete {
                if self.write_mode == TimestampWriteMode::PassBoundary && count > 0 {
                    slot.rebuild_queries(context.device(), self.query_count);
                }
                failed_tickets.push(submission.ticket());
                continue;
            }
            if count == 0 {
                let mut empty_scopes = 0u128;
                for scope in scopes.iter().skip(1) {
                    empty_scopes |= 1u128 << scope.index;
                }
                if let Some(root) = scopes.first_mut() {
                    root.gpu_start_offset = Some(Duration::ZERO);
                    root.gpu_duration = Some(Duration::ZERO);
                }
                let frame = GpuFrameTiming {
                    source,
                    frame_index,
                    duration: Duration::ZERO,
                };
                self.completed.publish(
                    submission.ticket(),
                    complete_timing(frame, submitted_at, scopes, empty_scopes, 0),
                );
                continue;
            }
            let mut encoder = context.create_command_encoder("nara_gpu_timestamp_resolve");
            Self::encode_resolve(slot, count, &mut encoder);
            let Ok((resolve_submission, raw_index)) =
                context.submit_owned(owner, [encoder.finish()], Vec::new())
            else {
                if self.write_mode == TimestampWriteMode::PassBoundary {
                    slot.rebuild_queries(context.device(), self.query_count);
                }
                failed_tickets.push(submission.ticket());
                continue;
            };
            if let Ok(map) = context.map_buffer_owned(
                owner,
                &resolve_submission,
                &slot.readback,
                wgpu::MapMode::Read,
            ) {
                slot.pending = Some(PendingSlot::AwaitingReadback(PendingTiming {
                    ticket: submission.ticket(),
                    source,
                    frame_index,
                    submitted_at,
                    map,
                    #[cfg(not(target_family = "wasm"))]
                    resolve_index: Some(raw_index),
                    scopes,
                }));
                #[cfg(target_family = "wasm")]
                let _ = raw_index;
            } else {
                slot.pending = Some(PendingSlot::Retiring {
                    submission: resolve_submission,
                    reset_queries: self.write_mode == TimestampWriteMode::PassBoundary,
                });
                failed_tickets.push(submission.ticket());
            }
        }
        for ticket in failed_tickets {
            self.record_failure(ticket);
        }
        self.collect_inner(epoch, Some(context.device()));
        #[cfg(not(target_family = "wasm"))]
        {
            self.slots
                .iter()
                .filter_map(|slot| match &slot.pending {
                    Some(PendingSlot::AwaitingReadback(pending)) => pending.resolve_index.clone(),
                    _ => None,
                })
                .next_back()
        }
        #[cfg(target_family = "wasm")]
        None
    }

    pub fn collect(&mut self, epoch: GpuEpoch) {
        self.collect_inner(epoch, None);
    }

    fn collect_inner(&mut self, epoch: GpuEpoch, device: Option<&wgpu::Device>) {
        if self.epoch != epoch {
            return;
        }
        let mut failed_tickets = Vec::new();
        for slot in &mut self.slots {
            let ready = matches!(
                &slot.pending,
                Some(PendingSlot::AwaitingReadback(pending))
                    if pending.map.status(epoch) != GpuWorkStatus::Pending
            );
            if !ready {
                continue;
            }
            let Some(PendingSlot::AwaitingReadback(mut pending)) = slot.pending.take() else {
                continue;
            };
            let period = self.sample_period_ns;
            let sample = read_mapped(&slot.readback, &pending.map, epoch, |data| {
                let (duration, empty_scopes, incomplete_scopes) = match self.write_mode {
                    TimestampWriteMode::PassBoundary => {
                        let rolled = roll_up_passes(
                            data,
                            &slot.pass_samples,
                            &mut pending.scopes,
                            &mut slot.tick_floor,
                            period,
                        )?;
                        (
                            rolled.duration,
                            rolled.empty_scopes,
                            rolled.incomplete_scopes,
                        )
                    }
                    TimestampWriteMode::Encoder => {
                        let origin = timestamp(data, 0)?;
                        let duration = elapsed(origin, timestamp(data, 1)?, period)?;
                        for scope in &mut pending.scopes {
                            let i = 2 * usize::from(scope.index);
                            if let Some(pair) = timestamp(data, i).zip(timestamp(data, i + 1)) {
                                set_interval(scope, origin, pair, period);
                            }
                        }
                        (duration, 0, 0)
                    }
                };
                let frame = GpuFrameTiming {
                    source: pending.source,
                    frame_index: pending.frame_index,
                    duration,
                };
                Some(complete_timing(
                    frame,
                    pending.submitted_at,
                    pending.scopes,
                    empty_scopes,
                    incomplete_scopes,
                ))
            });
            if let Some(sample) = sample {
                self.completed.publish(pending.ticket, sample);
            } else {
                if self.write_mode == TimestampWriteMode::PassBoundary
                    && let Some(device) = device
                {
                    slot.rebuild_queries(device, self.query_count);
                }
                failed_tickets.push(pending.ticket);
            }
        }
        for ticket in failed_tickets {
            self.record_failure(ticket);
        }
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

fn complete_timing(
    frame: GpuFrameTiming,
    submitted_at: TraceInstant,
    scopes: Vec<GpuTimingScope>,
    empty_scopes: u128,
    incomplete_scopes: u128,
) -> CompletedTiming {
    let passes = (!scopes.is_empty()).then(|| {
        let passes = scopes
            .iter()
            .filter_map(|scope| {
                let GpuScopeKind::Pass(id) = scope.kind else {
                    return None;
                };
                Some(GpuPassTiming {
                    target: scope.target?,
                    id,
                    start_offset: scope.gpu_start_offset,
                    duration: scope.gpu_duration,
                })
            })
            .collect();
        GpuPassTimings {
            frame,
            passes,
            submitted_at,
            scopes: GpuScopeTimings {
                scopes: scopes.into(),
                empty_scopes,
                incomplete_scopes,
                frame_index: frame.frame_index,
                submitted_at,
            },
        }
    });
    CompletedTiming { frame, passes }
}

const WRAP_HALF: u64 = 1u64 << 63;

fn set_interval(scope: &mut GpuTimingScope, origin: u64, (start, end): (u64, u64), period: f64) {
    // Round shared endpoints once relative to the frame, including on 24 MHz clocks.
    scope.gpu_start_offset = elapsed(origin, start, period);
    scope.gpu_duration = scope
        .gpu_start_offset
        .and_then(|offset| elapsed(origin, end, period)?.checked_sub(offset));
}

fn include_rel(bounds: &mut Option<(u64, u64)>, (start, end): (u64, u64)) {
    let (min, max) = bounds.get_or_insert((start, end));
    *min = (*min).min(start);
    *max = (*max).max(end);
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct RollupResult {
    duration: Duration,
    empty_scopes: u128,
    incomplete_scopes: u128,
}

fn roll_up_passes(
    data: &[u8],
    samples: &[PassSample],
    scopes: &mut [GpuTimingScope],
    tick_floor: &mut TickFloor,
    period: f64,
) -> Option<RollupResult> {
    // Track which scopes actually launched GPU passes vs remained empty, so empty
    // scopes under PassBoundary do not falsely invalidate parent exclusive_ns().
    let mut had_pass_mask = 0u128;
    let mut failed_pass_mask = 0u128;
    let mut raw_valid: Vec<(Option<u16>, u64, u64)> = Vec::with_capacity(samples.len());
    for sample in samples {
        let bit = sample.scope.map_or(0, |i| 1u128 << i);
        had_pass_mask |= bit;
        let i = 2 * sample.pass_index as usize;
        let Some((start, end)) = timestamp(data, i).zip(timestamp(data, i + 1)) else {
            failed_pass_mask |= bit;
            continue;
        };
        let span = end.wrapping_sub(start);
        if span >= WRAP_HALF {
            failed_pass_mask |= bit;
            continue;
        }
        raw_valid.push((sample.scope, start, end));
    }

    // Metal does not reset counter samples. Compute all bounds in wrap-safe relative
    // ticks so multi-sample frames crossing u64::MAX -> 0 and monotonic slot reuse work
    // cleanly without false positives or false negatives.
    let (ref_origin, rel_samples, next_floor) = match *tick_floor {
        TickFloor::Unseen | TickFloor::ZeroOnly => {
            let has_nonzero = raw_valid.iter().any(|&(_, s, e)| s != 0 || e != 0);
            if !has_nonzero {
                if raw_valid.is_empty() {
                    return None;
                }
                let rel = raw_valid
                    .iter()
                    .map(|&(scope, _, _)| (scope, 0u64, 0u64))
                    .collect::<Vec<_>>();
                (0u64, rel, TickFloor::ZeroOnly)
            } else {
                let mut filtered = Vec::with_capacity(raw_valid.len());
                for (scope, start, end) in raw_valid {
                    if start == 0 && end == 0 {
                        if let Some(i) = scope {
                            failed_pass_mask |= 1u128 << i;
                        }
                        continue;
                    }
                    filtered.push((scope, start, end));
                }
                // Pick the wrap-safe earliest start across filtered passes as ref_origin.
                let anchor = filtered[0].1;
                let mut min_delta = 0i64;
                for &(_, start, _) in &filtered {
                    let delta = start.wrapping_sub(anchor) as i64;
                    min_delta = min_delta.min(delta);
                }
                let ref_origin = anchor.wrapping_add(min_delta as u64);
                let mut rel = Vec::with_capacity(filtered.len());
                let mut max_end_off = 0u64;
                for (scope, start, end) in filtered {
                    let start_off = start.wrapping_sub(ref_origin);
                    let end_off = end.wrapping_sub(ref_origin);
                    if start_off >= WRAP_HALF || end_off < start_off || end_off >= WRAP_HALF {
                        if let Some(i) = scope {
                            failed_pass_mask |= 1u128 << i;
                        }
                        continue;
                    }
                    max_end_off = max_end_off.max(end_off);
                    rel.push((scope, start_off, end_off));
                }
                if rel.is_empty() {
                    return None;
                }
                (
                    ref_origin,
                    rel,
                    TickFloor::Monotonic(ref_origin.wrapping_add(max_end_off)),
                )
            }
        }
        TickFloor::Monotonic(floor) => {
            // Fresh samples must satisfy start >= floor and end > floor in wrap-safe order.
            // This rejects stale (floor, floor) slots while accepting fresh (floor, floor + 1).
            let mut rel = Vec::with_capacity(raw_valid.len());
            let mut max_end_off = 0u64;
            for (scope, start, end) in raw_valid {
                let start_off = start.wrapping_sub(floor);
                let end_off = end.wrapping_sub(floor);
                if start_off >= WRAP_HALF
                    || end_off == 0
                    || end_off >= WRAP_HALF
                    || end_off < start_off
                {
                    if let Some(i) = scope {
                        failed_pass_mask |= 1u128 << i;
                    }
                    continue;
                }
                max_end_off = max_end_off.max(end_off);
                rel.push((scope, start_off, end_off));
            }
            if rel.is_empty() {
                return None;
            }
            (
                floor,
                rel,
                TickFloor::Monotonic(floor.wrapping_add(max_end_off)),
            )
        }
    };

    let mut frame_bounds = None;
    let mut bounds = [None; MAX_PROFILED_SCOPES];
    for &(scope, start_off, end_off) in &rel_samples {
        include_rel(&mut frame_bounds, (start_off, end_off));
        if let Some(i) = scope {
            include_rel(&mut bounds[usize::from(i)], (start_off, end_off));
        }
    }
    let (frame_start_off, frame_end_off) = frame_bounds?;
    let origin = ref_origin.wrapping_add(frame_start_off);
    let end = ref_origin.wrapping_add(frame_end_off);
    *tick_floor = next_floor;

    // Propagate pass presence, failure/drop incompleteness, and bounds bottom-up.
    let mut incomplete_scopes = failed_pass_mask;
    for idx in (0..scopes.len()).rev() {
        let bit = 1u128 << idx;
        if scopes[idx].dropped_children != 0 {
            incomplete_scopes |= bit;
            // In PassBoundary mode, a dropped pass in a child means its rolled-up interval
            // may omit work, so mark its parent incomplete too to protect exclusive_ns().
            if let Some(parent) = scopes[idx].parent {
                incomplete_scopes |= 1u128 << parent;
            }
        }
        if let Some((start_off, end_off)) = bounds[idx] {
            let abs_pair = (
                ref_origin.wrapping_add(start_off),
                ref_origin.wrapping_add(end_off),
            );
            set_interval(&mut scopes[idx], origin, abs_pair, period);
            if let Some(parent) = scopes[idx].parent {
                include_rel(&mut bounds[usize::from(parent)], (start_off, end_off));
            }
        }
        if let Some(parent) = scopes[idx].parent {
            let pbit = 1u128 << parent;
            if had_pass_mask & bit != 0 {
                had_pass_mask |= pbit;
            }
            if failed_pass_mask & bit != 0 {
                incomplete_scopes |= pbit;
            }
        }
    }
    let mut empty_scopes = 0u128;
    for (idx, scope) in scopes.iter().enumerate() {
        let bit = 1u128 << idx;
        if had_pass_mask & bit == 0 && scope.dropped_children == 0 {
            empty_scopes |= bit;
        }
    }
    Some(RollupResult {
        duration: elapsed(origin, end, period)?,
        empty_scopes,
        incomplete_scopes,
    })
}

fn timestamp(bytes: &[u8], index: usize) -> Option<u64> {
    bytes
        .as_chunks::<8>()
        .0
        .get(index)
        .copied()
        .map(u64::from_ne_bytes)
        // Metal resolves unwritten or failed counter samples to MTLCounterErrorValue (u64::MAX).
        .filter(|&value| value != u64::MAX)
}

fn elapsed(start: u64, end: u64, period_ns: f64) -> Option<Duration> {
    let ticks = end.wrapping_sub(start);
    if ticks >= WRAP_HALF {
        return None;
    }
    Duration::try_from_secs_f64(ticks as f64 * period_ns * 1e-9).ok()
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
const COUNTER_BUFFER_SIZE: u64 = (GPU_COUNTER_COUNT * size_of::<u32>()) as u64;

/// Latest completed counter bank and the submission whose commands wrote it.
#[derive(Clone, Debug)]
pub struct GpuCounterSample {
    pub ticket: SubmissionTicket,
    pub values: [u32; GPU_COUNTER_COUNT],
}

impl GpuCounterSample {
    pub fn read(&self, range: GpuCounterRange) -> &[u32] {
        let indices = range.indices();
        &self.values[indices.start as usize..indices.end as usize]
    }
}

/// GPU-writable counter banks and their readbacks, owned by one device epoch.
pub(super) struct GpuCounterPool {
    epoch: GpuEpoch,
    slots: [CounterSlot; SLOT_COUNT],
    next_slot: usize,
}

struct CounterSlot {
    storage: wgpu::Buffer,
    readback: GpuMapBuffer,
    pending: Option<GpuMap>,
    completed: Option<(SubmissionTicket, [u32; GPU_COUNTER_COUNT])>,
}

pub(super) struct CounterRecording {
    index: usize,
    storage: wgpu::Buffer,
    pub(super) used: bool,
}

impl CounterRecording {
    pub(super) fn buffer(&mut self, encoder: &mut wgpu::CommandEncoder) -> &wgpu::Buffer {
        if !self.used {
            encoder.clear_buffer(&self.storage, 0, None);
            self.used = true;
        }
        &self.storage
    }
}

impl GpuCounterPool {
    pub(super) fn new(context: &GpuContext) -> Result<Self, WgpuRenderError> {
        context.owner()?.check_live()?;
        let device = context.device();
        let limits = device.limits();
        if limits.max_storage_buffers_per_shader_stage == 0
            || COUNTER_BUFFER_SIZE
                > limits
                    .max_buffer_size
                    .min(limits.max_storage_buffer_binding_size)
        {
            return Err(WgpuRenderError::Capacity("GPU counter buffer"));
        }
        let slots = std::array::from_fn(|_| {
            let storage = device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("nara_gpu_counters"),
                size: COUNTER_BUFFER_SIZE,
                usage: wgpu::BufferUsages::STORAGE
                    | wgpu::BufferUsages::COPY_SRC
                    | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            });
            let readback = context.create_map_buffer(&wgpu::BufferDescriptor {
                label: Some("nara_gpu_counter_readback"),
                size: COUNTER_BUFFER_SIZE,
                usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
                mapped_at_creation: false,
            });
            context.record_compute_buffer_creation();
            context.record_compute_buffer_creation();
            CounterSlot {
                storage,
                readback,
                pending: None,
                completed: None,
            }
        });
        Ok(Self {
            epoch: context.epoch(),
            slots,
            next_slot: 0,
        })
    }

    pub(super) fn begin(&mut self, epoch: GpuEpoch) -> Option<CounterRecording> {
        if self.epoch != epoch {
            return None;
        }
        let index = (0..SLOT_COUNT)
            .map(|offset| (self.next_slot + offset) % SLOT_COUNT)
            .find(|&index| self.slots[index].pending.is_none())?;
        self.next_slot = (index + 1) % SLOT_COUNT;
        Some(CounterRecording {
            index,
            storage: self.slots[index].storage.clone(),
            used: false,
        })
    }

    pub(super) fn resolve(&self, recording: &CounterRecording, encoder: &mut wgpu::CommandEncoder) {
        if recording.used {
            encoder.copy_buffer_to_buffer(
                &recording.storage,
                0,
                self.slots[recording.index].readback.buffer(),
                0,
                COUNTER_BUFFER_SIZE,
            );
        }
    }

    pub(super) fn submit(
        &mut self,
        recording: CounterRecording,
        context: &GpuContext,
        owner: &GpuBoundary<'_>,
        submission: &GpuSubmission,
    ) {
        if recording.used {
            let slot = &mut self.slots[recording.index];
            slot.pending = context
                .map_buffer_owned(owner, submission, &slot.readback, wgpu::MapMode::Read)
                .ok();
        }
    }

    pub(super) fn collect(&mut self, epoch: GpuEpoch) {
        if self.epoch != epoch {
            return;
        }
        for slot in &mut self.slots {
            let Some(map) = slot
                .pending
                .take_if(|map| map.status(epoch) != GpuWorkStatus::Pending)
            else {
                continue;
            };
            if let Some(values) = read_mapped(&slot.readback, &map, epoch, |data| {
                let words: &[[u8; 4]; GPU_COUNTER_COUNT] =
                    data.as_chunks::<4>().0.try_into().ok()?;
                Some(words.map(u32::from_le_bytes))
            }) {
                slot.completed = Some((map.ticket(), values));
            }
        }
    }

    pub(super) fn latest(&self) -> Option<GpuCounterSample> {
        let (ticket, values) = self
            .slots
            .iter()
            .filter_map(|slot| slot.completed.as_ref())
            .max_by_key(|(ticket, _)| ticket.serial)?;
        Some(GpuCounterSample {
            ticket: *ticket,
            values: *values,
        })
    }

    pub(super) fn for_submission(&self, ticket: SubmissionTicket) -> Option<&[u32]> {
        if self.epoch != ticket.epoch {
            return None;
        }
        self.slots.iter().find_map(|slot| {
            let (sample_ticket, values) = slot.completed.as_ref()?;
            (*sample_ticket == ticket).then_some(values.as_slice())
        })
    }
}

#[cfg(test)]
#[path = "../../tests/unit/gpu/timing.rs"]
mod tests;
