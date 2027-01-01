use super::{MeshletBounds, MeshletTable, MeshletView, Status};
use nara_core::Affine3A;
use std::collections::BTreeSet;

/// Classifies a controlled camera trajectory used to gate HLOD and cluster-culling investments.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum CameraPathKind {
    /// Sightlines are heavily occluded by architecture, terrain, or foreground geometry.
    Occluded,
    /// Long-range panoramic view exposing many distant rigid meshes simultaneously.
    OpenVista,
}

/// One controlled baseline-vs-candidate measurement recorded along a camera trajectory.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct CullingComparisonSample {
    pub cpu_draw_submissions: u32,
    pub gpu_culled_draws: u32,
    pub submitted_triangles: u64,
    pub culled_triangles: u64,
    pub shadow_draw_submissions: u32,
    pub visibility_error_pixels: u32,
    pub vram_bytes: u64,
    pub baseline_ms: f32,
    pub candidate_ms: f32,
}

impl CullingComparisonSample {
    /// Positive values indicate the candidate path ran faster than the baseline.
    #[must_use]
    pub fn net_frame_gain_ms(self) -> f32 {
        self.baseline_ms - self.candidate_ms
    }

    /// Relative frame-time improvement (`(baseline - candidate) / baseline`).
    #[must_use]
    pub fn relative_frame_gain(self) -> f32 {
        if self.has_valid_timings() {
            (self.baseline_ms - self.candidate_ms) / self.baseline_ms
        } else {
            0.0
        }
    }

    #[must_use]
    pub const fn total_triangles(self) -> u64 {
        self.submitted_triangles
            .saturating_add(self.culled_triangles)
    }

    /// Fraction (`0.0..=1.0`) of rigid triangles culled before submission.
    #[must_use]
    pub fn culled_triangle_share(self) -> f32 {
        let total = self.total_triangles();
        if total == 0 {
            0.0
        } else {
            (self.culled_triangles as f64 / total as f64) as f32
        }
    }

    #[must_use]
    pub fn has_valid_timings(self) -> bool {
        self.baseline_ms.is_finite()
            && self.candidate_ms.is_finite()
            && self.baseline_ms > 0.0
            && self.candidate_ms >= 0.0
    }
}

/// Inputs for measuring one camera-path frame over multi-cluster rigid meshlet instances.
#[derive(Clone, Copy)]
pub struct MeshletFrameInput<'a> {
    pub view: MeshletView,
    pub instances: &'a [(&'a MeshletTable, Affine3A)],
    pub shadow_draw_submissions: u32,
    pub visibility_error_pixels: u32,
    pub baseline_ms: f32,
    pub candidate_ms: f32,
}

/// Evaluates rigid meshlet instances against a camera view and returns a telemetry sample.
///
/// Unique meshlet tables (keyed by their shared allocation pointer) are charged once for VRAM.
#[must_use]
pub fn measure_meshlet_frame(input: MeshletFrameInput<'_>) -> CullingComparisonSample {
    let mut cpu_draw_submissions = 0_u32;
    let mut gpu_culled_draws = 0_u32;
    let mut submitted_triangles = 0_u64;
    let mut culled_triangles = 0_u64;
    let mut vram_bytes = 0_u64;
    let mut counted_tables = BTreeSet::new();

    for &(table, world) in input.instances {
        let table_key = (
            table.meshlets.as_ptr().addr(),
            table.indices.as_ptr().addr(),
        );
        if counted_tables.insert(table_key) {
            let bounds_bytes = (table.meshlets.len() * size_of::<MeshletBounds>()) as u64;
            let index_bytes = (table.indices.len() * size_of::<u32>()) as u64;
            vram_bytes = vram_bytes
                .saturating_add(bounds_bytes)
                .saturating_add(index_bytes);
        }

        let mut visible_meshlets = 0_usize;
        for (bounds, status) in table
            .meshlets
            .iter()
            .zip(input.view.classify(table, world, true))
        {
            let triangles = u64::from(bounds.index_count / 3);
            match status {
                Status::Visible => {
                    visible_meshlets += 1;
                    submitted_triangles = submitted_triangles.saturating_add(triangles);
                }
                Status::Outside | Status::Back | Status::Small => {
                    culled_triangles = culled_triangles.saturating_add(triangles);
                }
            }
        }
        if visible_meshlets > 0 {
            cpu_draw_submissions = cpu_draw_submissions.saturating_add(1);
        } else {
            gpu_culled_draws = gpu_culled_draws.saturating_add(1);
        }
    }

    CullingComparisonSample {
        cpu_draw_submissions,
        gpu_culled_draws,
        submitted_triangles,
        culled_triangles,
        shadow_draw_submissions: input.shadow_draw_submissions,
        visibility_error_pixels: input.visibility_error_pixels,
        vram_bytes,
        baseline_ms: input.baseline_ms,
        candidate_ms: input.candidate_ms,
    }
}

