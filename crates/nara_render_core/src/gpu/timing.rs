use std::{collections::VecDeque, sync::Arc, time::Duration};

use nara_app::profiling::{ChromeTraceRecorder, GpuTraceSpan, TraceInstant};
#[cfg(test)]
use std::num::NonZeroU32;

use crate::{
    RenderFramePacket, RenderFrameSourceGeneration, RenderTarget, gpu::GpuScopeKind, graph::PassId,
};

use super::{
    GpuContext, GpuEpoch, GpuMap, GpuMapBuffer, GpuSubmission, GpuWorkStatus, SubmissionTicket,
    WgpuRenderError, work::GpuBoundary,
};

const SLOT_COUNT: usize = 3;
const COMPLETED_TIMING_LIMIT: usize = 32;
pub const MAX_PROFILED_SCOPES: usize = 128;
const QUERY_COUNT: u32 = 2 * MAX_PROFILED_SCOPES as u32;
const QUERY_SIZE: u64 = wgpu::QUERY_SIZE as u64;
const _: () = {
    assert!(QUERY_COUNT <= wgpu::QUERY_SET_MAX_QUERIES);
    assert!(MAX_PROFILED_SCOPES <= u8::MAX as usize + 1);
};

/// GPU execution time between the endpoints of a render submission. Presentation is outside
/// this interval. The result arrives asynchronously and carries its original frame identity.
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
            indices[usize::from(scope.index)] = Some(index);
            kept.push(GpuTimingScope {
                index,
                parent,
                ..scope
            });
        }
        self.scopes.scopes = kept.into();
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
    /// Direct children omitted when the query set filled up.
    pub dropped_children: u32,
    pub index: u16,
    pub parent: Option<u16>,
    pub depth: u8,
    pub kind: GpuScopeKind,
    pub label: &'static str,
    pub target: Option<RenderTarget>,
    pub cpu_start: TraceInstant,
    pub cpu_duration: Duration,
    pub gpu_start_offset: Option<Duration>,
    pub gpu_duration: Option<Duration>,
}

