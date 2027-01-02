pub(crate) mod origin;

use kira::Decibels;
use nara_core::{Vec2, Vec3};
use nara_ecs::{Component, Entity};
use nara_reflect::Schema;
use nara_scene::spatial::{GlobalTransform, InheritedVisibility, Transform};

use crate::{
    AudioDopplerSettings, AudioMixer, AudioReverbZone3d, AudioVelocity3d, SpatialAudio3d,
    mixer::{SpatialSend, SpatialSendLevels},
};

/// Marks the active 2D listener. If several have finite positions, the lowest entity ID wins.
#[derive(Component, Clone, Copy, Debug, Default)]
#[require(Transform)]
pub struct AudioListener2d;

/// Adds distance attenuation and horizontal panning to an [`AudioPlayer`](crate::AudioPlayer).
///
/// The listener hears full gain inside `min_distance` and silence at `max_distance`.
/// A spatial player stays silent while it has no valid listener or position.
#[derive(Component, Clone, Copy, Debug, PartialEq)]
#[require(Transform)]
pub struct SpatialAudio2d {
    pub min_distance: f32,
    pub max_distance: f32,
}

impl Default for SpatialAudio2d {
    fn default() -> Self {
        Self::DEFAULT
    }
}

impl SpatialAudio2d {
    pub(crate) const DEFAULT: Self = Self::new(1.0, 10.0);

    #[must_use]
    pub const fn new(min_distance: f32, max_distance: f32) -> Self {
        Self {
            min_distance,
            max_distance,
        }
    }

    #[must_use]
    pub const fn with_min_distance(mut self, distance: f32) -> Self {
        self.min_distance = distance;
        self
    }

    #[must_use]
    pub const fn with_max_distance(mut self, distance: f32) -> Self {
        self.max_distance = distance;
        self
    }
}

/// Distance response between the emitter's near and far distances.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub enum AttenuationModel {
    #[default]
    Linear,
    /// Inverse distance, scaled to reach zero smoothly at the far distance.
    InverseDistance { rolloff: f32 },
    /// A logarithmic falloff normalized over the audible distance range.
    Logarithmic { rolloff: f32 },
    /// Remaining linear gain raised to the given positive power.
    Exponential { exponent: f32 },
}

/// Overrides the response of [`SpatialAudio2d`] or [`SpatialAudio3d`] on this emitter.
#[derive(Component, Clone, Copy, Debug, Default, PartialEq)]
pub struct AudioAttenuation {
    pub model: AttenuationModel,
    /// 2D listener-relative distance that yields full stereo separation. Defaults to the far
    /// distance. A supplied width must be finite and positive.
    pub pan_width: Option<f32>,
}

impl AttenuationModel {
    /// Evaluates linear gain for a distance and audible range. Invalid ranges are silent.
    /// Invalid curve parameters use the linear response.
    #[must_use]
    pub fn gain(self, distance: f32, min: f32, max: f32) -> f32 {
        if !distance.is_finite() || !min.is_finite() || !max.is_finite() || min < 0.0 || max <= min
        {
            return 0.0;
        }
        if distance <= min {
            return 1.0;
        }
        if distance >= max {
            return 0.0;
        }
        let linear = (max - distance) / (max - min);
        let reference = if min > 0.0 { f64::from(min) } else { 1.0 };
        let offset = (f64::from(distance) - f64::from(min)) / reference;
        let span = (f64::from(max) - f64::from(min)) / reference;
        match self {
            Self::InverseDistance { rolloff } if rolloff.is_finite() && rolloff > 0.0 => {
                (f64::from(linear) / (1.0 + f64::from(rolloff) * offset)) as f32
            }
            Self::Logarithmic { rolloff } if rolloff.is_finite() && rolloff > 0.0 => {
                let rolloff = f64::from(rolloff);
                (1.0 - (rolloff * offset).ln_1p() / (rolloff * span).ln_1p()) as f32
            }
            Self::Exponential { exponent } if exponent.is_finite() && exponent > 0.0 => {
                linear.powf(exponent)
            }
            _ => linear,
        }
    }
}

/// Directional gain from a 3D emitter's world-space negative Z axis.
///
/// Angles are full cone openings in radians, between zero and a full turn. Between the two
/// openings, gain interpolates smoothly from unity to `outer_gain`.
#[derive(Component, Clone, Copy, Debug, PartialEq)]
pub struct AudioCone3d {
    pub inner_angle: f32,
    pub outer_angle: f32,
    pub outer_gain: f32,
}

