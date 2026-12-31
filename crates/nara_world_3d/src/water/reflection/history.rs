use super::*;
#[derive(Clone)]
pub(in crate::water) struct CachedReflectionOutput {
    consumer: RenderViewId,
    pub(in crate::water) device: wgpu::Device,
    pub(in crate::water) output: WgpuImageOutput,
    pub(in crate::water) extent: Extent2d,
    pub(in crate::water) exposure: f32,
}

impl CachedReflectionOutput {
    pub(in crate::water) fn new(
        consumer: RenderViewId,
        device: wgpu::Device,
        output: WgpuImageOutput,
        exposure: f32,
    ) -> Self {
        let extent = output.extent();
        Self {
            consumer,
            device,
            output,
            extent,
            exposure: if exposure.is_normal() && exposure > 0.0 {
                exposure
            } else {
                1.0
            },
        }
    }
}

#[derive(Clone)]
enum ReflectionHistoryEntry {
    Gpu(CachedReflectionOutput),
    #[cfg(test)]
    MockLive {
        consumer: RenderViewId,
        extent: Extent2d,
    },
}

#[derive(Default)]
pub(in crate::water) struct ReflectionHistoryCache {
    entries: HashMap<Handle<RenderImage2d>, ReflectionHistoryEntry>,
}

impl ReflectionHistoryCache {
    pub(in crate::water) fn store_gpu(
        cache: &Mutex<Self>,
        image: Handle<RenderImage2d>,
        cached: CachedReflectionOutput,
    ) {
        let valid = cached.output.extent() == cached.extent
            && cached
                .output
                .native_texture()
                .is_some_and(|t| t.format() == WgpuImageOutput::HDR_FORMAT);
        let old = if valid {
            crate::gpu::cache_lock(cache)
                .entries
                .insert(image, ReflectionHistoryEntry::Gpu(cached))
        } else {
            crate::gpu::cache_lock(cache).entries.remove(&image)
        };
        drop(old);
    }
    pub(super) fn remove(cache: &Mutex<Self>, image: Handle<RenderImage2d>) {
        let old = crate::gpu::cache_lock(cache).entries.remove(&image);
        drop(old);
    }
    #[cfg(test)]
    pub(in crate::water) fn insert_mock_live(
        &mut self,
        image: Handle<RenderImage2d>,
        extent: Extent2d,
        consumer: RenderViewId,
    ) {
        self.entries
            .insert(image, ReflectionHistoryEntry::MockLive { extent, consumer });
    }
}
impl ReflectionHistoryEntry {
    fn live_reflection(
        self,
        expected_extent: Extent2d,
        consumer: RenderViewId,
    ) -> Option<PlanarReflection> {
        match self {
            ReflectionHistoryEntry::Gpu(entry)
                if entry.consumer == consumer
                    && entry.extent == expected_extent
                    && entry.output.extent() == expected_extent
                    && reflection_is_live(&entry.output)
                    && entry
                        .output
                        .native_texture()
                        .is_some_and(|texture| texture.format() == WgpuImageOutput::HDR_FORMAT) =>
            {
                Some(PlanarReflection::Cached(entry))
            }
            #[cfg(test)]
            ReflectionHistoryEntry::MockLive {
                extent,
                consumer: owner,
            } if owner == consumer && extent == expected_extent => {
                Some(PlanarReflection::MockReused(consumer))
            }
            _ => None,
        }
    }
}

#[derive(Clone)]
pub(in crate::water) enum PlanarReflection {
    Frame {
        consumer: RenderViewId,
        generation: RenderFrameSourceGeneration,
        frame_index: u64,
        exposure: f32,
    },
    Extracted {
        consumer: RenderViewId,
        exposure: f32,
        cache_history: bool,
    },
    Published {
        device: wgpu::Device,
        output: WgpuImageOutput,
        exposure: f32,
    },
    #[cfg(test)]
    MockReused(RenderViewId),
    Cached(CachedReflectionOutput),
}

impl PlanarReflection {
    pub(in crate::water) fn allows_view(&self, view: RenderViewId) -> bool {
        match self {
            Self::Frame { consumer, .. } | Self::Extracted { consumer, .. } => *consumer == view,
            Self::Cached(entry) => entry.consumer == view,
            Self::Published { .. } => true,
            #[cfg(test)]
            Self::MockReused(consumer) => *consumer == view,
        }
    }

