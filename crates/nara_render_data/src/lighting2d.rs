use nara_core::{Color, Vec2};
use nara_ecs::Component;
use nara_reflect::Schema;
use nara_scene::spatial::{GlobalTransform2d, Transform2d};

/// Keeps an entity's draw colors independent of 2D illumination.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Component, Schema)]
#[schema(
    id = "nara.Unlit2d",
    version = 1,
    group = "Lighting",
    authoring_initial
)]
pub struct Unlit2d;

/// An omnidirectional light centered on the entity's propagated position.
#[derive(Debug, Clone, Copy, PartialEq, Component, Schema)]
#[schema(
    id = "nara.PointLight2d",
    version = 1,
    group = "Lighting",
    default,
    authoring_initial
)]
#[require(Transform2d)]
pub struct PointLight2d {
    pub color: Color,
    pub intensity: f32,
    pub radius: f32,
}

impl Default for PointLight2d {
    fn default() -> Self {
        Self {
            color: Color::WHITE,
            intensity: 1.0,
            radius: 128.0,
        }
    }
}

impl PointLight2d {
    #[must_use]
    pub const fn with_color(mut self, color: Color) -> Self {
        self.color = color;
        self
    }

    #[must_use]
    pub const fn with_intensity(mut self, intensity: f32) -> Self {
        self.intensity = intensity;
        self
    }

    #[must_use]
    pub const fn with_radius(mut self, radius: f32) -> Self {
        self.radius = radius;
        self
    }
}

/// A light cone with soft falloff between its inner and outer half-angles.
#[derive(Debug, Clone, Copy, PartialEq, Component, Schema)]
#[schema(
    id = "nara.SpotLight2d",
    version = 1,
    group = "Lighting",
    default,
    authoring_initial
)]
#[require(Transform2d)]
pub struct SpotLight2d {
    pub color: Color,
    pub intensity: f32,
    pub radius: f32,
    pub inner_angle: f32,
    pub outer_angle: f32,
    /// Local direction, transformed and normalized in world space.
    pub direction: Vec2,
    pub enabled: bool,
}

impl Default for SpotLight2d {
    fn default() -> Self {
        Self {
            color: Color::WHITE,
            intensity: 1.0,
            radius: 128.0,
            inner_angle: std::f32::consts::FRAC_PI_6,
            outer_angle: std::f32::consts::FRAC_PI_4,
            direction: Vec2::X,
            enabled: true,
        }
    }
}

impl SpotLight2d {
    #[must_use]
    pub const fn with_color(mut self, color: Color) -> Self {
        self.color = color;
        self
    }

    #[must_use]
    pub const fn with_intensity(mut self, intensity: f32) -> Self {
        self.intensity = intensity;
        self
    }

    #[must_use]
    pub const fn with_radius(mut self, radius: f32) -> Self {
        self.radius = radius;
        self
    }

    /// Sets both cone half-angles in radians.
    #[must_use]
    pub const fn with_angles(mut self, inner: f32, outer: f32) -> Self {
        self.inner_angle = inner;
        self.outer_angle = outer;
        self
    }

    #[must_use]
    pub const fn with_direction(mut self, direction: Vec2) -> Self {
        self.direction = direction;
        self
    }

    #[must_use]
    pub const fn with_enabled(mut self, enabled: bool) -> Self {
        self.enabled = enabled;
        self
    }

    #[must_use]
    pub fn world_direction(self, transform: &GlobalTransform2d) -> Option<Vec2> {
        if !self.enabled
            || !(0.0..=std::f32::consts::PI).contains(&self.outer_angle)
            || self.outer_angle == 0.0
            || !(0.0..=self.outer_angle).contains(&self.inner_angle)
        {
            return None;
        }
        let direction = transform
            .affine()
            .transform_vector2(self.direction)
            .as_dvec2();
        Some(direction.try_normalize()?.as_vec2())
    }

    /// Emits world-space segments for the cone's sides, outer arc, and inner angle.
    pub fn outline(self, transform: &GlobalTransform2d, mut line: impl FnMut(Vec2, Vec2)) {
        let Some(direction) = self.world_direction(transform) else {
            return;
        };
        let (origin, radius) = (transform.translation(), self.radius);
        if !origin.is_finite() || !radius.is_finite() || radius <= 0.0 {
            return;
        }
        let offset = |angle| direction.rotate(Vec2::from_angle(angle)) * radius;
        let outer = self.outer_angle;
        let mut previous = origin + offset(-outer);
        line(origin, previous);
        const SEGMENTS: usize = 24;
        for step in 1..=SEGMENTS {
            let next = origin + offset(outer * (2.0 * step as f32 / SEGMENTS as f32 - 1.0));
            line(previous, next);
            previous = next;
        }
        line(origin, previous);
        let inner = self.inner_angle;
        if inner < outer {
            line(origin, origin + offset(-inner) * 0.6);
            if inner > 0.0 {
                line(origin, origin + offset(inner) * 0.6);
            }
        }
    }
}

/// An axis-aligned shadow blocker computed from a transformed local rectangle.
#[derive(Debug, Clone, Copy, PartialEq, Component, Schema)]
#[schema(
    id = "nara.LightOccluder2d",
    version = 1,
    group = "Lighting",
    default,
    authoring_initial
)]
#[require(Transform2d)]
pub struct LightOccluder2d {
    pub half_extents: Vec2,
}

impl LightOccluder2d {
    /// Creates a centered blocker from its full local size.
    #[must_use]
    pub fn rect(size: Vec2) -> Self {
        Self {
            half_extents: size * 0.5,
        }
    }
}

impl Default for LightOccluder2d {
    fn default() -> Self {
        Self {
            half_extents: Vec2::splat(16.0),
        }
    }
}

/// Ambient illumination on a 2D camera.
#[derive(Debug, Clone, Copy, PartialEq, Component, Schema)]
#[schema(
    id = "nara.Lighting2d",
    version = 1,
    group = "Lighting",
    default,
    authoring_initial
)]
pub struct Lighting2d {
    /// Linear RGB multiplier before local lights are added. White is neutral.
    pub ambient: Color,
}

impl Default for Lighting2d {
    fn default() -> Self {
        Self {
            ambient: Color::WHITE,
        }
    }
}
