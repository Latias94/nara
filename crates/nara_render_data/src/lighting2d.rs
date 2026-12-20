use crate::RenderLayers;
use nara_core::{Color, Vec2};
use nara_ecs::Component;
use nara_reflect::{
    ComponentCodecError, ComponentValue, ComponentValueRef, ComponentValueShape, Schema,
    SchemaValue,
};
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

/// Parallel rays with uniform radiance across the view. Zero intensity disables the light.
#[derive(Debug, Clone, Copy, PartialEq, Component, Schema)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[schema(
    id = "nara.DirectionalLight2d",
    version = 1,
    group = "Lighting",
    default,
    authoring_initial
)]
#[require(Transform2d)]
pub struct DirectionalLight2d {
    pub color: Color,
    pub intensity: f32,
    /// Local direction of ray travel, transformed like a spotlight's cone axis.
    pub direction: Vec2,
    /// Angle of the source above the XY plane in radians, from zero to pi/2.
    pub elevation: f32,
    /// Maximum planar shadow ray length in world units within the view's shadow field.
    pub shadow_distance: f32,
    /// Emitter half-angle in radians in [0, pi/2). Zero gives hard shadows.
    pub angular_radius: f32,
    pub casts_shadows: bool,
    /// When an entity also has RenderLayers, both masks must admit the layer.
    pub render_layers: RenderLayers,
}

impl Default for DirectionalLight2d {
    fn default() -> Self {
        Self {
            color: Color::WHITE,
            intensity: 1.0,
            direction: Vec2::NEG_Y,
            elevation: std::f32::consts::FRAC_PI_4,
            shadow_distance: 128.0,
            angular_radius: 0.0,
            casts_shadows: true,
            render_layers: RenderLayers::DEFAULT,
        }
    }
}

impl DirectionalLight2d {
    render_setters!(
        with_color(color: Color),
        with_intensity(intensity: f32),
        with_direction(direction: Vec2),
        with_elevation(elevation: f32),
        with_shadow_distance(shadow_distance: f32),
        with_angular_radius(angular_radius: f32),
        with_cast_shadows(casts_shadows: bool),
        with_render_layers(render_layers: RenderLayers),
    );

    /// Returns the normalized ray direction for a valid, enabled light.
    #[must_use]
    pub fn world_direction(self, transform: &GlobalTransform2d) -> Option<Vec2> {
        use std::f32::consts::FRAC_PI_2;
        if ![
            self.color.r,
            self.color.g,
            self.color.b,
            self.color.a,
            self.intensity,
            self.shadow_distance,
        ]
        .into_iter()
        .all(f32::is_finite)
            || self.intensity <= 0.0
            || self.shadow_distance < 0.0
            || !(0.0..=FRAC_PI_2).contains(&self.elevation)
            || !(0.0..FRAC_PI_2).contains(&self.angular_radius)
        {
            return None;
        }
        transform
            .affine()
            .transform_vector2(self.direction)
            .as_dvec2()
            .try_normalize()
            .map(|v| v.as_vec2())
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

/// Shadow settings shared by the point and spot lights on an entity.
#[derive(Debug, Clone, Copy, PartialEq, Component, Schema)]
#[schema(
    id = "nara.LightShadow2d",
    version = 1,
    group = "Lighting",
    default,
    authoring_initial
)]
pub struct LightShadow2d {
    pub casts_shadows: bool,
    /// Radius of the emitter in world units. Zero produces hard shadows.
    pub source_radius: f32,
}

impl Default for LightShadow2d {
    fn default() -> Self {
        Self {
            casts_shadows: true,
            source_radius: 0.0,
        }
    }
}

impl LightShadow2d {
    #[must_use]
    pub const fn with_cast_shadows(mut self, enabled: bool) -> Self {
        self.casts_shadows = enabled;
        self
    }

    render_setters!(with_source_radius(source_radius: f32));
}

/// Geometry for a [`LightOccluder2d`]. Rectangles use the authored half extents.
/// Polygon vertices are local to the entity, and the final edge closes the polygon.
#[derive(Debug, Default, Clone, PartialEq, Component, Schema)]
#[schema(
    id = "nara.LightOccluderShape2d",
    version = 1,
    group = "Lighting",
    default,
    authoring_initial
)]
#[require(LightOccluder2d)]
pub enum LightOccluderShape2d {
    #[default]
    #[schema(discriminant = 0)]
    Rect,
    #[schema(discriminant = 1)]
    Polygon(OccluderPolygon2d),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("a 2D occluder polygon must be simple, finite, and have 3 to 64 vertices")]
