use super::{CameraPathKind, CameraPathTelemetry, CullingComparisonSample};
use std::fmt;

/// Structured reason explaining why a rendering optimization launch gate deferred promotion.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum LaunchGateReason {
    MissingRequiredPathKind {
        expected: CameraPathKind,
    },
    InsufficientSamples {
        required: usize,
        observed: usize,
    },
    InvalidTimingMeasurement,
    VisibilityRegression {
        max_allowed_pixels: u32,
        observed_pixels: u32,
    },
    VramBudgetExceeded {
        max_bytes: u64,
        observed_bytes: u64,
    },
    DrawCountBelowThreshold {
        min_draws: u32,
        observed_draws: u32,
    },
    ShadowDrawCountBelowThreshold {
        min_shadow_draws: u32,
        observed_shadow_draws: u32,
    },
    CulledTriangleShareBelowThreshold {
        min_percent: u32,
        observed_percent: u32,
    },
    InsufficientNetFrameGain {
        min_gain_us: u32,
        observed_gain_us: i32,
    },
    RepeatableGainNotDemonstrated {
        required_samples: usize,
        passing_samples: usize,
    },
    OpenVistaRegression {
        max_regression_us: u32,
        observed_regression_us: u32,
    },
}

impl fmt::Display for LaunchGateReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match *self {
            Self::MissingRequiredPathKind { expected } => {
                write!(
                    f,
                    "missing required {expected:?} camera trajectory telemetry"
                )
            }
            Self::InsufficientSamples { required, observed } => {
                write!(f, "need at least {required} samples, observed {observed}")
            }
            Self::InvalidTimingMeasurement => {
                write!(f, "encountered non-finite or non-positive timing metric")
            }
            Self::VisibilityRegression {
                max_allowed_pixels,
                observed_pixels,
            } => write!(
                f,
                "visibility error {observed_pixels} px exceeds ceiling {max_allowed_pixels} px"
            ),
            Self::VramBudgetExceeded {
                max_bytes,
                observed_bytes,
            } => write!(
                f,
                "VRAM footprint {observed_bytes} B exceeds ceiling {max_bytes} B"
            ),
            Self::DrawCountBelowThreshold {
                min_draws,
                observed_draws,
            } => write!(
                f,
                "CPU draw count {observed_draws} is below threshold {min_draws}"
            ),
            Self::ShadowDrawCountBelowThreshold {
                min_shadow_draws,
                observed_shadow_draws,
            } => write!(
                f,
                "shadow draw count {observed_shadow_draws} is below threshold {min_shadow_draws}"
            ),
            Self::CulledTriangleShareBelowThreshold {
                min_percent,
                observed_percent,
            } => write!(
                f,
                "culled triangle share {observed_percent}% is below threshold {min_percent}%"
            ),
            Self::InsufficientNetFrameGain {
                min_gain_us,
                observed_gain_us,
            } => write!(
                f,
                "mean net frame gain {observed_gain_us} us is below threshold {min_gain_us} us"
            ),
            Self::RepeatableGainNotDemonstrated {
                required_samples,
                passing_samples,
            } => write!(
                f,
                "repeatable frame gain held on {passing_samples}/{required_samples} samples"
            ),
            Self::OpenVistaRegression {
                max_regression_us,
                observed_regression_us,
            } => write!(
                f,
                "open-vista regression {observed_regression_us} us > ceiling {max_regression_us} us"
            ),
        }
    }
}

/// Deterministic go/no-go decision returned by launch-criteria gates.
#[derive(Clone, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum LaunchGateDecision {
    Ready,
    Defer { reasons: Vec<LaunchGateReason> },
}

impl LaunchGateDecision {
    #[must_use]
    pub const fn is_ready(&self) -> bool {
        matches!(self, Self::Ready)
    }

    #[must_use]
    pub fn reasons(&self) -> &[LaunchGateReason] {
        match self {
            Self::Ready => &[],
            Self::Defer { reasons } => reasons,
        }
    }
}