/// A bounded scope tree stored in preorder. Scope indices are local to this sample.
#[derive(Debug, Clone)]
pub struct GpuScopeTimings {
    scopes: Arc<[GpuTimingScope]>,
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
        let mut scopes = Vec::with_capacity(self.scopes.len());
        for s in self.flat() {
            dropped_scopes = dropped_scopes.saturating_add(s.dropped_children);
            let nanos = |d: Duration| u64::try_from(d.as_nanos()).ok();
            let interval = s
                .gpu_start_offset
                .and_then(nanos)
                .zip(s.gpu_duration.and_then(nanos));
            let Some((start_ns, duration_ns)) =
                interval.filter(|(start, duration)| start.checked_add(*duration).is_some())
            else {
                if let Some(parent) = s.parent {
                    missing.insert(parent);
                }
                continue;
            };
            scopes.push(GpuScope {
                index: s.index,
                parent: s.parent,
                name: s.label.into(),
                start_ns,
                duration_ns,
                has_missing_children: s.dropped_children != 0,
            });
        }
        for scope in &mut scopes {
            scope.has_missing_children |= missing.contains(&scope.index);
        }
        GpuPassTree {
            ticket,
            frame_key,
            gpu_duration_ns,
            complete: dropped_scopes == 0 && scopes.len() == self.scopes.len(),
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
    sample_period_ns: f64,
    completed: CompletedTimings,
    failures: VecDeque<SubmissionTicket>,
    overflow: VecDeque<(SubmissionTicket, u32)>,
}

#[derive(Clone)]
struct TimestampMarker {
    pipeline: wgpu::ComputePipeline,
    bind_group: Option<wgpu::BindGroup>,
}

#[derive(Clone)]
enum TimestampWriteMode {
    Encoder,
    ComputePass(TimestampMarker),
}

impl TimestampMarker {
    fn new(context: &GpuContext) -> Self {
        let device = context.device();
        let has_storage = device.limits().max_storage_buffers_per_shader_stage > 0;
        if has_storage {
            let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
                label: Some("nara_gpu_timestamp_marker"),
                source: wgpu::ShaderSource::Wgsl(
                    "@group(0) @binding(0) var<storage, read_write> marker: u32;\n\
                     @compute @workgroup_size(1) fn mark() { marker = marker + 1u; }\n"
                        .into(),
                ),
            });
            let bind_group_layout =
                device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
                    label: Some("nara_gpu_timestamp_marker"),
                    entries: &[wgpu::BindGroupLayoutEntry {
                        binding: 0,
                        visibility: wgpu::ShaderStages::COMPUTE,
                        ty: wgpu::BindingType::Buffer {
                            ty: wgpu::BufferBindingType::Storage { read_only: false },
                            has_dynamic_offset: false,
                            min_binding_size: std::num::NonZeroU64::new(4),
                        },
                        count: None,
                    }],
                });
            let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                label: Some("nara_gpu_timestamp_marker"),
                bind_group_layouts: &[Some(&bind_group_layout)],
                immediate_size: 0,
            });
            let pipeline = super::work::create_compute_pipeline(
                device,
                &wgpu::ComputePipelineDescriptor {
                    label: Some("nara_gpu_timestamp_marker"),
                    layout: Some(&pipeline_layout),
                    module: &shader,
                    entry_point: Some("mark"),
                    compilation_options: Default::default(),
                    cache: context.pipeline_cache(),
                },
            );
            let buffer = device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("nara_gpu_timestamp_marker"),
                size: 4,
                usage: wgpu::BufferUsages::STORAGE,
                mapped_at_creation: false,
            });
            let bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("nara_gpu_timestamp_marker"),
                layout: &bind_group_layout,
                entries: &[wgpu::BindGroupEntry {
                    binding: 0,
                    resource: buffer.as_entire_binding(),
                }],
            });
            Self {
                pipeline,
                bind_group: Some(bind_group),
            }
        } else {
            let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
                label: Some("nara_gpu_timestamp_marker"),
                source: wgpu::ShaderSource::Wgsl(
                    "@compute @workgroup_size(1) fn mark() {}\n".into(),
                ),
            });
            let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                label: Some("nara_gpu_timestamp_marker"),
                bind_group_layouts: &[],
                immediate_size: 0,
            });
            let pipeline = super::work::create_compute_pipeline(
                device,
                &wgpu::ComputePipelineDescriptor {
                    label: Some("nara_gpu_timestamp_marker"),
                    layout: Some(&pipeline_layout),
                    module: &shader,
                    entry_point: Some("mark"),
                    compilation_options: Default::default(),
                    cache: context.pipeline_cache(),
                },
            );
            Self {
                pipeline,
                bind_group: None,
            }
        }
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

fn write_timestamp(
    encoder: &mut wgpu::CommandEncoder,
    query_set: &wgpu::QuerySet,
    index: u32,
    write_mode: &TimestampWriteMode,
) {
    match write_mode {
        TimestampWriteMode::Encoder => {
            encoder.write_timestamp(query_set, index);
        }
        TimestampWriteMode::ComputePass(marker) => {
            // A 1x1x1 compute marker marks the bounds of nodes that can encode several passes
            // and copies. Empty compute encoders with zero dispatches are elided by Apple
            // Silicon Metal drivers, leaving counter sample slots at zero. Sampling at
            // beginning_of_pass ensures the counter sample is committed before the marker
            // shader writes the dependency buffer.
            let mut pass = encoder.begin_compute_pass(&wgpu::ComputePassDescriptor {
                label: Some("nara_gpu_timestamp"),
                timestamp_writes: Some(wgpu::ComputePassTimestampWrites {
                    query_set,
                    beginning_of_pass_write_index: Some(index),
                    end_of_pass_write_index: None,
                }),
            });
            pass.set_pipeline(&marker.pipeline);
            if let Some(bind_group) = &marker.bind_group {
                pass.set_bind_group(0, bind_group, &[]);
            }
            pass.dispatch_workgroups(1, 1, 1);
        }
    }
}

