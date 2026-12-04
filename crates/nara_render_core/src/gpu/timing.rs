use std::{sync::Arc, time::Duration};

use crate::{RenderFramePacket, RenderFrameSourceGeneration, RenderTarget, graph::PassId};

use super::{GpuContext, GpuEpoch, GpuMap, GpuSubmission, GpuWorkStatus, work::GpuBoundary};

pub(super) const FEATURES: wgpu::Features =
    wgpu::Features::TIMESTAMP_QUERY.union(wgpu::Features::TIMESTAMP_QUERY_INSIDE_ENCODERS);
const SLOT_COUNT: usize = 3;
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
    pub duration: Option<Duration>,
}

/// The profiled prefix of the graph nodes submitted with a frame.
#[derive(Debug, Clone)]
pub struct GpuPassTimings {
    pub frame: GpuFrameTiming,
    pub passes: Arc<[GpuPassTiming]>,
}

/// A bounded ring of timestamp readbacks. A busy device can skip a sample without blocking.
pub struct GpuTimestampProfiler {
    slots: [Slot; SLOT_COUNT],
    sample_period_ns: f64,
    latest: Option<GpuFrameTiming>,
    latest_passes: Option<GpuPassTimings>,
}

struct Slot {
    queries: wgpu::QuerySet,
    resolved: wgpu::Buffer,
    readback: super::GpuMapBuffer,
    frame: Option<(RenderFrameSourceGeneration, u64, GpuMap)>,
    passes: Vec<(RenderTarget, PassId)>,
}

pub(super) struct TimestampRecording {
    index: usize,
    queries: Option<wgpu::QuerySet>,
    passes: Option<Vec<(RenderTarget, PassId)>>,
}

impl TimestampRecording {
    pub(super) fn begin_pass(
        &mut self,
        encoder: &mut wgpu::CommandEncoder,
        target: RenderTarget,
        id: PassId,
    ) -> Option<u32> {
        let passes = self.passes.as_mut()?;
        let queries = self.queries.as_ref()?;
        if passes.len() == MAX_PROFILED_PASSES {
            return None;
        }
        let start = 2 + 2 * passes.len() as u32;
        passes.push((target, id));
        encoder.write_timestamp(queries, start);
        Some(start + 1)
    }

    pub(super) fn end_pass(&self, encoder: &mut wgpu::CommandEncoder, end: u32) {
        if let Some(queries) = &self.queries {
            encoder.write_timestamp(queries, end);
        }
    }
}

impl GpuTimestampProfiler {
    pub fn new(context: &GpuContext) -> Option<Self> {
        let device = context.device();
        let sample_period_ns = f64::from(context.queue().get_timestamp_period());
        if !device.features().contains(FEATURES)
            || !sample_period_ns.is_finite()
            || sample_period_ns <= 0.0
        {
            return None;
        }
        let slots = std::array::from_fn(|_| {
            let buffer = |label, usage| {
                device.create_buffer(&wgpu::BufferDescriptor {
                    label: Some(label),
                    size: QUERY_SIZE * u64::from(QUERY_COUNT),
                    usage,
                    mapped_at_creation: false,
                })
            };
            Slot {
                queries: device.create_query_set(&wgpu::QuerySetDescriptor {
                    label: Some("nara_gpu_frame_time"),
                    ty: wgpu::QueryType::Timestamp,
                    count: QUERY_COUNT,
                }),
                resolved: buffer(
                    "nara_gpu_time_resolved",
                    wgpu::BufferUsages::QUERY_RESOLVE | wgpu::BufferUsages::COPY_SRC,
                ),
                readback: context.create_map_buffer(&wgpu::BufferDescriptor {
                    label: Some("nara_gpu_time_readback"),
                    size: QUERY_SIZE * u64::from(QUERY_COUNT),
                    usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
                    mapped_at_creation: false,
                }),
                frame: None,
                passes: Vec::new(),
            }
        });
        Some(Self {
            slots,
            sample_period_ns,
            latest: None,
            latest_passes: None,
        })
    }

    /// Writes the first timestamp and returns its slot. Call `resolve` before submit or discard
    /// the encoder. Call `submitted` only if the encoder reaches the queue.
    pub fn begin(&self, encoder: &mut wgpu::CommandEncoder) -> Option<usize> {
        let index = self.slots.iter().position(|slot| slot.frame.is_none())?;
        encoder.write_timestamp(&self.slots[index].queries, 0);
        Some(index)
    }

    pub fn resolve(&self, index: usize, encoder: &mut wgpu::CommandEncoder) {
        self.resolve_queries(index, encoder, 2);
    }

