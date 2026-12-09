use std::{collections::VecDeque, sync::Arc, time::Duration};

use nara_app::profiling::{ChromeTraceRecorder, GpuTraceSpan, TraceInstant};

use crate::{RenderFramePacket, RenderFrameSourceGeneration, RenderTarget, graph::PassId};

use super::{
    GpuContext, GpuEpoch, GpuMap, GpuSubmission, GpuWorkStatus, SubmissionTicket, work::GpuBoundary,
};

const SLOT_COUNT: usize = 3;
const COMPLETED_TIMING_LIMIT: usize = 32;
const MAX_PROFILED_PASSES: usize = 64;
const QUERY_COUNT: u32 = 2 + 2 * MAX_PROFILED_PASSES as u32;
const QUERY_SIZE: u64 = std::mem::size_of::<u64>() as u64;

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
}

impl GpuPassTimings {
    /// Uses CPU queue submission as an approximate origin for the GPU timestamps. Pass offsets
    /// and durations come from GPU queries. Queue delay is outside this clock correlation.
    pub fn to_trace_spans(&self, recorder: &ChromeTraceRecorder) -> Vec<GpuTraceSpan> {
        let frame_start = recorder.timestamp_us(self.submitted_at);
        self.passes
            .iter()
            .filter_map(|pass| {
                let start = pass.start_offset?;
                let duration = pass.duration?;
                let offset_us = u64::try_from(start.as_micros()).ok()?;
                let end_us = u64::try_from(start.checked_add(duration)?.as_micros()).ok()?;
                Some(GpuTraceSpan {
                    label: pass.id.0.into(),
                    target: format!("{:?}", pass.target),
                    start_us: frame_start.saturating_add(offset_us),
                    duration_us: end_us - offset_us,
                    frame_index: self.frame.frame_index,
                })
            })
            .collect()
    }
}

/// A bounded ring of timestamp readbacks and a history of completed samples by submission.
/// A busy device can skip a sample without blocking.
pub struct GpuTimestampProfiler {
    slots: [Slot; SLOT_COUNT],
    encoder_timestamps: bool,
    sample_period_ns: f64,
    completed: CompletedTimings,
}

#[derive(Clone)]
struct CompletedTiming {
    frame: GpuFrameTiming,
    passes: Option<GpuPassTimings>,
}

#[derive(Default)]
struct CompletedTimings {
    recent: VecDeque<(SubmissionTicket, CompletedTiming)>,
    latest: Option<CompletedTiming>,
}

impl CompletedTimings {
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
    encoder_timestamps: bool,
) {
    if encoder_timestamps {
        encoder.write_timestamp(query_set, index);
    } else {
        // Empty passes mark the bounds of nodes that can encode several passes and copies.
        let starts_interval = index.is_multiple_of(2);
        drop(encoder.begin_compute_pass(&wgpu::ComputePassDescriptor {
            label: Some("nara_gpu_timestamp"),
            timestamp_writes: Some(wgpu::ComputePassTimestampWrites {
                query_set,
                beginning_of_pass_write_index: starts_interval.then_some(index),
                end_of_pass_write_index: (!starts_interval).then_some(index),
            }),
        }));
    }
}

struct Slot {
    queries: wgpu::QuerySet,
    resolved: wgpu::Buffer,
    readback: super::GpuMapBuffer,
    pending: Option<PendingTiming>,
}

struct PendingTiming {
    source: RenderFrameSourceGeneration,
    frame_index: u64,
    submitted_at: TraceInstant,
    map: GpuMap,
    passes: Vec<(RenderTarget, PassId)>,
}

pub(super) struct TimestampRecording {
    index: usize,
    encoder_timestamps: bool,
    queries: Option<wgpu::QuerySet>,
    passes: Vec<(RenderTarget, PassId)>,
}

impl TimestampRecording {
    pub(super) fn begin_pass(
        &mut self,
        encoder: &mut wgpu::CommandEncoder,
        target: RenderTarget,
        id: PassId,
    ) -> Option<u32> {
        let queries = self.queries.as_ref()?;
        if self.passes.len() == MAX_PROFILED_PASSES {
            return None;
        }
        let start = 2 + 2 * self.passes.len() as u32;
        self.passes.push((target, id));
        write_timestamp(encoder, queries, start, self.encoder_timestamps);
        Some(start + 1)
    }

    pub(super) fn end_pass(&self, encoder: &mut wgpu::CommandEncoder, end: u32) {
        if let Some(queries) = &self.queries {
            write_timestamp(encoder, queries, end, self.encoder_timestamps);
        }
    }
}