struct Slot {
    queries: wgpu::QuerySet,
    resolved: wgpu::Buffer,
    readback: GpuMapBuffer,
    pending: Option<PendingSlot>,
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
}

impl PendingSlot {
    fn ticket(&self) -> SubmissionTicket {
        match self {
            Self::AwaitingFrame { submission, .. } => submission.ticket(),
            Self::AwaitingReadback(pending) => pending.ticket,
        }
    }
}

struct PendingTiming {
    ticket: SubmissionTicket,
    source: RenderFrameSourceGeneration,
    frame_index: u64,
    submitted_at: TraceInstant,
    map: GpuMap,
    scopes: Vec<GpuTimingScope>,
}

pub(super) struct TimestampRecording {
    index: usize,
    write_mode: TimestampWriteMode,
    queries: wgpu::QuerySet,
    scopes: Vec<GpuTimingScope>,
    active: Option<u16>,
    dropped: u32,
    profile_subpasses: bool,
}

/// One worker owns both endpoints. The owner reserves the preorder index before
/// dispatch, so completion order never changes the tree or the resolve size.
#[cfg(not(target_family = "wasm"))]
pub(super) struct ParallelTimestampRange {
    scope: GpuTimingScope,
    queries: wgpu::QuerySet,
    mode: TimestampWriteMode,
}

#[cfg(not(target_family = "wasm"))]
impl ParallelTimestampRange {
    fn begin_index(&self) -> u32 {
        2 * u32::from(self.scope.index)
    }

    pub(super) fn begin(&mut self, encoder: &mut wgpu::CommandEncoder) {
        self.scope.cpu_start = TraceInstant::now();
        write_timestamp(encoder, &self.queries, self.begin_index(), &self.mode);
    }

    pub(super) fn finish(mut self, encoder: &mut wgpu::CommandEncoder) -> GpuTimingScope {
        write_timestamp(encoder, &self.queries, self.begin_index() + 1, &self.mode);
        self.scope.cpu_duration =
            TraceInstant::now().saturating_duration_since(self.scope.cpu_start);
        self.scope
    }
}

impl TimestampRecording {
    pub(super) fn profiles_subpasses(&self) -> bool {
        self.profile_subpasses && self.active.is_some()
    }