/// Repeatable side-by-side telemetry collected along one named camera trajectory.
#[derive(Clone, Debug, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct CameraPathTelemetry {
    pub label: String,
    pub kind: CameraPathKind,
    pub samples: Vec<CullingComparisonSample>,
}

impl CameraPathTelemetry {
    #[must_use]
    pub fn new(label: impl Into<String>, kind: CameraPathKind) -> Self {
        Self {
            label: label.into(),
            kind,
            samples: Vec::new(),
        }
    }

    pub fn record_sample(&mut self, sample: CullingComparisonSample) {
        self.samples.push(sample);
    }

    pub fn record_meshlet_frame(
        &mut self,
        input: MeshletFrameInput<'_>,
    ) -> CullingComparisonSample {
        let sample = measure_meshlet_frame(input);
        self.samples.push(sample);
        sample
    }

    #[must_use]
    pub fn all_samples_valid(&self) -> bool {
        !self.samples.is_empty() && self.samples.iter().all(|s| s.has_valid_timings())
    }

    #[must_use]
    pub fn mean_cpu_draw_submissions(&self) -> f32 {
        if self.samples.is_empty() {
            return 0.0;
        }
        let sum: u64 = self
            .samples
            .iter()
            .map(|s| u64::from(s.cpu_draw_submissions))
            .sum();
        (sum as f64 / self.samples.len() as f64) as f32
    }

    #[must_use]
    pub fn max_cpu_draw_submissions(&self) -> u32 {
        self.samples
            .iter()
            .map(|s| s.cpu_draw_submissions)
            .max()
            .unwrap_or(0)
    }

    #[must_use]
    pub fn mean_shadow_draw_submissions(&self) -> f32 {
        if self.samples.is_empty() {
            return 0.0;
        }
        let sum: u64 = self
            .samples
            .iter()
            .map(|s| u64::from(s.shadow_draw_submissions))
            .sum();
        (sum as f64 / self.samples.len() as f64) as f32
    }

    #[must_use]
    pub fn max_visibility_error_pixels(&self) -> u32 {
        self.samples
            .iter()
            .map(|s| s.visibility_error_pixels)
            .max()
            .unwrap_or(0)
    }

    #[must_use]
    pub fn peak_vram_bytes(&self) -> u64 {
        self.samples.iter().map(|s| s.vram_bytes).max().unwrap_or(0)
    }

    /// Aggregate culled triangle ratio across all samples recorded on this path.
    #[must_use]
    pub fn mean_culled_triangle_share(&self) -> f32 {
        let culled: u64 = self.samples.iter().map(|s| s.culled_triangles).sum();
        let total: u64 = self.samples.iter().map(|s| s.total_triangles()).sum();
        if total == 0 {
            0.0
        } else {
            (culled as f64 / total as f64) as f32
        }
    }

    #[must_use]
    pub fn min_net_frame_gain_ms(&self) -> f32 {
        self.samples
            .iter()
            .map(|s| crate::sanitize::finite_or(s.net_frame_gain_ms(), 0.0))
            .reduce(f32::min)
            .unwrap_or(0.0)
    }

    #[must_use]
    pub fn mean_net_frame_gain_ms(&self) -> f32 {
        if self.samples.is_empty() {
            return 0.0;
        }
        let sum: f64 = self
            .samples
            .iter()
            .map(|s| f64::from(s.net_frame_gain_ms()))
            .sum();
        (sum / self.samples.len() as f64) as f32
    }
}
