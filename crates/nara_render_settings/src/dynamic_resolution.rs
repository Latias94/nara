//! GPU-independent feedback controller for a single render target.
use crate::RenderQualityTier;
use nara_ecs::Resource;

/// Scale limits and GPU timing policy. Values are sanitized when samples arrive.
#[derive(Resource, Clone, Copy, Debug, PartialEq)]
#[cfg_attr(
    feature = "serde",
    derive(serde::Serialize, serde::Deserialize),
    serde(default)
)]
pub struct DynamicResolutionConfig {
    pub enabled: bool,
    pub min_scale: f32,
    pub max_scale: f32,
    pub target_frame_time_ms: f32,
    /// Downscale above this fraction of the target frame time.
    pub headroom_ratio: f32,
    /// Upscale only below headroom minus this fraction of the target.
    pub hysteresis_ratio: f32,
    pub step_down: f32,
    pub step_up: f32,
    /// Weight of the newest sample in the exponential moving average.
    pub ema_alpha: f32,
    /// Number of valid samples to observe without adjusting after a scale change.
    pub cooldown_frames: u32,
}

impl Default for DynamicResolutionConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            min_scale: 0.5,
            max_scale: 1.0,
            target_frame_time_ms: 16.666,
            headroom_ratio: 0.90,
            hysteresis_ratio: 0.12,
            step_down: 0.05,
            step_up: 0.025,
            ema_alpha: 0.15,
            cooldown_frames: 8,
        }
    }
}

impl RenderQualityTier {
    /// Higher tiers preserve more detail under load. Scaling remains opt-in on every tier.
    #[must_use]
    pub fn dynamic_resolution_defaults(self) -> DynamicResolutionConfig {
        DynamicResolutionConfig {
            min_scale: [0.5, 0.625, 0.75, 0.875][self as usize],
            ..Default::default()
        }
    }
}

#[derive(Resource, Clone, Copy, Debug)]
pub struct DynamicResolutionController {
    scale: f32,
    ema_ms: Option<f32>,
    cooldown: u32,
}

impl Default for DynamicResolutionController {
    fn default() -> Self {
        Self {
            scale: 1.0,
            ema_ms: None,
            cooldown: 0,
        }
    }
}

/// Host policy is independent of per-effect controllers and their ECS config.
#[derive(Resource, Clone, Copy, Debug, Default, PartialEq)]
pub struct HostDynamicResolutionPolicy(pub DynamicResolutionConfig);

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ResolutionTimingSource {
    GpuTimestamp,
    CompletionEstimate,
    #[default]
    Unavailable,
}

#[derive(Resource, Clone, Copy, Debug, PartialEq, Eq)]
pub struct FramePacingConfig {
    pub max_frames_in_flight: u32,
}
impl Default for FramePacingConfig {
    fn default() -> Self {
        Self {
            max_frames_in_flight: 2,
        }
    }
}
impl FramePacingConfig {
    pub fn effective_limit(self) -> u32 {
        if cfg!(target_family = "wasm") {
            1
        } else {
            self.max_frames_in_flight.clamp(1, 3)
        }
    }
}
impl DynamicResolutionController {
    /// Drop history when the clock domain changes without jumping to native size.
    pub fn reset_timing(&mut self) {
        self.cooldown = 0;
        self.ema_ms = None;
    }
    #[must_use]
    pub const fn current_scale(&self) -> f32 {
        self.scale
    }

    #[must_use]
    pub const fn ema_frame_time_ms(&self) -> Option<f32> {
        self.ema_ms
    }

    /// Round to pixels, then align down to even dimensions without exceeding the input. Tiny axes use one pixel.
    #[must_use]
    pub fn scaled_extent(&self, width: u32, height: u32) -> (u32, u32) {
        let axis = |size: u32| {
            let scaled = (f64::from(size) * f64::from(self.scale)).round() as u32;
            (scaled & !1).max(1)
        };
        (axis(width), axis(height))
    }