    fn allocate_scope(&mut self, kind: GpuScopeKind) -> Option<u16> {
        if self.scopes.len() == MAX_PROFILED_SCOPES {
            self.dropped = self.dropped.saturating_add(1);
            if let Some(parent) = self
                .active
                .and_then(|index| self.scopes.get_mut(usize::from(index)))
            {
                parent.dropped_children = parent.dropped_children.saturating_add(1);
            }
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
        if !self.profiles_subpasses() {
            return None;
        }
        let index = self.allocate_scope(GpuScopeKind::Subpass(label))?;
        Some(ParallelTimestampRange {
            scope: self.scopes[usize::from(index)],
            queries: self.queries.clone(),
            mode: self.write_mode.clone(),
        })
    }

    #[cfg(not(target_family = "wasm"))]
    pub(super) fn merge_parallel_scope(&mut self, scope: GpuTimingScope) {
        let slot = &mut self.scopes[usize::from(scope.index)];
        debug_assert_eq!(slot.kind, scope.kind);
        *slot = scope;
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
        write_timestamp(encoder, &self.queries, index, &self.write_mode);
    }

    pub(super) fn end_frame(&mut self, encoder: &mut wgpu::CommandEncoder) {
        if self.scopes.is_empty() {
            self.write_timestamp(encoder, 1);
        } else {
            self.end_scope(encoder, 0);
        }
    }

    /// Isolated target encoders can be discarded while the frame remains open.
    pub(super) fn checkpoint(&self) -> usize {
        self.scopes.len()
    }

    pub(super) fn discard_target(&mut self, checkpoint: usize) {
        self.scopes.truncate(checkpoint);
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
            TimestampWriteMode::ComputePass(TimestampMarker::new(context))
        };
        let size = QUERY_SIZE * u64::from(QUERY_COUNT);
        let slots = std::array::from_fn(|_| Slot {
            queries: device.create_query_set(&wgpu::QuerySetDescriptor {
                label: Some("nara_gpu_frame_time"),
                ty: wgpu::QueryType::Timestamp,
                count: QUERY_COUNT,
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
            sample_period_ns,
            completed: CompletedTimings::default(),
            failures: VecDeque::new(),
            overflow: VecDeque::new(),
        })
    }

    pub(super) fn begin_recording(
        &self,
        encoder: &mut wgpu::CommandEncoder,
        profile_passes: bool,
        profile_subpasses: bool,
    ) -> Option<TimestampRecording> {
        let index = self.slots.iter().position(|slot| slot.pending.is_none())?;
        let mut recording = TimestampRecording {
            index,
            write_mode: self.write_mode.clone(),
            queries: self.slots[index].queries.clone(),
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

    /// Adapters without `TIMESTAMP_QUERY_INSIDE_ENCODERS` (notably Apple Silicon Metal)
    /// drain hardware counter samples asynchronously relative to blit `resolveCounters`
    /// within the same submission. Deferring resolve until the sampling submission's
    /// completion callback has fired guarantees all counter samples are flushed.
    pub(super) fn defers_resolve(&self) -> bool {
        matches!(self.write_mode, TimestampWriteMode::ComputePass(_))
    }

    pub(super) fn resolve_recording(
        &self,
        recording: &TimestampRecording,
        encoder: &mut wgpu::CommandEncoder,
    ) {
        let slot = &self.slots[recording.index];
        let count = 2 * recording.scopes.len().max(1) as u32;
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
        let slot = &mut self.slots[recording.index];
        if defers_resolve {
            let count = 2 * recording.scopes.len().max(1) as u32;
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
                scopes: recording.scopes,
            }));
        } else {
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
            .any(|s| s.pending.as_ref().is_some_and(|p| p.ticket() == ticket))
    }
    pub fn dropped_scopes(&self, ticket: SubmissionTicket) -> u32 {
        self.overflow
            .iter()
            .find(|(t, _)| *t == ticket)
            .map_or(0, |v| v.1)
    }

    pub(super) fn collect_with_context(
        &mut self,
        context: &GpuContext,
        owner: &GpuBoundary<'_>,
        queue_idle: bool,
    ) {
        let epoch = context.epoch();
        if self.epoch != epoch {
            return;
        }
        #[cfg(not(target_family = "wasm"))]
        let mut last_resolve_index = None;
        let mut failed_tickets = Vec::new();
        for slot in &mut self.slots {
            let status = match &slot.pending {
                Some(PendingSlot::AwaitingFrame { submission, .. }) => submission.status(),
                _ => continue,
            };
            if status == GpuWorkStatus::Pending {
                continue;
            }
            let Some(PendingSlot::AwaitingFrame {
                submission,
                count,
                source,
                frame_index,
                submitted_at,
                scopes,
            }) = slot.pending.take()
            else {
                continue;
            };
            if status != GpuWorkStatus::Complete {
                failed_tickets.push(submission.ticket());
                continue;
            }
            let mut encoder = context.create_command_encoder("nara_gpu_timestamp_resolve");
            Self::encode_resolve(slot, count, &mut encoder);
            let Ok((resolve_submission, raw_index)) =
                context.submit_owned(owner, [encoder.finish()], Vec::new())
            else {
                failed_tickets.push(submission.ticket());
                continue;
            };
            if let Ok(map) = context.map_buffer_owned(
                owner,
                &resolve_submission,
                &slot.readback,
                wgpu::MapMode::Read,
            ) {
                #[cfg(not(target_family = "wasm"))]
                {
                    last_resolve_index = Some(raw_index);
                }
                #[cfg(target_family = "wasm")]
                let _ = raw_index;
                slot.pending = Some(PendingSlot::AwaitingReadback(PendingTiming {
                    ticket: submission.ticket(),
                    source,
                    frame_index,
                    submitted_at,
                    map,
                    scopes,
                }));
            } else {
                failed_tickets.push(submission.ticket());
            }
        }
        for ticket in failed_tickets {
            self.record_failure(ticket);
        }
        // When the caller already drained the queue (e.g. offscreen step or test wait),
        // finish the tiny 2 KB resolve blit immediately so timings are visible right away
        // without blocking async streaming frames when the queue is busy.
        #[cfg(not(target_family = "wasm"))]
        if queue_idle && let Some(index) = last_resolve_index {
            let _ = context.device().poll(wgpu::PollType::Wait {
                submission_index: Some(index),
                timeout: Some(Duration::from_millis(50)),
            });
            let _ = context.poll_owned(owner);
        }
        #[cfg(target_family = "wasm")]
        let _ = queue_idle;
        self.collect(epoch);
    }
    pub fn collect(&mut self, epoch: GpuEpoch) {
        if self.epoch != epoch {
            return;
        }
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
                let start = timestamp(data, 0)?;
                let duration = elapsed(start, timestamp(data, 1)?, period)?;
                let frame = GpuFrameTiming {
                    source: pending.source,
                    frame_index: pending.frame_index,
                    duration,
                };
                for scope in &mut pending.scopes {
                    let index = 2 * usize::from(scope.index);
                    let scope_start = timestamp(data, index);
                    scope.gpu_start_offset =
                        scope_start.and_then(|tick| elapsed(start, tick, period));
                    scope.gpu_duration = scope_start
                        .zip(timestamp(data, index + 1))
                        .and_then(|(start, end)| elapsed(start, end, period));
                }
                let passes = (!pending.scopes.is_empty()).then(|| {
                    let scopes = std::mem::take(&mut pending.scopes);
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
                        submitted_at: pending.submitted_at,
                        scopes: GpuScopeTimings {
                            scopes: scopes.into(),
                            frame_index: frame.frame_index,
                            submitted_at: pending.submitted_at,
                        },
                    }
                });
                Some(CompletedTiming { frame, passes })
            });
            if let Some(sample) = sample {
                self.completed.publish(pending.ticket, sample);
            } else {
                if self.failures.len() == COMPLETED_TIMING_LIMIT {
                    self.failures.pop_front();
                }
                self.failures.push_back(pending.ticket);
            }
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
    let ticks = end.checked_sub(start)?;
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

#[cfg(all(test, not(target_family = "wasm")))]
#[test]
fn parallel_ranges_are_disjoint_and_merge_by_index() {
    let (device, _queue) = wgpu::Device::noop(&wgpu::DeviceDescriptor {
        label: Some("nara_test_timing"),
        required_features: wgpu::Features::TIMESTAMP_QUERY
            | wgpu::Features::TIMESTAMP_QUERY_INSIDE_ENCODERS,
        ..Default::default()
    });
    let queries = device.create_query_set(&wgpu::QuerySetDescriptor {
        label: Some("nara_test_scopes"),
        ty: wgpu::QueryType::Timestamp,
        count: QUERY_COUNT,
    });
    let mut frame = TimestampRecording {
        index: 0,
        write_mode: TimestampWriteMode::Encoder,
        queries,
        scopes: Vec::new(),
        active: None,
        dropped: 0,
        profile_subpasses: true,
    };
    frame.active = frame.allocate_scope(GpuScopeKind::Frame);
    let a = frame.reserve_parallel_range("test.first").unwrap();
    let b = frame.reserve_parallel_range("test.second").unwrap();
    assert_eq!((a.begin_index(), b.begin_index()), (2, 4));
    for mut range in [b, a] {
        let mut encoder = super::debug::create_command_encoder(&device, "nara_test_timing");
        range.begin(&mut encoder);
        let scope = range.finish(&mut encoder);
        frame.merge_parallel_scope(scope);
        drop(encoder.finish());
    }
    assert_eq!(frame.active, Some(0));
    assert_eq!(frame.scopes[1].label, "test.first");
    assert_eq!(frame.scopes[2].parent, Some(0));
    frame.discard_target(1);
    assert_eq!(
        frame
            .reserve_parallel_range("test.retry")
            .unwrap()
            .begin_index(),
        2
    );
}
