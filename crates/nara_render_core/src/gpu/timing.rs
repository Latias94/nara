use std::{sync::mpsc, time::Duration};

use crate::{RenderFramePacket, RenderFrameSourceGeneration};

use super::GpuContext;

pub(super) const FEATURES: wgpu::Features =
    wgpu::Features::TIMESTAMP_QUERY.union(wgpu::Features::TIMESTAMP_QUERY_INSIDE_ENCODERS);
const SLOT_COUNT: usize = 3;
const QUERY_BYTES: u64 = 2 * std::mem::size_of::<u64>() as u64;

/// GPU execution time between the endpoints of a render submission. Presentation is outside
/// this interval. The result arrives asynchronously and carries its original frame identity.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GpuFrameTiming {
    pub source: RenderFrameSourceGeneration,
    pub frame_index: u64,
    pub duration: Duration,
}

/// A bounded ring of timestamp readbacks. A busy device can skip a sample without blocking.
pub struct GpuTimestampProfiler {
    slots: [Slot; SLOT_COUNT],
    returned: mpsc::Receiver<(usize, bool)>,
    sender: mpsc::Sender<(usize, bool)>,
    sample_period_ns: f64,
    latest: Option<GpuFrameTiming>,
}

struct Slot {
    queries: wgpu::QuerySet,
    resolved: wgpu::Buffer,
    readback: wgpu::Buffer,
    frame: Option<(RenderFrameSourceGeneration, u64)>,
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
        let (sender, returned) = mpsc::channel();
        let slots = std::array::from_fn(|_| {
            let buffer = |label, usage| {
                device.create_buffer(&wgpu::BufferDescriptor {
                    label: Some(label),
                    size: QUERY_BYTES,
                    usage,
                    mapped_at_creation: false,
                })
            };
            Slot {
                queries: device.create_query_set(&wgpu::QuerySetDescriptor {
                    label: Some("nara_gpu_frame_time"),
                    ty: wgpu::QueryType::Timestamp,
                    count: 2,
                }),
                resolved: buffer(
                    "nara_gpu_time_resolved",
                    wgpu::BufferUsages::QUERY_RESOLVE | wgpu::BufferUsages::COPY_SRC,
                ),
                readback: buffer(
                    "nara_gpu_time_readback",
                    wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
                ),
                frame: None,
            }
        });
        Some(Self {
            slots,
            returned,
            sender,
            sample_period_ns,
            latest: None,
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
        let slot = &self.slots[index];
        encoder.write_timestamp(&slot.queries, 1);
        encoder.resolve_query_set(&slot.queries, 0..2, &slot.resolved, 0);
        encoder.copy_buffer_to_buffer(&slot.resolved, 0, &slot.readback, 0, QUERY_BYTES);
    }

    pub fn submitted(&mut self, index: usize, packet: &RenderFramePacket) {
        let slot = &mut self.slots[index];
        slot.frame = Some((packet.source_generation(), packet.frame_index()));
        let sender = self.sender.clone();
        slot.readback
            .slice(..)
            .map_async(wgpu::MapMode::Read, move |result| {
                let _ = sender.send((index, result.is_ok()));
            });
    }

    pub fn collect(&mut self) {
        for (index, mapped) in self.returned.try_iter() {
            let slot = &mut self.slots[index];
            let frame = slot.frame.take();
            if !mapped {
                continue;
            }
            let elapsed = slot
                .readback
                .slice(..)
                .get_mapped_range()
                .ok()
                .and_then(|data| {
                    let start = u64::from_ne_bytes(data.get(..8)?.try_into().ok()?);
                    let end = u64::from_ne_bytes(data.get(8..16)?.try_into().ok()?);
                    let ticks = end.checked_sub(start)?;
                    Duration::try_from_secs_f64(ticks as f64 * self.sample_period_ns * 1e-9).ok()
                });
            slot.readback.unmap();
            if let (Some((source, frame_index)), Some(duration)) = (frame, elapsed) {
                publish_timing(
                    &mut self.latest,
                    GpuFrameTiming {
                        source,
                        frame_index,
                        duration,
                    },
                );
            }
        }
    }

    /// Returns the completed sample with the greatest `(source, frame_index)` observed so far.
    #[must_use]
    pub const fn latest(&self) -> Option<GpuFrameTiming> {
        self.latest
    }
}

fn publish_timing(latest: &mut Option<GpuFrameTiming>, sample: GpuFrameTiming) {
    if latest.is_none_or(|current| {
        (current.source, current.frame_index) < (sample.source, sample.frame_index)
    }) {
        *latest = Some(sample);
    }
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