    /// Returns the scale for the next frame. Invalid samples leave all history intact.
    /// Disabling resets both history and scale, even when no GPU timestamp is available.
    pub fn record_gpu_frame_ms(&mut self, config: &DynamicResolutionConfig, gpu_ms: f32) -> f32 {
        if !config.enabled {
            *self = Self::default();
            return self.scale;
        }
        if !gpu_ms.is_finite() || gpu_ms < 0.0 {
            return self.scale;
        }

        let defaults = DynamicResolutionConfig::default();
        let finite = |v: f32, fallback| if v.is_finite() { v } else { fallback };
        let min = finite(config.min_scale, defaults.min_scale).clamp(0.25, 1.0);
        let max = finite(config.max_scale, defaults.max_scale).clamp(min, 1.0);
        self.scale = self.scale.clamp(min, max);
        let alpha = finite(config.ema_alpha, defaults.ema_alpha).clamp(0.0, 1.0);
        let ema = self
            .ema_ms
            .map_or(gpu_ms, |previous| previous + alpha * (gpu_ms - previous));
        self.ema_ms = Some(ema);
        if self.cooldown > 0 {
            self.cooldown -= 1;
            return self.scale;
        }

        let target = if config.target_frame_time_ms.is_finite() && config.target_frame_time_ms > 0.0
        {
            config.target_frame_time_ms
        } else {
            defaults.target_frame_time_ms
        };
        let headroom = finite(config.headroom_ratio, defaults.headroom_ratio).clamp(0.0, 1.0);
        let hysteresis =
            finite(config.hysteresis_ratio, defaults.hysteresis_ratio).clamp(0.0, headroom);
        let next = if ema > target * headroom {
            self.scale - finite(config.step_down, defaults.step_down).max(0.0)
        } else if ema < target * (headroom - hysteresis) {
            self.scale + finite(config.step_up, defaults.step_up).max(0.0)
        } else {
            self.scale
        };
        let next = next.clamp(min, max);
        if next != self.scale {
            self.scale = next;
            self.cooldown = config.cooldown_frames;
        }
        self.scale
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn enabled() -> DynamicResolutionConfig {
        DynamicResolutionConfig {
            enabled: true,
            ..Default::default()
        }
    }

    #[test]
    fn sustained_load_and_recovery_reach_both_limits() {
        let config = DynamicResolutionConfig {
            max_scale: 0.9,
            ..enabled()
        };
        let mut controller = DynamicResolutionController::default();
        for _ in 0..240 {
            let before = controller.current_scale();
            assert!(controller.record_gpu_frame_ms(&config, 33.0) <= before);
        }
        assert_eq!(controller.current_scale(), config.min_scale);
        for _ in 0..240 {
            let before = controller.current_scale();
            assert!(controller.record_gpu_frame_ms(&config, 6.0) >= before);
        }
        assert_eq!(controller.current_scale(), config.max_scale);
    }

    #[test]
    fn deadband_includes_both_thresholds_without_oscillation() {
        let config = DynamicResolutionConfig {
            target_frame_time_ms: 16.0,
            headroom_ratio: 0.875,
            hysteresis_ratio: 0.125,
            ema_alpha: 1.0,
            cooldown_frames: 0,
            ..enabled()
        };
        let mut controller = DynamicResolutionController::default();
        let scale = controller.record_gpu_frame_ms(&config, 15.0);
        assert!(scale < 1.0);
        for ms in [12.0, 14.0, 13.0].into_iter().cycle().take(120) {
            assert_eq!(controller.record_gpu_frame_ms(&config, ms), scale);
        }
        assert!(controller.record_gpu_frame_ms(&config, 11.9) > scale);
    }

    #[test]
    fn cooldown_tracks_valid_samples_and_disabled_resets_history() {
        let config = DynamicResolutionConfig {
            cooldown_frames: 2,
            ema_alpha: 0.5,
            ..enabled()
        };
        let mut controller = DynamicResolutionController::default();
        let scale = controller.record_gpu_frame_ms(&config, 32.0);
        for ms in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY, -1.0] {
            assert_eq!(controller.record_gpu_frame_ms(&config, ms), scale);
            assert_eq!(controller.ema_frame_time_ms(), Some(32.0));
        }
        assert_eq!(controller.record_gpu_frame_ms(&config, 0.0), scale);
        assert_eq!(controller.ema_frame_time_ms(), Some(16.0));
        assert_eq!(controller.record_gpu_frame_ms(&config, 0.0), scale);
        assert_eq!(controller.ema_frame_time_ms(), Some(8.0));
        assert!(controller.record_gpu_frame_ms(&config, 0.0) > scale);
        assert_eq!(
            controller.record_gpu_frame_ms(&DynamicResolutionConfig::default(), f32::NAN),
            1.0
        );
        assert_eq!(controller.ema_frame_time_ms(), None);
        assert_eq!(controller.record_gpu_frame_ms(&config, 32.0), scale);
    }

    #[test]
    fn bounds_are_sanitized_and_extents_stay_in_range() {
        let mut controller = DynamicResolutionController::default();
        assert_eq!(controller.scaled_extent(0, 1), (1, 1));
        assert_eq!(controller.scaled_extent(u32::MAX, 721), (u32::MAX - 1, 720));
        let config = DynamicResolutionConfig {
            min_scale: -1.0,
            max_scale: 0.1,
            target_frame_time_ms: f32::NAN,
            ema_alpha: f32::INFINITY,
            ..enabled()
        };
        assert_eq!(controller.record_gpu_frame_ms(&config, 22.0), 0.25);
        assert_eq!(controller.scaled_extent(1920, 1080), (480, 270));
        assert_eq!(controller.scaled_extent(2, 3), (1, 1));
        let config = DynamicResolutionConfig {
            min_scale: 2.0,
            max_scale: f32::NAN,
            ..config
        };
        assert_eq!(controller.record_gpu_frame_ms(&config, 30.0), 1.0);
        for tier in RenderQualityTier::ALL {
            let config = tier.dynamic_resolution_defaults();
            assert!(!config.enabled);
            assert!((0.25..=config.max_scale).contains(&config.min_scale));
        }
    }

    #[cfg(feature = "serde")]
    #[test]
    fn partial_configuration_uses_defaults() {
        let config: DynamicResolutionConfig = serde_json::from_str(r#"{"enabled":true}"#).unwrap();
        assert_eq!(config, enabled());
    }
}