    fn resolve_queries(&self, index: usize, encoder: &mut wgpu::CommandEncoder, count: u32) {
        let slot = &self.slots[index];
        encoder.write_timestamp(&slot.queries, 1);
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
            queries: profile_passes.then(|| self.slots[index].queries.clone()),
            passes: profile_passes.then(Vec::new),
        })
    }

    pub(super) fn resolve_recording(
        &self,
        recording: &TimestampRecording,
        encoder: &mut wgpu::CommandEncoder,
    ) {
        let passes = recording.passes.as_ref().map_or(0, Vec::len) as u32;
        self.resolve_queries(recording.index, encoder, 2 + 2 * passes);
    }

    pub(super) fn submit_recording(
        &mut self,
        recording: TimestampRecording,
        packet: &RenderFramePacket,
        context: &GpuContext,
        owner: &GpuBoundary<'_>,
        ticket: &GpuSubmission,
    ) {
        let slot = &mut self.slots[recording.index];
        if let Ok(map) =
            context.map_buffer_owned(owner, ticket, &slot.readback, wgpu::MapMode::Read)
        {
            slot.passes = recording.passes.unwrap_or_default();
            slot.frame = Some((packet.source_generation(), packet.frame_index(), map));
        }
    }

    pub fn collect(&mut self, epoch: GpuEpoch) {
        for slot in &mut self.slots {
            let Some((_, _, map)) = &slot.frame else {
                continue;
            };
            match map.status(epoch) {
                GpuWorkStatus::Pending => continue,
                GpuWorkStatus::Complete => {}
                GpuWorkStatus::Failed | GpuWorkStatus::Cancelled => {
                    slot.frame = None;
                    slot.passes.clear();
                    continue;
                }
            }
            let Some((source, frame_index, map)) = slot.frame.take() else {
                continue;
            };
            if map.status(epoch) != GpuWorkStatus::Complete {
                slot.passes.clear();
                continue;
            }
            if let Ok(data) = slot.readback.buffer().slice(..).get_mapped_range()
                && let Some(duration) = elapsed(&data, 0, self.sample_period_ns)
                && map.status(epoch) == GpuWorkStatus::Complete
            {
                let frame = GpuFrameTiming {
                    source,
                    frame_index,
                    duration,
                };
                if publish_timing(&mut self.latest, frame) {
                    self.latest_passes = (!slot.passes.is_empty()).then(|| GpuPassTimings {
                        frame,
                        passes: slot
                            .passes
                            .iter()
                            .enumerate()
                            .map(|(index, &(target, id))| GpuPassTiming {
                                target,
                                id,
                                duration: elapsed(&data, 1 + index, self.sample_period_ns),
                            })
                            .collect(),
                    });
                }
            }
            slot.readback.buffer().unmap();
            slot.passes.clear();
        }
    }

    /// Returns the completed sample with the greatest `(source, frame_index)` observed so far.
    #[must_use]
    pub const fn latest(&self) -> Option<GpuFrameTiming> {
        self.latest
    }

    /// Returns the compiled pass timings for the latest completed sample, when requested.
    pub const fn latest_passes(&self) -> Option<&GpuPassTimings> {
        self.latest_passes.as_ref()
    }
}

fn elapsed(bytes: &[u8], pair: usize, period_ns: f64) -> Option<Duration> {
    let offset = pair * 16;
    let start = u64::from_ne_bytes(bytes.get(offset..offset + 8)?.try_into().ok()?);
    let end = u64::from_ne_bytes(bytes.get(offset + 8..offset + 16)?.try_into().ok()?);
    let ticks = end.checked_sub(start)?;
    Duration::try_from_secs_f64(ticks as f64 * period_ns * 1e-9).ok()
}

fn publish_timing(latest: &mut Option<GpuFrameTiming>, sample: GpuFrameTiming) -> bool {
    let replace = latest.is_none_or(|current| {
        (current.source, current.frame_index) < (sample.source, sample.frame_index)
    });
    if replace {
        *latest = Some(sample);
    }
    replace
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn late_and_duplicate_gpu_timings_do_not_replace_newer_samples() {
        let old_source = RenderFrameSourceGeneration::try_acquire().unwrap();
        let new_source = RenderFrameSourceGeneration::try_acquire().unwrap();
        let mut latest = None;
        let mut publish = |source, frame_index, nanos| {
            publish_timing(
                &mut latest,
                GpuFrameTiming {
                    source,
                    frame_index,
                    duration: Duration::from_nanos(nanos),
                },
            );
            latest.unwrap()
        };

        let first = publish(old_source, 12, 10);
        assert_eq!(publish(old_source, 11, 20), first);
        assert_eq!(publish(old_source, 12, 30), first);
        assert_eq!(publish(old_source, 13, 40).frame_index, 13);

        let restarted = publish(new_source, 1, 50);
        assert_eq!((restarted.source, restarted.frame_index), (new_source, 1));
        assert_eq!(publish(old_source, u64::MAX, 60), restarted);
    }
}