impl Default for AudioCone3d {
    fn default() -> Self {
        Self {
            inner_angle: std::f32::consts::TAU,
            outer_angle: std::f32::consts::TAU,
            outer_gain: 1.0,
        }
    }
}

impl AudioCone3d {
    fn gain(self, emitter: &GlobalTransform, to_listener: Vec3) -> f32 {
        if !(0.0..=self.outer_angle).contains(&self.inner_angle)
            || self.outer_angle > std::f32::consts::TAU
            || !(0.0..=1.0).contains(&self.outer_gain)
        {
            return 1.0;
        }
        let Some(forward) = (-Vec3::from(emitter.affine().matrix3.z_axis)).try_normalize() else {
            return 1.0;
        };
        let angle = forward.dot(to_listener).clamp(-1.0, 1.0).acos() * 2.0;
        if angle <= self.inner_angle {
            return 1.0;
        }
        if angle >= self.outer_angle {
            return self.outer_gain;
        }
        let t = (angle - self.inner_angle) / (self.outer_angle - self.inner_angle);
        1.0 + (self.outer_gain - 1.0) * t * t * (3.0 - 2.0 * t)
    }
}

/// Emitter obstruction, supplied by gameplay or a visibility query. `factor` ranges from
/// 0 (clear) to 1 (fully obstructed). `min_gain` is the linear gain at full obstruction.
#[derive(Component, Clone, Copy, Debug, PartialEq, Schema)]
#[schema(
    id = "nara.AudioOcclusion",
    version = 1,
    group = "Audio",
    default,
    authoring_initial
)]
pub struct AudioOcclusion {
    pub factor: f32,
    pub min_gain: f32,
}

impl Default for AudioOcclusion {
    fn default() -> Self {
        Self {
            factor: 0.0,
            min_gain: 0.25,
        }
    }
}

impl AudioOcclusion {
    const OCCLUDED_CUTOFF_HZ: f64 = 600.0;

    pub(super) fn mix(self) -> (f32, Option<OcclusionLowPass>) {
        let factor = unit_or(self.factor, 0.0);
        let gain = 1.0 + (unit_or(self.min_gain, 1.0) - 1.0) * factor;
        let filter = (factor > 0.0).then(|| OcclusionLowPass {
            cutoff_hz: interpolate_cutoff_hz(
                OcclusionLowPass::BYPASSED.cutoff_hz,
                Self::OCCLUDED_CUTOFF_HZ,
                factor,
            ),
            enabled: true,
        });
        (gain, filter)
    }
}

/// Per-voice obstruction response for a [`SpatialAudio3d`] emitter.
///
/// The mixer interpolates cutoff exponentially across octaves
/// (`clear * (occluded / clear)^factor`) and attenuation linearly in decibels as obstruction
/// rises. The response applies before the voice feeds its bus and reverb sends. If
/// [`AudioOcclusion`] is also present, the gains multiply and the lower active cutoff wins.
#[derive(Component, Clone, Copy, Debug, PartialEq, Schema)]
#[schema(
    id = "nara.AudioOcclusion3d",
    version = 1,
    alias = "Audio Occlusion 3D",
    group = "Audio",
    default,
    authoring_initial,
    validate = Self::validate_schema
)]
pub struct AudioOcclusion3d {
    /// Cutoff at full obstruction, in Hz.
    #[schema(range(min_inclusive = 20.0, max_inclusive = 20_000.0))]
    pub occluded_cutoff_hz: f32,
    /// Cutoff at zero obstruction, in Hz. A target of 20 kHz bypasses the filter.
    #[schema(range(min_inclusive = 20.0, max_inclusive = 20_000.0))]
    pub clear_cutoff_hz: f32,
    /// Positive gain loss at full obstruction, in dB. Zero is unity gain and 60 dB is silence.
    #[schema(range(min_inclusive = 0.0, max_inclusive = 60.0))]
    pub max_gain_attenuation_db: f32,
    /// Smoothing rate in inverse seconds for the system supplying the obstruction factor.
    /// At runtime, `smoothing_speed <= 0.0` snaps to the new obstruction factor.
    #[schema(range(min_inclusive = 0.0))]
    pub smoothing_speed: f32,
    /// Runtime obstruction supplied by gameplay, from `0.0` (clear) to `1.0` (fully blocked).
    #[schema(skip)]
    pub occlusion_factor: f32,
}

