use std::{fmt, time::Duration};

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct OffscreenDurationSummary {
    pub samples: usize,
    pub min: Duration,
    pub mean_ms: f64,
    pub median: Duration,
    pub p95: Duration,
    pub p99: Duration,
    pub max: Duration,
}

impl OffscreenDurationSummary {
    /// Uses the middle sample(s) for the median and nearest rank for p95 and p99.
    pub fn from_samples(samples: &[Duration]) -> Option<Self> {
        let mut sorted = samples.to_vec();
        sorted.sort_unstable();
        let count = sorted.len();
        let min = *sorted.first()?;
        let left = sorted[(count - 1) / 2];
        let right = sorted[count / 2];
        Some(Self {
            samples: count,
            min,
            mean_ms: sorted
                .iter()
                .map(|sample| sample.as_secs_f64() * 1e3)
                .sum::<f64>()
                / count as f64,
            median: left + (right - left) / 2,
            p95: sorted[count - count / 20 - 1],
            p99: sorted[count - count / 100 - 1],
            max: sorted[count - 1],
        })
    }
}

impl fmt::Display for OffscreenDurationSummary {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let ms = |duration: Duration| duration.as_secs_f64() * 1e3;
        write!(
            f,
            "min={:.3} ms, mean={:.3} ms, p50={:.3} ms, p95={:.3} ms, p99={:.3} ms, max={:.3} ms (n={})",
            ms(self.min),
            self.mean_ms,
            ms(self.median),
            ms(self.p95),
            ms(self.p99),
            ms(self.max),
            self.samples
        )
    }
}

/// Direct WGPU work recorded through Nara's frame, cache, and descriptor helpers.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct WgpuNativeWorkStats {
    /// Descriptor bytes allocated through the metered pass APIs, including growth.
    pub pass_allocation_bytes: u64,
    pub created_buffer_calls: u64,
    pub created_texture_calls: u64,
    pub created_geometry_bind_group_calls: u64,
    pub created_post_process_bind_group_calls: u64,
    pub created_other_bind_group_calls: u64,
    pub created_pipeline_calls: u64,
    pub issued_buffer_write_calls: u64,
    pub issued_texture_write_calls: u64,
    /// Bytes supplied to tracked CPU uploads, including draw data and source row padding.
    pub total_uploaded_bytes: u64,
    /// Immutable morph headers and deltas sent to newly resident GPU buffers.
    pub static_morph_uploaded_bytes: u64,
    pub draw_data_uploaded_bytes: u64,
    pub dirty_draw_slots: usize,
}

impl WgpuNativeWorkStats {
    pub const fn total_bind_group_calls(&self) -> u64 {
        self.created_geometry_bind_group_calls
            .saturating_add(self.created_post_process_bind_group_calls)
            .saturating_add(self.created_other_bind_group_calls)
    }

    pub fn record_upload(&mut self, bytes: usize) {
        self.total_uploaded_bytes = self.total_uploaded_bytes.saturating_add(bytes as u64);
    }
}