impl GpuTimestampProfiler {
    /// Drains completed samples for tracing. The latest observation remains available.
    pub fn drain_completed(
        &mut self,
    ) -> impl Iterator<Item = (SubmissionTicket, GpuFrameTiming, Option<GpuPassTimings>)> + '_ {
        self.completed
            .recent
            .drain(..)
            .map(|(ticket, timing)| (ticket, timing.frame, timing.passes))
    }

    pub fn new(context: &GpuContext) -> Option<Self> {
        let device = context.device();
        let features = device.features();
        let sample_period_ns = f64::from(context.queue().get_timestamp_period());
        if !features.contains(wgpu::Features::TIMESTAMP_QUERY)
            || !sample_period_ns.is_finite()
            || sample_period_ns <= 0.0
        {
            return None;
        }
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
        Some(Self {
            slots,
            encoder_timestamps: features.contains(wgpu::Features::TIMESTAMP_QUERY_INSIDE_ENCODERS),
            sample_period_ns,
            completed: CompletedTimings::default(),
        })
    }

    /// Writes the first timestamp and returns its slot. Call `resolve` before submit or discard
    /// the encoder.
    pub fn begin(&self, encoder: &mut wgpu::CommandEncoder) -> Option<usize> {
        let index = self.slots.iter().position(|slot| slot.pending.is_none())?;
        write_timestamp(
            encoder,
            &self.slots[index].queries,
            0,
            self.encoder_timestamps,
        );
        Some(index)
    }

    pub fn resolve(&self, index: usize, encoder: &mut wgpu::CommandEncoder) {
        self.resolve_queries(index, encoder, 2);
    }

    fn resolve_queries(&self, index: usize, encoder: &mut wgpu::CommandEncoder, count: u32) {
        let slot = &self.slots[index];
        write_timestamp(encoder, &slot.queries, 1, self.encoder_timestamps);
        encoder.resolve_query_set(&slot.queries, 0..count, &slot.resolved, 0);
        encoder.copy_buffer_to_buffer(
            &slot.resolved,
            0,
            slot.readback.buffer(),
            0,
            u64::from(count) * QUERY_SIZE,
        );
    }

    pub(super) fn begin_recording(
        &self,
        encoder: &mut wgpu::CommandEncoder,
        profile_passes: bool,
    ) -> Option<TimestampRecording> {
        let index = self.begin(encoder)?;
        Some(TimestampRecording {
            index,
            encoder_timestamps: self.encoder_timestamps,
            queries: profile_passes.then(|| self.slots[index].queries.clone()),
            passes: Vec::new(),
        })
    }

    pub(super) fn resolve_recording(
        &self,
        recording: &TimestampRecording,
        encoder: &mut wgpu::CommandEncoder,
    ) {
        let passes = recording.passes.len() as u32;
        self.resolve_queries(recording.index, encoder, 2 + 2 * passes);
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
        let slot = &mut self.slots[recording.index];
        if let Ok(map) =
            context.map_buffer_owned(owner, ticket, &slot.readback, wgpu::MapMode::Read)
        {
            slot.pending = Some(PendingTiming {
                source: packet.source_generation(),
                frame_index: packet.frame_index(),
                submitted_at,
                map,
                passes: recording.passes,
            });
        }
    }

    pub fn collect(&mut self, epoch: GpuEpoch) {
        for slot in &mut self.slots {
            let Some(pending) = slot
                .pending
                .take_if(|pending| pending.map.status(epoch) != GpuWorkStatus::Pending)
            else {
                continue;
            };
            if pending.map.status(epoch) != GpuWorkStatus::Complete {
                continue;
            }
            let readback = slot.readback.buffer();
            if let Ok(data) = readback.get_mapped_range(..)
                && let Some(start) = timestamp(&data, 0)
                && let Some(duration) =
                    timestamp(&data, 1).and_then(|end| elapsed(start, end, self.sample_period_ns))
                && pending.map.status(epoch) == GpuWorkStatus::Complete
            {
                let frame = GpuFrameTiming {
                    source: pending.source,
                    frame_index: pending.frame_index,
                    duration,
                };
                let passes = (!pending.passes.is_empty()).then(|| GpuPassTimings {
                    frame,
                    submitted_at: pending.submitted_at,
                    passes: pending
                        .passes
                        .into_iter()
                        .enumerate()
                        .map(|(index, (target, id))| {
                            let pass_start = timestamp(&data, 2 + 2 * index);
                            let pass_end = timestamp(&data, 3 + 2 * index);
                            GpuPassTiming {
                                target,
                                id,
                                start_offset: pass_start
                                    .and_then(|value| elapsed(start, value, self.sample_period_ns)),
                                duration: pass_start.zip(pass_end).and_then(|(start, end)| {
                                    elapsed(start, end, self.sample_period_ns)
                                }),
                            }
                        })
                        .collect(),
                });
                self.completed
                    .publish(pending.map.ticket(), CompletedTiming { frame, passes });
            }
            readback.unmap();
        }
    }

    /// Returns the completed sample with the greatest `(source, frame_index)` observed so far.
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
}

fn elapsed(start: u64, end: u64, period_ns: f64) -> Option<Duration> {
    let ticks = end.checked_sub(start)?;
    Duration::try_from_secs_f64(ticks as f64 * period_ns * 1e-9).ok()
}

#[cfg(test)]
#[path = "../../tests/unit/gpu/timing.rs"]
mod tests;