const OCCLUSION_FULL_BAND_HZ: f32 = 20_000.0;

impl Default for AudioOcclusion3d {
    fn default() -> Self {
        Self {
            occluded_cutoff_hz: 1_000.0,
            clear_cutoff_hz: OCCLUSION_FULL_BAND_HZ,
            max_gain_attenuation_db: 18.0,
            smoothing_speed: 12.0,
            occlusion_factor: 0.0,
        }
    }
}

impl AudioOcclusion3d {
    fn validate_schema(&self) -> Result<(), nara_reflect::ComponentCodecError> {
        if self.occluded_cutoff_hz > self.clear_cutoff_hz {
            return Err(nara_reflect::ComponentCodecError::invalid_field(
                "occluded_cutoff_hz",
                "a frequency at or below clear_cutoff_hz",
            ));
        }
        Ok(())
    }

    pub(super) fn mix(self) -> (f32, OcclusionLowPass) {
        let defaults = Self::default();
        let frequency = |hz: f32, fallback| {
            if hz.is_finite() {
                hz.clamp(20.0, OCCLUSION_FULL_BAND_HZ)
            } else {
                fallback
            }
        };
        let clear = frequency(self.clear_cutoff_hz, defaults.clear_cutoff_hz);
        let occluded = frequency(self.occluded_cutoff_hz, defaults.occluded_cutoff_hz).min(clear);
        let attenuation = if self.max_gain_attenuation_db.is_finite() {
            self.max_gain_attenuation_db.clamp(0.0, 60.0)
        } else {
            defaults.max_gain_attenuation_db
        };
        let factor = unit_or(self.occlusion_factor, 0.0);
        let (clear, occluded) = (f64::from(clear), f64::from(occluded));
        let cutoff_hz = interpolate_cutoff_hz(clear, occluded, factor);
        let gain = Decibels(-attenuation * factor).as_amplitude();
        (
            gain,
            OcclusionLowPass {
                cutoff_hz,
                enabled: cutoff_hz < f64::from(OCCLUSION_FULL_BAND_HZ),
            },
        )
    }
}