    pub(in crate::water) fn sample<'a>(
        &'a self,
        packet: &'a RenderFramePacket,
        image: Handle<RenderImage2d>,
        view: RenderViewId,
        gpu: &wgpu::Device,
    ) -> Option<(&'a WgpuImageOutput, f32)> {
        if !self.allows_view(view) {
            return None;
        }
        match self {
            Self::Cached(entry) if &entry.device == gpu && reflection_is_live(&entry.output) => {
                Some((&entry.output, entry.exposure))
            }
            Self::Frame {
                consumer: _,
                generation,
                frame_index,
                exposure,
            } if (*generation, *frame_index)
                == (packet.source_generation(), packet.frame_index()) =>
            {
                Some((packet.frame_image_output(image)?, *exposure))
            }
            Self::Extracted { exposure, .. } => {
                Some((packet.frame_image_output(image)?, *exposure))
            }
            Self::Published {
                device,
                output,
                exposure,
            } if device == gpu && reflection_is_live(output) => Some((output, *exposure)),
            _ => None,
        }
    }

    pub(in crate::water) fn caches_history(&self) -> bool {
        matches!(
            self,
            Self::Extracted {
                cache_history: true,
                ..
            }
        )
    }

    pub(in crate::water) fn retains_published_output(&self) -> bool {
        matches!(self, Self::Published { .. } | Self::Cached(_))
    }
}

/// Planar reflection inputs registered by a rig or supplied explicitly by the game.
/// Water uses its environment and local reflection probes when an input is unavailable.
#[derive(Default, Resource)]
pub struct WaterPlanarReflections(
    pub(in crate::water) HashMap<Handle<RenderImage2d>, PlanarReflection>,
    pub(in crate::water) Arc<Mutex<ReflectionHistoryCache>>,
);

impl WaterPlanarReflections {
    pub(in crate::water) fn history_handle(&self) -> Arc<Mutex<ReflectionHistoryCache>> {
        Arc::clone(&self.1)
    }

    pub(super) fn live_history(
        &self,
        image: Handle<RenderImage2d>,
        expected_extent: Extent2d,
        consumer: RenderViewId,
    ) -> Option<PlanarReflection> {
        let entry = crate::gpu::cache_lock(&self.1)
            .entries
            .get(&image)
            .cloned()?;
        entry.live_reflection(expected_extent, consumer)
    }

    pub fn publish(
        &mut self,
        image: Handle<RenderImage2d>,
        output: WgpuImageOutput,
        gpu: &GpuContext,
    ) -> Result<(), WgpuRenderError> {
        self.publish_with_exposure(image, output, gpu, 1.0)
    }

    /// Publishes an image and the producer's linear brightness multiplier (`2^EV`). Use an
    /// image target with post-processing disabled to preserve exposure-scaled scene radiance.
    /// Invalid multipliers fall back to unit exposure.
    pub fn publish_with_exposure(
        &mut self,
        image: Handle<RenderImage2d>,
        output: WgpuImageOutput,
        gpu: &GpuContext,
        producer_exposure: f32,
    ) -> Result<(), WgpuRenderError> {
        ReflectionHistoryCache::remove(&self.1, image);
        if output
            .producer()
            .is_none_or(|producer| producer.ticket().epoch != gpu.epoch())
            || !reflection_is_live(&output)
        {
            self.0.remove(&image);
            return Err(WgpuRenderError::StaleSubmission);
        }
        self.0.insert(
            image,
            PlanarReflection::Published {
                device: gpu.device().clone(),
                output,
                exposure: if producer_exposure.is_normal() && producer_exposure > 0.0 {
                    producer_exposure
                } else {
                    1.0
                },
            },
        );
        Ok(())
    }

    pub fn remove(&mut self, image: Handle<RenderImage2d>) -> Option<WgpuImageOutput> {
        ReflectionHistoryCache::remove(&self.1, image);
        match self.0.remove(&image)? {
            PlanarReflection::Published { output, .. } => Some(output),
            PlanarReflection::Cached(entry) => Some(entry.output),
            PlanarReflection::Frame { .. } | PlanarReflection::Extracted { .. } => None,
            #[cfg(test)]
            PlanarReflection::MockReused(_) => None,
        }
    }
}

fn reflection_is_live(output: &WgpuImageOutput) -> bool {
    output.native_view().is_some()
        && output.producer().is_some_and(|producer| {
            matches!(
                producer.status(),
                GpuWorkStatus::Pending | GpuWorkStatus::Complete
            )
        })
}