/// Evidence thresholds required before investing in regional HLOD baking/submission.
#[derive(Clone, Copy, Debug, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct HlodLaunchCriteria {
    pub min_samples: usize,
    pub min_open_vista_draws: u32,
    pub min_shadow_draws: u32,
    pub min_net_gain_ms: f32,
    pub max_visibility_error_pixels: u32,
    pub max_vram_bytes: u64,
}

impl Default for HlodLaunchCriteria {
    fn default() -> Self {
        Self {
            min_samples: 3,
            min_open_vista_draws: 1_500,
            min_shadow_draws: 500,
            min_net_gain_ms: 0.5,
            max_visibility_error_pixels: 0,
            max_vram_bytes: 128 * 1024 * 1024,
        }
    }
}

/// Evidence thresholds required before enabling GPU/meshlet cluster-granularity submission.
#[derive(Clone, Copy, Debug, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct ClusterCullLaunchCriteria {
    pub min_samples: usize,
    pub min_culled_triangle_share: f32,
    pub min_net_gain_ms: f32,
    pub max_open_vista_regression_ms: f32,
    pub max_visibility_error_pixels: u32,
    pub max_vram_bytes: u64,
}

impl Default for ClusterCullLaunchCriteria {
    fn default() -> Self {
        Self {
            min_samples: 3,
            min_culled_triangle_share: 0.35,
            min_net_gain_ms: 0.5,
            max_open_vista_regression_ms: 0.25,
            max_visibility_error_pixels: 0,
            max_vram_bytes: 256 * 1024 * 1024,
        }
    }
}

fn ms_to_us_u32(ms: f32) -> u32 {
    (f64::from(ms) * 1_000.0)
        .round()
        .clamp(0.0, f64::from(u32::MAX)) as u32
}

fn ms_to_us_i32(ms: f32) -> i32 {
    (f64::from(ms) * 1_000.0)
        .round()
        .clamp(f64::from(i32::MIN), f64::from(i32::MAX)) as i32
}

fn share_to_percent_u32(share: f32) -> u32 {
    (f64::from(share).clamp(0.0, 1.0) * 100.0).round() as u32
}

fn check_global_safety_invariants(
    trajectories: &[CameraPathTelemetry],
    max_visibility_error_pixels: u32,
    max_vram_bytes: u64,
    reasons: &mut Vec<LaunchGateReason>,
) {
    let observed_pixels = trajectories
        .iter()
        .map(CameraPathTelemetry::max_visibility_error_pixels)
        .max()
        .unwrap_or(0);
    if observed_pixels > max_visibility_error_pixels {
        reasons.push(LaunchGateReason::VisibilityRegression {
            max_allowed_pixels: max_visibility_error_pixels,
            observed_pixels,
        });
    }
    let observed_bytes = trajectories
        .iter()
        .map(CameraPathTelemetry::peak_vram_bytes)
        .max()
        .unwrap_or(0);
    if observed_bytes > max_vram_bytes {
        reasons.push(LaunchGateReason::VramBudgetExceeded {
            max_bytes: max_vram_bytes,
            observed_bytes,
        });
    }
}

