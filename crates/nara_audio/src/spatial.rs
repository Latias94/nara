use bevy_ecs::prelude::Component;
use nara_core::{Vec2, Vec3};
use nara_reflect::Schema;
use nara_scene::spatial::{GlobalTransform2d, GlobalTransform3d, SpatialAudio3d};

/// The world position of a spatial emitter or listener, in scene units.
#[derive(Component, Clone, Copy, Debug, Default, PartialEq)]
pub struct AudioPosition2d(pub Vec2);

/// Marks the active 2D listener. If several have finite positions, the lowest entity ID wins.
#[derive(Component, Clone, Copy, Debug, Default)]
#[require(AudioPosition2d)]
pub struct AudioListener;

/// Adds distance attenuation and horizontal panning to an [`AudioPlayer`](crate::AudioPlayer).
///
/// The listener hears full gain inside `min_distance` and silence at `max_distance`.
/// A spatial player stays silent while it has no valid listener or position.
#[derive(Component, Clone, Copy, Debug, PartialEq)]
#[require(AudioPosition2d)]
pub struct SpatialAudio {
    pub min_distance: f32,
    pub max_distance: f32,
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

/// Overrides the response of [`SpatialAudio`] or [`SpatialAudio3d`] on this emitter.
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
    fn gain(self, emitter: &GlobalTransform3d, to_listener: Vec3) -> f32 {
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
    pub(super) fn mix(self) -> (f32, f32) {
        let factor = unit_or(self.factor, 0.0);
        (1.0 + (unit_or(self.min_gain, 1.0) - 1.0) * factor, factor)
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
    pub(super) fn new(
        global: Option<&GlobalTransform2d>,
        position: Option<&AudioPosition2d>,
    ) -> Option<Self> {
        Some(Self {
            position: world_position(global, position)?,
            right: global
                .and_then(|pose| pose.affine().matrix2.x_axis.try_normalize())
                .unwrap_or(Vec2::X),
        })
    }
}

#[derive(Clone, Copy)]
pub(super) struct ListenerPose3d {
    position: Vec3,
    right: Vec3,
}

impl ListenerPose3d {
    pub(super) fn from_global(global: &GlobalTransform3d) -> Option<Self> {
        let position = global.translation();
        let right = Vec3::from(global.affine().matrix3.x_axis).try_normalize()?;
        position.is_finite().then_some(Self { position, right })
    }
}

#[derive(Clone, Copy)]
pub(super) struct SpatialMix {
    pub(super) gain: f32,
    pub(super) pan: f32,
}

impl SpatialMix {
    pub(super) const CENTER: Self = Self {
        gain: 1.0,
        pan: 0.0,
    };
    const SILENT: Self = Self {
        gain: 0.0,
        pan: 0.0,
    };

    pub(super) fn spatial_2d(
        spatial: SpatialAudio,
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
        }
    }

    pub(super) fn spatial_3d(
        spatial: SpatialAudio3d,
        attenuation: AudioAttenuation,
        cone: Option<&AudioCone3d>,
        emitter: Option<&GlobalTransform3d>,
        listener: Option<ListenerPose3d>,
    ) -> Self {
        let (Some(emitter), Some(listener)) = (emitter, listener) else {
            return Self::SILENT;
        };
        let offset = emitter.translation() - listener.position;
        let distance = offset.x.hypot(offset.y).hypot(offset.z);
        if !distance.is_finite() {
            return Self::SILENT;
        }
        let mut gain = attenuation
            .model
            .gain(distance, spatial.min_distance, spatial.max_distance);
        let mut pan = 0.0;
        if distance > 0.0 {
            let direction = offset / distance;
            pan = listener.right.dot(direction).clamp(-1.0, 1.0);
            if let Some(cone) = cone {
                gain *= cone.gain(emitter, -direction);
            }
        }
        Self { gain, pan }
    }
}

pub(super) fn world_position(
    global: Option<&GlobalTransform2d>,
    position: Option<&AudioPosition2d>,
) -> Option<Vec2> {
    global
        .map(GlobalTransform2d::translation)
        .or_else(|| position.map(|position| position.0))
        .filter(|position| position.is_finite())
}