fn interpolate_cutoff_hz(clear_hz: f64, occluded_hz: f64, factor: f32) -> f64 {
    if !clear_hz.is_finite() || clear_hz <= 0.0 {
        return OcclusionLowPass::BYPASSED.cutoff_hz;
    }
    if !factor.is_finite()
        || factor <= 0.0
        || !occluded_hz.is_finite()
        || occluded_hz <= 0.0
        || clear_hz <= occluded_hz
    {
        clear_hz
    } else if factor >= 1.0 {
        occluded_hz
    } else {
        clear_hz * (occluded_hz / clear_hz).powf(f64::from(factor))
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct OcclusionLowPass {
    pub(super) cutoff_hz: f64,
    pub(super) enabled: bool,
}

impl OcclusionLowPass {
    pub(super) const BYPASSED: Self = Self {
        cutoff_hz: 12_000.0,
        enabled: false,
    };

    /// Combines an optional manual occlusion filter with a 3D spatial occlusion filter.
    /// An active manual filter wins whenever spatial filtering is disabled or the manual
    /// cutoff is at or below the spatial cutoff.
    pub(super) fn combine(manual: Option<Self>, spatial: Self) -> Self {
        match manual {
            Some(manual)
                if manual.enabled
                    && (!spatial.enabled || manual.cutoff_hz <= spatial.cutoff_hz) =>
            {
                manual
            }
            _ => spatial,
        }
    }
}

fn unit_or(value: f32, default: f32) -> f32 {
    if value.is_finite() {
        value.clamp(0.0, 1.0)
    } else {
        default
    }
}

#[derive(Clone, Copy)]
pub(super) struct ListenerPose2d {
    position: Vec2,
    right: Vec2,
}

impl ListenerPose2d {
    pub(super) fn from_pose(pose: GlobalTransform) -> Option<Self> {
        let position = pose.translation().truncate();
        position.is_finite().then_some(Self {
            position,
            right: pose
                .affine()
                .matrix3
                .x_axis
                .truncate()
                .try_normalize()
                .unwrap_or(Vec2::X),
        })
    }
}

#[derive(Clone, Copy)]
pub(super) struct ListenerPose3d {
    position: Vec3,
    right: Vec3,
    velocity: Vec3,
}

impl ListenerPose3d {
    pub(super) fn from_global(
        global: &GlobalTransform,
        velocity: Option<&AudioVelocity3d>,
    ) -> Option<Self> {
        let position = global.translation();
        let right = Vec3::from(global.affine().matrix3.x_axis).try_normalize()?;
        position.is_finite().then_some(Self {
            position,
            right,
            velocity: velocity.copied().unwrap_or_default().0,
        })
    }
}

/// Selects the active 3D listener from entities marked with [`crate::AudioListener3d`].
/// A valid world pose has a finite position and a normalizable right axis. The smallest
/// local entity among valid poses wins. ECS systems prefer authored identities.
#[must_use]
pub fn select_audio_listener_3d<'a>(
    listeners: impl Iterator<Item = (Entity, &'a GlobalTransform)>,
) -> Option<(Entity, &'a GlobalTransform)> {
    ordered_listener_3d(listeners, |_| None)
}

pub(crate) fn ordered_listener_3d<'a, 'i>(
    listeners: impl Iterator<Item = (Entity, &'a GlobalTransform)>,
    identity: impl Fn(Entity) -> Option<&'i nara_scene::EntityIdentity>,
) -> Option<(Entity, &'a GlobalTransform)> {
    listeners
        .filter(|(_, global)| ListenerPose3d::from_global(global, None).is_some())
        .min_by_key(|(entity, _)| nara_scene::EntityOrderKey::new(*entity, identity(*entity)))
}

#[derive(Clone, Copy)]
pub(super) struct SpatialMix {
    pub(super) gain: f32,
    pub(super) pan: f32,
    pub(super) pitch_ratio: f32,
}

impl SpatialMix {
    pub(super) const CENTER: Self = Self {
        gain: 1.0,
        pan: 0.0,
        pitch_ratio: 1.0,
    };
    const SILENT: Self = Self {
        gain: 0.0,
        ..Self::CENTER
    };

    pub(super) fn spatial_2d(
        spatial: SpatialAudio2d,
        attenuation: AudioAttenuation,
        emitter: Option<Vec2>,
        listener: Option<ListenerPose2d>,
    ) -> Self {
        let (Some(emitter), Some(listener)) = (emitter, listener) else {
            return Self::SILENT;
        };
        let offset = emitter - listener.position;
        let distance = offset.x.hypot(offset.y);
        let width = attenuation
            .pan_width
            .filter(|w| w.is_finite() && *w > 0.0)
            .unwrap_or(spatial.max_distance);
        Self {
            gain: attenuation
                .model
                .gain(distance, spatial.min_distance, spatial.max_distance),
            pan: if distance.is_finite() && width.is_finite() && width > 0.0 {
                (listener.right.dot(offset) / width).clamp(-1.0, 1.0)
            } else {
                0.0
            },
            ..Self::CENTER
        }
    }

    pub(super) fn spatial_3d(
        spatial: SpatialAudio3d,
        attenuation: AudioAttenuation,
        cone: Option<&AudioCone3d>,
        emitter: Option<&GlobalTransform>,
        listener: Option<ListenerPose3d>,
        emitter_velocity: Option<&AudioVelocity3d>,
        doppler: AudioDopplerSettings,
    ) -> Self {
        let (Some(emitter), Some(listener)) = (emitter, listener) else {
            return Self::SILENT;
        };
        let emitter_position = emitter.translation();
        let offset = emitter_position - listener.position;
        let distance = offset.x.hypot(offset.y).hypot(offset.z);
        if !distance.is_finite() {
            return Self::SILENT;
        }
        let mut mix = Self {
            gain: attenuation
                .model
                .gain(distance, spatial.min_distance, spatial.max_distance),
            ..Self::CENTER
        };
        if distance > 0.0 {
            let direction = offset / distance;
            mix.pan = listener.right.dot(direction).clamp(-1.0, 1.0);
            if let Some(cone) = cone {
                mix.gain *= cone.gain(emitter, -direction);
            }
            mix.pitch_ratio = doppler_ratio(
                doppler,
                spatial.doppler_factor,
                emitter_position,
                listener,
                emitter_velocity.copied().unwrap_or_default().0,
            );
        }
        mix
    }
}

fn doppler_ratio(
    settings: AudioDopplerSettings,
    factor: f32,
    emitter_position: Vec3,
    listener: ListenerPose3d,
    emitter_velocity: Vec3,
) -> f32 {
    if !factor.is_finite() || factor <= 0.0 {
        return 1.0;
    }
    let defaults = AudioDopplerSettings::default();
    let positive_or = |value: f32, fallback| {
        if value.is_finite() && value > 0.0 {
            value
        } else {
            fallback
        }
    };
    let speed = f64::from(positive_or(
        settings.speed_of_sound,
        defaults.speed_of_sound,
    ));
    let min = positive_or(settings.min_pitch_ratio, defaults.min_pitch_ratio);
    let max = positive_or(settings.max_pitch_ratio, defaults.max_pitch_ratio);
    let (min, max) = if min <= max {
        (min, max)
    } else {
        (defaults.min_pitch_ratio, defaults.max_pitch_ratio)
    };
    let offset = emitter_position.as_dvec3() - listener.position.as_dvec3();
    let distance = offset.length();
    let radial = |velocity: Vec3| {
        if velocity.is_finite() {
            // Project before dividing by distance so a tangential dot product can cancel exactly.
            (velocity.as_dvec3().dot(offset) / distance) * f64::from(factor)
        } else {
            0.0
        }
    };
    // Keep both sides positive at extreme speeds. Wide arithmetic covers finite f32 inputs
    // even when projecting and scaling very large velocities.
    let sonic_limit = speed * 0.99;
    let listener_toward = radial(listener.velocity).max(-sonic_limit);
    let emitter_toward = (-radial(emitter_velocity)).min(sonic_limit);
    ((speed + listener_toward) / (speed - emitter_toward)).clamp(f64::from(min), f64::from(max))
        as f32
}

pub(super) struct ResolvedReverbZone {
    center: Vec3,
    inner: f64,
    outer: f64,
    outer_sq: f64,
    wet: f32,
    listener_level: f32,
    priority: i32,
    slot: usize,
    revision: u64,
}

impl ResolvedReverbZone {
    fn level_at(&self, position: Vec3) -> f32 {
        let distance_squared = self.center.as_dvec3().distance_squared(position.as_dvec3());
        if distance_squared >= self.outer_sq {
            return 0.0;
        }
        let distance = distance_squared.sqrt();
        let t = ((self.outer - distance) / (self.outer - self.inner)).min(1.0) as f32;
        self.wet * t * t * (3.0 - 2.0 * t)
    }
}

pub(super) fn resolve_reverb_zones<'a>(
    mixer: &AudioMixer,
    zones: impl Iterator<
        Item = (
            &'a AudioReverbZone3d,
            &'a GlobalTransform,
            &'a InheritedVisibility,
        ),
    >,
    listener: ListenerPose3d,
    output: &mut Vec<ResolvedReverbZone>,
) {
    output.clear();
    output.extend(zones.filter_map(|(zone, pose, visibility)| {
        if !zone.enabled || !visibility.get() {
            return None;
        }
        let inner = f64::from(zone.inner_radius);
        let outer = f64::from(zone.outer_radius);
        let wet = unit_or(zone.wet_level, 0.0);
        let center = pose.translation();
        if wet == 0.0
            || !center.is_finite()
            || !inner.is_finite()
            || !outer.is_finite()
            || inner < 0.0
            || outer <= inner
        {
            return None;
        }
        let (slot, revision) = mixer.spatial_send_route(&zone.send_track)?;
        let mut resolved = ResolvedReverbZone {
            center,
            inner,
            outer,
            outer_sq: outer * outer,
            wet,
            listener_level: 0.0,
            priority: zone.priority,
            slot,
            revision,
        };
        resolved.listener_level = resolved.level_at(listener.position);
        Some(resolved)
    }));
}

pub(super) fn blend_zones(
    blend: &mut crate::ZoneBlend<{ crate::MAX_SEND_TRACKS }>,
    sends: &mut SpatialSendLevels,
    seconds: f32,
    limit: usize,
) {
    let gains = blend.advance(sends.map(|s| (s.revision, s.level)), seconds, limit);
    for (i, send) in sends.iter_mut().enumerate() {
        send.level = gains[i];
        send.revision = blend.revision(i);
    }
}
pub(super) fn reverb_sends(zones: &[ResolvedReverbZone], emitter: Vec3) -> SpatialSendLevels {
    let mut levels = SpatialSendLevels::default();
    if !emitter.is_finite() {
        return levels;
    }
    let mut priority = i32::MIN;
    for zone in zones {
        if zone.priority < priority {
            continue;
        }
        let level = if zone.listener_level == zone.wet {
            zone.wet
        } else {
            zone.listener_level.max(zone.level_at(emitter))
        };
        if level == 0.0 {
            continue;
        }
        if zone.priority > priority {
            levels.fill(SpatialSend::default());
            priority = zone.priority;
        }
        if level > levels[zone.slot].level {
            levels[zone.slot] = SpatialSend {
                revision: zone.revision,
                level,
            };
        }
    }
    let total: f32 = levels.iter().map(|send| send.level).sum();
    if total > 1.0 {
        for send in &mut levels {
            send.level /= total;
        }
    }
    levels
}

#[cfg(test)]
mod tests {
    use nara_scene::spatial::Transform;

    use super::*;

    #[test]
    fn spatial_occlusion_bounds_runtime_controls() {
        let settings = AudioOcclusion3d {
            clear_cutoff_hz: 30.0,
            occluded_cutoff_hz: f32::NAN,
            max_gain_attenuation_db: f32::INFINITY,
            occlusion_factor: 2.0,
            ..Default::default()
        };
        let (gain, filter) = settings.mix();
        assert_eq!(gain, Decibels(-18.0).as_amplitude());
        assert_eq!(filter.cutoff_hz, 30.0);
        assert!(filter.enabled);

        let (gain, filter) = AudioOcclusion3d {
            occluded_cutoff_hz: 1.0,
            max_gain_attenuation_db: -1.0,
            occlusion_factor: 1.0,
            ..Default::default()
        }
        .mix();
        assert_eq!(gain, 1.0);
        assert_eq!(filter.cutoff_hz, 20.0);
    }

    #[test]
    fn occlusion_cutoff_interpolates_exponentially_across_octaves_with_exact_endpoints() {
        let base = AudioOcclusion3d {
            clear_cutoff_hz: 20_000.0,
            occluded_cutoff_hz: 1_000.0,
            ..Default::default()
        };
        let (_, clear) = AudioOcclusion3d {
            occlusion_factor: 0.0,
            ..base
        }
        .mix();
        assert_eq!(clear.cutoff_hz, 20_000.0);
        assert!(!clear.enabled);

        let (_, full) = AudioOcclusion3d {
            occlusion_factor: 1.0,
            ..base
        }
        .mix();
        assert_eq!(full.cutoff_hz, 1_000.0);
        assert!(full.enabled);

        let (_, mid) = AudioOcclusion3d {
            occlusion_factor: 0.5,
            ..base
        }
        .mix();
        let expected_mid = (20_000.0_f64 * 1_000.0_f64).sqrt();
        assert!((mid.cutoff_hz - expected_mid).abs() < 1e-9);
        assert!(mid.enabled);

        // Degenerate range preserves exact clear frequency.
        assert_eq!(interpolate_cutoff_hz(4_000.0, 4_000.0, 0.5), 4_000.0);
        assert_eq!(interpolate_cutoff_hz(2_000.0, 8_000.0, 0.5), 2_000.0);

        // Parity between AudioOcclusion::mix and AudioOcclusion3d::mix at (12_000, 600).
        for factor in [0.1, 0.25, 0.5, 0.75, 1.0] {
            let (_, manual) = AudioOcclusion {
                factor,
                min_gain: 1.0,
            }
            .mix();
            let (_, spatial) = AudioOcclusion3d {
                clear_cutoff_hz: 12_000.0,
                occluded_cutoff_hz: 600.0,
                occlusion_factor: factor,
                ..Default::default()
            }
            .mix();
            assert_eq!(manual, Some(spatial), "factor {factor}");
        }
    }

    #[test]
    fn occlusion_low_pass_combine_handles_disabled_and_equal_cutoffs() {
        let spatial_disabled = OcclusionLowPass {
            cutoff_hz: 20_000.0,
            enabled: false,
        };
        let spatial_disabled_low = OcclusionLowPass {
            cutoff_hz: 500.0,
            enabled: false,
        };
        let manual_active = OcclusionLowPass {
            cutoff_hz: 3_000.0,
            enabled: true,
        };
        let manual_disabled = OcclusionLowPass {
            cutoff_hz: 500.0,
            enabled: false,
        };
        let spatial_equal = OcclusionLowPass {
            cutoff_hz: 3_000.0,
            enabled: true,
        };
        let spatial_lower = OcclusionLowPass {
            cutoff_hz: 1_500.0,
            enabled: true,
        };
        let spatial_higher = OcclusionLowPass {
            cutoff_hz: 8_000.0,
            enabled: true,
        };

        assert_eq!(
            OcclusionLowPass::combine(None, spatial_higher),
            spatial_higher
        );
        assert_eq!(
            OcclusionLowPass::combine(Some(manual_active), spatial_disabled),
            manual_active
        );
        // Even if an inactive spatial filter carries a lower nominal cutoff, active manual wins.
        assert_eq!(
            OcclusionLowPass::combine(Some(manual_active), spatial_disabled_low),
            manual_active
        );
        // Equal active cutoffs select the manual filter consistently across both call sites.
        assert_eq!(
            OcclusionLowPass::combine(Some(manual_active), spatial_equal),
            manual_active
        );
        assert_eq!(
            OcclusionLowPass::combine(Some(manual_active), spatial_higher),
            manual_active
        );
        assert_eq!(
            OcclusionLowPass::combine(Some(manual_active), spatial_lower),
            spatial_lower
        );
        // A disabled manual filter never overrides an active spatial filter.
        assert_eq!(
            OcclusionLowPass::combine(Some(manual_disabled), spatial_higher),
            spatial_higher
        );
    }

    #[test]
    fn extreme_tangential_velocity_preserves_exact_unity_doppler_pitch() {
        let emitter = GlobalTransform::from_transform(Transform::from_xyz(13.0, 24.0, 0.0));
        let listener = GlobalTransform::from_transform(Transform::from_xyz(10.0, 20.0, 0.0));
        let tangential = AudioVelocity3d(Vec3::new(4.0, -3.0, 0.0) * 2_147_483_648.0);
        let spatial = SpatialAudio3d {
            doppler_factor: 1.0,
            ..Default::default()
        };
        for (listener_velocity, emitter_velocity) in
            [(None, Some(&tangential)), (Some(&tangential), None)]
        {
            let mix = SpatialMix::spatial_3d(
                spatial,
                AudioAttenuation::default(),
                None,
                Some(&emitter),
                ListenerPose3d::from_global(&listener, listener_velocity),
                emitter_velocity,
                AudioDopplerSettings::default(),
            );
            assert_eq!(mix.pitch_ratio, 1.0);
        }
    }

    #[test]
    fn interpolate_cutoff_hz_guards_non_finite_and_non_positive_inputs() {
        for bad_clear in [
            f64::NAN,
            f64::INFINITY,
            f64::NEG_INFINITY,
            0.0,
            -0.0,
            -500.0,
        ] {
            for factor in [0.0, 0.5, 1.0, f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
                assert_eq!(
                    interpolate_cutoff_hz(bad_clear, 1_000.0, factor),
                    OcclusionLowPass::BYPASSED.cutoff_hz,
                    "clear={bad_clear}, factor={factor}"
                );
            }
        }
        for bad_occluded in [
            f64::NAN,
            f64::INFINITY,
            f64::NEG_INFINITY,
            0.0,
            -0.0,
            -250.0,
        ] {
            for factor in [0.0, 0.5, 1.0, 2.0] {
                assert_eq!(
                    interpolate_cutoff_hz(20_000.0, bad_occluded, factor),
                    20_000.0,
                    "occluded={bad_occluded}, factor={factor}"
                );
            }
        }
        for bad_factor in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY, 0.0, -0.0, -0.5] {
            assert_eq!(
                interpolate_cutoff_hz(20_000.0, 1_000.0, bad_factor),
                20_000.0,
                "factor={bad_factor}"
            );
        }
        assert_eq!(interpolate_cutoff_hz(20_000.0, 1_000.0, 2.0), 1_000.0);
    }
}