/// Evaluates whether open-vista draw pressure and repeatable gains justify regional HLOD.
#[must_use]
pub fn evaluate_hlod_launch_gate(
    trajectories: &[CameraPathTelemetry],
    criteria: &HlodLaunchCriteria,
) -> LaunchGateDecision {
    let mut reasons = Vec::new();
    let criteria_valid = criteria.min_net_gain_ms.is_finite() && criteria.min_net_gain_ms >= 0.0;
    if !criteria_valid {
        reasons.push(LaunchGateReason::InvalidTimingMeasurement);
    }

    check_global_safety_invariants(
        trajectories,
        criteria.max_visibility_error_pixels,
        criteria.max_vram_bytes,
        &mut reasons,
    );

    let open_paths: Vec<&CameraPathTelemetry> = trajectories
        .iter()
        .filter(|path| path.kind == CameraPathKind::OpenVista)
        .collect();
    if open_paths.is_empty() {
        reasons.push(LaunchGateReason::MissingRequiredPathKind {
            expected: CameraPathKind::OpenVista,
        });
        return LaunchGateDecision::Defer { reasons };
    }

    let samples: Vec<CullingComparisonSample> = open_paths
        .iter()
        .flat_map(|path| path.samples.iter().copied())
        .collect();
    let required = criteria.min_samples.max(1);
    if samples.len() < required {
        reasons.push(LaunchGateReason::InsufficientSamples {
            required,
            observed: samples.len(),
        });
    }
    if samples.is_empty() {
        return LaunchGateDecision::Defer { reasons };
    }

    let timings_valid = samples.iter().all(|s| s.has_valid_timings());
    if !timings_valid && criteria_valid {
        reasons.push(LaunchGateReason::InvalidTimingMeasurement);
    }

    let observed_draws = (samples
        .iter()
        .map(|s| u64::from(s.cpu_draw_submissions))
        .sum::<u64>() as f64
        / samples.len() as f64)
        .round() as u32;
    if observed_draws < criteria.min_open_vista_draws {
        reasons.push(LaunchGateReason::DrawCountBelowThreshold {
            min_draws: criteria.min_open_vista_draws,
            observed_draws,
        });
    }

    let observed_shadow_draws = (samples
        .iter()
        .map(|s| u64::from(s.shadow_draw_submissions))
        .sum::<u64>() as f64
        / samples.len() as f64)
        .round() as u32;
    if observed_shadow_draws < criteria.min_shadow_draws {
        reasons.push(LaunchGateReason::ShadowDrawCountBelowThreshold {
            min_shadow_draws: criteria.min_shadow_draws,
            observed_shadow_draws,
        });
    }

    if criteria_valid && timings_valid {
        let mean_gain = (samples
            .iter()
            .map(|s| f64::from(s.net_frame_gain_ms()))
            .sum::<f64>()
            / samples.len() as f64) as f32;
        if mean_gain < criteria.min_net_gain_ms {
            reasons.push(LaunchGateReason::InsufficientNetFrameGain {
                min_gain_us: ms_to_us_u32(criteria.min_net_gain_ms),
                observed_gain_us: ms_to_us_i32(mean_gain),
            });
        }
        let passing_samples = samples
            .iter()
            .filter(|s| s.net_frame_gain_ms() >= criteria.min_net_gain_ms)
            .count();
        if passing_samples < samples.len() {
            reasons.push(LaunchGateReason::RepeatableGainNotDemonstrated {
                required_samples: samples.len(),
                passing_samples,
            });
        }
    }

    if reasons.is_empty() {
        LaunchGateDecision::Ready
    } else {
        LaunchGateDecision::Defer { reasons }
    }
}