pub struct InvalidOccluderPolygon;

impl LightOccluderShape2d {
    /// Accepts a simple concave or convex polygon in either winding order.
    pub fn polygon(mut vertices: Vec<Vec2>) -> Result<Self, InvalidOccluderPolygon> {
        if vertices.len() >= 4 && vertices.first() == vertices.last() {
            vertices.pop();
        }
        Ok(Self::Polygon(vertices.try_into()?))
    }

    pub const MAX_VERTICES: usize = 64;

    /// Tests the open vertex list stored by `Polygon`, including after scene edits.
    #[must_use]
    pub fn valid_polygon(points: &[Vec2]) -> bool {
        if !(3..=Self::MAX_VERTICES).contains(&points.len())
            || points.iter().any(|point| !point.is_finite())
        {
            return false;
        }
        let origin = points[0].as_dvec2();
        let point = |index: usize| points[index % points.len()].as_dvec2() - origin;
        let mut area = 0.0;
        for i in 0..points.len() {
            let (a, b) = (point(i), point(i + 1));
            if a == b {
                return false;
            }
            area += a.perp_dot(b);
            for j in i + 2..points.len() {
                if i == 0 && j + 1 == points.len() {
                    continue;
                }
                let (c, d) = (point(j), point(j + 1));
                if a.min(b).cmple(c.max(d)).all()
                    && c.min(d).cmple(a.max(b)).all()
                    && (b - a).perp_dot(c - a) * (b - a).perp_dot(d - a) <= 0.0
                    && (d - c).perp_dot(a - c) * (d - c).perp_dot(b - c) <= 0.0
                {
                    return false;
                }
            }
        }
        area != 0.0
    }
}

/// Validated open vertex list with the same wire representation as `Vec<Vec2>`.
#[derive(Debug, Clone, PartialEq)]
pub struct OccluderPolygon2d(Vec<Vec2>);

impl OccluderPolygon2d {
    #[must_use]
    pub fn as_slice(&self) -> &[Vec2] {
        &self.0
    }
}

impl TryFrom<Vec<Vec2>> for OccluderPolygon2d {
    type Error = InvalidOccluderPolygon;

    fn try_from(vertices: Vec<Vec2>) -> Result<Self, Self::Error> {
        LightOccluderShape2d::valid_polygon(&vertices)
            .then_some(Self(vertices))
            .ok_or(InvalidOccluderPolygon)
    }
}

impl SchemaValue for OccluderPolygon2d {
    const HAS_ASSET_REFERENCES: bool = false;

    fn value_shape() -> Result<ComponentValueShape, ComponentCodecError> {
        Vec::<Vec2>::value_shape()
    }

    fn encode(&self) -> Result<ComponentValue, ComponentCodecError> {
        self.0.encode()
    }

    fn decode(value: ComponentValueRef<'_>, field: &str) -> Result<Self, ComponentCodecError> {
        Vec::<Vec2>::decode(value, field)?.try_into().map_err(|_| {
            ComponentCodecError::invalid_field(field, InvalidOccluderPolygon.to_string())
        })
    }
}

nara_reflect::__schema_postcard_methods! {
    impl nara_reflect::PostcardField for OccluderPolygon2d {
        fn write<S: nara_reflect::__macro_support::postcard_serde::Serializer>(&self, serializer: S, depth: usize, budget: &mut nara_reflect::PostcardElementBudget) -> Result<S::Ok, S::Error> {
            nara_reflect::PostcardField::write(&self.0, serializer, depth, budget)
        }
        fn read<'de, D: nara_reflect::__macro_support::postcard_serde::Deserializer<'de>>(deserializer: D, depth: usize, budget: &mut nara_reflect::PostcardElementBudget) -> Result<Self, D::Error> {
            let vertices = <Vec<Vec2> as nara_reflect::PostcardField>::read(deserializer, depth, budget)?;
            vertices.try_into().map_err(nara_reflect::__macro_support::postcard_serde::de::Error::custom)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn directional_schema_round_trips_layer_mask_and_shadow_settings() {
        let sun = DirectionalLight2d::default()
            .with_render_layers(RenderLayers::layer(63))
            .with_angular_radius(0.1)
            .with_shadow_distance(12.0);
        let value = sun.encode_component().unwrap();
        assert_eq!(
            DirectionalLight2d::decode_component((&value).into()).unwrap(),
            sun
        );
        #[cfg(feature = "cooked")]
        assert_eq!(
            DirectionalLight2d::decode_postcard(&sun.encode_postcard().unwrap()).unwrap(),
            sun
        );
    }
}