/// Evaluates whether occluded rigid-mesh triangle culling and gains justify cluster submission.
#[must_use]
pub fn evaluate_cluster_cull_launch_gate(
    trajectories: &[CameraPathTelemetry],
    criteria: &ClusterCullLaunchCriteria,
) -> LaunchGateDecision {
    let mut reasons = Vec::new();
    let criteria_valid = criteria.min_net_gain_ms.is_finite()
        && criteria.min_net_gain_ms >= 0.0
        && criteria.max_open_vista_regression_ms.is_finite()
        && criteria.max_open_vista_regression_ms >= 0.0
        && criteria.min_culled_triangle_share.is_finite()
        && (0.0..=1.0).contains(&criteria.min_culled_triangle_share);
    if !criteria_valid {
        reasons.push(LaunchGateReason::InvalidTimingMeasurement);
    }

    check_global_safety_invariants(
        trajectories,
        criteria.max_visibility_error_pixels,
        criteria.max_vram_bytes,
        &mut reasons,
    );

    let occluded_paths: Vec<&CameraPathTelemetry> = trajectories
        .iter()
        .filter(|path| path.kind == CameraPathKind::Occluded)
        .collect();
    if occluded_paths.is_empty() {
        reasons.push(LaunchGateReason::MissingRequiredPathKind {
            expected: CameraPathKind::Occluded,
        });
        return LaunchGateDecision::Defer { reasons };
    }

    let samples: Vec<CullingComparisonSample> = occluded_paths
        .iter()
        .flat_map(|path| path.samples.iter().copied())
        .collect();
    let required = criteria.min_samples.max(1);
    if samples.len() < required {
        reasons.push(LaunchGateReason::InsufficientSamples {
            required,
            observed: samples.len(),
        });
    }
    if samples.is_empty() {
        return LaunchGateDecision::Defer { reasons };
    }

    let timings_valid = samples.iter().all(|s| s.has_valid_timings());
    if !timings_valid && criteria_valid {
        reasons.push(LaunchGateReason::InvalidTimingMeasurement);
    }

    let total_culled: u64 = samples.iter().map(|s| s.culled_triangles).sum();
    let total_triangles: u64 = samples.iter().map(|s| s.total_triangles()).sum();
    let culled_share = if total_triangles == 0 {
        0.0
    } else {
        (total_culled as f64 / total_triangles as f64) as f32
    };
    if criteria_valid && culled_share < criteria.min_culled_triangle_share {
        reasons.push(LaunchGateReason::CulledTriangleShareBelowThreshold {
            min_percent: share_to_percent_u32(criteria.min_culled_triangle_share),
            observed_percent: share_to_percent_u32(culled_share),
        });
    }

    if criteria_valid && timings_valid {
        let mean_gain = (samples
            .iter()
            .map(|s| f64::from(s.net_frame_gain_ms()))
            .sum::<f64>()
            / samples.len() as f64) as f32;
        if mean_gain < criteria.min_net_gain_ms {
            reasons.push(LaunchGateReason::InsufficientNetFrameGain {
                min_gain_us: ms_to_us_u32(criteria.min_net_gain_ms),
                observed_gain_us: ms_to_us_i32(mean_gain),
            });
        }
        let passing_samples = samples
            .iter()
            .filter(|s| s.net_frame_gain_ms() >= criteria.min_net_gain_ms)
            .count();
        if passing_samples < samples.len() {
            reasons.push(LaunchGateReason::RepeatableGainNotDemonstrated {
                required_samples: samples.len(),
                passing_samples,
            });
        }
    }

    // Verify open-vista trajectories do not suffer unacceptable frame-time regression.
    let open_samples: Vec<CullingComparisonSample> = trajectories
        .iter()
        .filter(|path| path.kind == CameraPathKind::OpenVista)
        .flat_map(|path| path.samples.iter().copied())
        .collect();
    if !open_samples.is_empty() {
        if !open_samples.iter().all(|s| s.has_valid_timings()) {
            if timings_valid && criteria_valid {
                reasons.push(LaunchGateReason::InvalidTimingMeasurement);
            }
        } else if criteria_valid {
            let worst_regression = open_samples
                .iter()
                .map(|s| (s.candidate_ms - s.baseline_ms).max(0.0))
                .fold(0.0_f32, f32::max);
            if worst_regression > criteria.max_open_vista_regression_ms {
                reasons.push(LaunchGateReason::OpenVistaRegression {
                    max_regression_us: ms_to_us_u32(criteria.max_open_vista_regression_ms),
                    observed_regression_us: ms_to_us_u32(worst_regression),
                });
            }
        }
    }

    if reasons.is_empty() {
        LaunchGateDecision::Ready
    } else {
        LaunchGateDecision::Defer { reasons }
    }
}
