use crate::RenderLayers;
#[cfg(any(
    feature = "authoring",
    feature = "cooked",
    feature = "runtime",
    feature = "serde"
))]
use nara_asset::NpakEntryKind;
use nara_asset::{AssetSlot, image::ImageAsset};
use nara_core::{Color, Vec2};
use nara_ecs::Component;
use nara_reflect::{
    ComponentCodecError, ComponentValue, ComponentValueRef, ComponentValueShape, Schema,
    SchemaValue,
};
#[cfg(any(
    feature = "authoring",
    feature = "cooked",
    feature = "runtime",
    feature = "serde"
))]
use nara_scene::components::{SceneAssetLinkVisitor, SceneAssetLinks};
use nara_scene::spatial::{GlobalTransform, Transform};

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
#[require(Transform)]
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
#[require(Transform)]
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
    pub fn world_direction(self, transform: &GlobalTransform) -> Option<Vec2> {
        if !self.enabled
            || !(0.0..=std::f32::consts::PI).contains(&self.outer_angle)
            || self.outer_angle == 0.0
            || !(0.0..=self.outer_angle).contains(&self.inner_angle)
        {
            return None;
        }
        let (_, x, y, _) = transform.affine_2d_axes();
        let direction = (x * self.direction.x + y * self.direction.y).as_dvec2();
        Some(direction.try_normalize()?.as_vec2())
    }

    /// Emits world-space segments for the cone's sides, outer arc, and inner angle.
    pub fn outline(self, transform: &GlobalTransform, mut line: impl FnMut(Vec2, Vec2)) {
        let Some(direction) = self.world_direction(transform) else {
            return;
        };
        let (origin, radius) = (transform.translation().truncate(), self.radius);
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
#[require(Transform)]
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
    pub fn world_direction(self, transform: &GlobalTransform) -> Option<Vec2> {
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
        let (_, x, y, _) = transform.affine_2d_axes();
        (x * self.direction.x + y * self.direction.y)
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
#[require(Transform)]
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

/// How a light combines its contribution with the accumulated illumination.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, SchemaValue)]
pub enum LightBlendMode2d {
    #[default]
    #[schema(discriminant = 0)]
    Add = 0,
    #[schema(discriminant = 1)]
    Subtract = 1,
    #[schema(discriminant = 2)]
    Mix = 2,
}

/// An optional channel of a receiver's linear mask map.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, SchemaValue)]
pub enum LightMaskChannel2d {
    #[default]
    #[schema(discriminant = 0)]
    None = 0,
    #[schema(discriminant = 1)]
    R = 1,
    #[schema(discriminant = 2)]
    G = 2,
    #[schema(discriminant = 3)]
    B = 3,
    #[schema(discriminant = 4)]
    A = 4,
}

/// Inclusive range of final painter Z values accepted by a light.
#[derive(Debug, Default, Clone, Copy, PartialEq, SchemaValue)]
pub struct LightZRange2d {
    #[schema(default)]
    pub min: f32,
    #[schema(default)]
    pub max: f32,
}

/// Receiver selection, caster selection, and blend settings for a local or directional light.
#[derive(Debug, Clone, Copy, PartialEq, Component, Schema)]
#[schema(
    id = "nara.LightInfluence2d",
    version = 1,
    group = "Lighting",
    default,
    authoring_initial,
    validate = Self::validate_schema
)]
pub struct LightInfluence2d {
    /// Affects receivers with at least one matching bit.
    pub light_mask: u32,
    /// Considers casters with at least one matching bit.
    pub shadow_cull_mask: u32,
    pub z_range: Option<LightZRange2d>,
    pub blend_mode: LightBlendMode2d,
    /// Blend weight for the Mix operator.
    #[schema(range(min_inclusive = 0.0, max_inclusive = 1.0))]
    pub mix_weight: f32,
    /// Lower orders blend first. Ties are resolved by entity ID and light kind.
    pub order: i32,
    pub mask_channel: LightMaskChannel2d,
}

impl Default for LightInfluence2d {
    fn default() -> Self {
        Self {
            light_mask: u32::MAX,
            shadow_cull_mask: u32::MAX,
            z_range: None,
            blend_mode: LightBlendMode2d::Add,
            mix_weight: 1.0,
            order: 0,
            mask_channel: LightMaskChannel2d::None,
        }
    }
}

impl LightInfluence2d {
    fn validate_schema(&self) -> Result<(), ComponentCodecError> {
        if let Some(range) = self.z_range
            && (!range.min.is_finite() || !range.max.is_finite() || range.min > range.max)
        {
            return Err(ComponentCodecError::invalid_field(
                "z_range",
                "finite bounds with min <= max",
            ));
        }
        Ok(())
    }
}

/// Per-draw receiver settings, independent of camera render layers.
#[derive(Debug, Clone, Copy, PartialEq, Component, Schema)]
#[schema(
    id = "nara.LightReceiver2d",
    version = 1,
    group = "Lighting",
    default,
    authoring_initial
)]
pub struct LightReceiver2d {
    /// Receiver bits matched against the light's influence mask.
    pub light_mask: u32,
    pub receives_shadows: bool,
    /// Physical height relative to the lighting plane, independent of painter Z.
    pub height: f32,
}

impl Default for LightReceiver2d {
    fn default() -> Self {
        Self {
            light_mask: 1,
            receives_shadows: true,
            height: 0.0,
        }
    }
}

/// Whether a caster occludes receivers on its own entity.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, SchemaValue)]
pub enum SelfShadow2d {
    #[default]
    #[schema(discriminant = 0)]
    Cast = 0,
    #[schema(discriminant = 1)]
    ExcludeOwner = 1,
}

/// Filtering and geometry settings for a rectangle, polygon, or tilemap caster.
#[derive(Debug, Clone, Copy, PartialEq, Component, Schema)]
#[schema(
    id = "nara.LightOccluderOptions2d",
    version = 1,
    group = "Lighting",
    default,
    authoring_initial,
    validate = Self::validate_schema
)]
pub struct LightOccluderOptions2d {
    pub occluder_mask: u32,
    pub self_shadow: SelfShadow2d,
    /// Scale about the authored contour's local AABB center. Tilemap runs use full coverage.
    #[schema(range(min_exclusive = 0.0, max_inclusive = 1.0))]
    pub trim_scale: f32,
    /// Height above the lighting plane. None gives a blocker of unbounded height.
    pub top: Option<f32>,
}

impl Default for LightOccluderOptions2d {
    fn default() -> Self {
        Self {
            occluder_mask: 1,
            self_shadow: SelfShadow2d::Cast,
            trim_scale: 1.0,
            top: None,
        }
    }
}

impl LightOccluderOptions2d {
    fn validate_schema(&self) -> Result<(), ComponentCodecError> {
        validate_optional_height(self.top, "top")
    }
}

fn validate_optional_height(height: Option<f32>, field: &str) -> Result<(), ComponentCodecError> {
    if height.is_some_and(|height| !height.is_finite() || height < 0.0) {
        return Err(ComponentCodecError::invalid_field(
            field,
            "a nonnegative finite height",
        ));
    }
    Ok(())
}

/// Height, falloff, and cookie projection for a point or spot light.
#[derive(Debug, Clone, PartialEq, Component, Schema)]
#[schema(
    id = "nara.LocalLightOptics2d",
    version = 1,
    group = "Lighting",
    default,
    authoring_initial,
    validate = Self::validate_schema
)]
pub struct LocalLightOptics2d {
    /// Height above the lighting plane. None uses 0.2 times the light radius.
    pub height: Option<f32>,
    #[schema(range(min_inclusive = 0.25, max_inclusive = 16.0))]
    pub falloff_exponent: f32,
    /// Projected image with linear RGB filtering and alpha coverage.
    pub cookie: Option<AssetSlot<ImageAsset>>,
    /// Negative scale mirrors the corresponding cookie axis.
    pub cookie_uv_scale: Vec2,
    pub cookie_uv_offset: Vec2,
}

impl Default for LocalLightOptics2d {
    fn default() -> Self {
        Self {
            height: None,
            falloff_exponent: 2.0,
            cookie: None,
            cookie_uv_scale: Vec2::ONE,
            cookie_uv_offset: Vec2::ZERO,
        }
    }
}

impl LocalLightOptics2d {
    fn validate_schema(&self) -> Result<(), ComponentCodecError> {
        validate_optional_height(self.height, "height")?;
        if !self.cookie_uv_scale.is_finite() || self.cookie_uv_scale.cmpeq(Vec2::ZERO).any() {
            return Err(ComponentCodecError::invalid_field(
                "cookie_uv_scale",
                "finite nonzero scale on both axes",
            ));
        }
        Ok(())
    }
}

/// Surface inputs for sprites, tilemaps, and meshes receiving 2D lighting.
#[derive(Debug, Clone, PartialEq, Component, Schema)]
#[schema(
    id = "nara.LightSurface2d",
    version = 1,
    group = "Lighting",
    default,
    authoring_initial
)]
pub struct LightSurface2d {
    /// Overrides the sprite normal map even while pending. None inherits the sprite map.
    pub normal_map: Option<AssetSlot<ImageAsset>>,
    #[schema(range(min_inclusive = 0.0))]
    pub normal_scale: f32,
    pub specular: Color,
    #[schema(range(min_inclusive = 0.0, max_inclusive = 1.0))]
    pub roughness: f32,
    /// Linear RGB multiplies specular color. Alpha scales roughness before clamping to [0.05, 1].
    pub specular_roughness_map: Option<AssetSlot<ImageAsset>>,
    /// Linear RGBA used to mask individual light contributions or emission.
    pub mask_map: Option<AssetSlot<ImageAsset>>,
}

impl Default for LightSurface2d {
    fn default() -> Self {
        Self {
            normal_map: None,
            normal_scale: 1.0,
            specular: Color::BLACK,
            roughness: 0.5,
            specular_roughness_map: None,
            mask_map: None,
        }
    }
}

#[cfg(any(
    feature = "authoring",
    feature = "cooked",
    feature = "runtime",
    feature = "serde"
))]
fn visit_lighting_images<'a>(
    slots: impl IntoIterator<Item = (&'static str, &'a Option<AssetSlot<ImageAsset>>)>,
    visit: &mut SceneAssetLinkVisitor<'_>,
) {
    for (field, slot) in slots {
        if let Some(product) = slot.as_ref().and_then(AssetSlot::product_ref) {
            visit(field, product, NpakEntryKind::Image);
        }
    }
}

#[cfg(any(
    feature = "authoring",
    feature = "cooked",
    feature = "runtime",
    feature = "serde"
))]
impl SceneAssetLinks for LocalLightOptics2d {
    fn visit_asset_links(&self, visit: &mut SceneAssetLinkVisitor<'_>) {
        visit_lighting_images([("cookie", &self.cookie)], visit);
    }
}

#[cfg(any(
    feature = "authoring",
    feature = "cooked",
    feature = "runtime",
    feature = "serde"
))]
impl SceneAssetLinks for LightSurface2d {
    fn visit_asset_links(&self, visit: &mut SceneAssetLinkVisitor<'_>) {
        visit_lighting_images(
            [
                ("normal_map", &self.normal_map),
                ("specular_roughness_map", &self.specular_roughness_map),
                ("mask_map", &self.mask_map),
            ],
            visit,
        );
    }
}

/// HDR emission modulated by draw coverage and an optional surface mask channel.
#[derive(Debug, Clone, Copy, PartialEq, Component, Schema)]
#[schema(
    id = "nara.Emissive2d",
    version = 1,
    group = "Lighting",
    default,
    authoring_initial
)]
pub struct Emissive2d {
    pub color: Color,
    #[schema(range(min_inclusive = 0.0))]
    pub intensity: f32,
    pub mask_channel: LightMaskChannel2d,
    /// Multiplier applied to emitted radiance for indirect lighting.
    #[schema(range(min_inclusive = 0.0))]
    pub gi_strength: f32,
}

impl Default for Emissive2d {
    fn default() -> Self {
        Self {
            color: Color::WHITE,
            intensity: 0.0,
            mask_channel: LightMaskChannel2d::None,
            gi_strength: 1.0,
        }
    }
}

/// World-space sampling of 2D illumination.
#[derive(Debug, Default, Clone, Copy, PartialEq, SchemaValue)]
pub enum LightingSnap2d {
    #[default]
    #[schema(discriminant = 0)]
    Continuous,
    /// Sample lighting at the center of the world cell that contains the fragment.
    #[schema(discriminant = 1)]
    WorldTexel {
        #[schema(default = 1.0, range(min_exclusive = 0.0))]
        size: f32,
        #[schema(default)]
        origin: Vec2,
    },
}

/// Multisample resolve requested by a 2D camera.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, SchemaValue)]
pub enum Msaa2d {
    #[default]
    #[schema(discriminant = 0)]
    Off = 0,
    #[schema(discriminant = 1)]
    X4 = 1,
}

/// Camera companion controlling lighting grid snap and multisample resolve.
#[derive(Debug, Default, Clone, Copy, PartialEq, Component, Schema)]
#[schema(
    id = "nara.LightingRaster2d",
    version = 1,
    group = "Lighting",
    default,
    authoring_initial
)]
pub struct LightingRaster2d {
    pub snap: LightingSnap2d,
    pub msaa: Msaa2d,
}

/// Optical properties of a caster used by direct and indirect lighting.
#[derive(Debug, Clone, Copy, PartialEq, Component, Schema)]
#[schema(
    id = "nara.LightTransmittance2d",
    version = 1,
    group = "Lighting",
    default,
    authoring_initial
)]
pub struct LightTransmittance2d {
    /// Blends white transmission toward the tint at the reference thickness.
    #[schema(range(min_inclusive = 0.0, max_inclusive = 1.0))]
    pub opacity: f32,
    /// Linear RGB transmission tint, clamped to [0, 1] during lighting evaluation.
    pub tint: Color,
    /// World-space thickness at which the authored transmission fraction applies.
    #[schema(range(min_exclusive = 0.0))]
    pub reference_thickness: f32,
}

impl Default for LightTransmittance2d {
    fn default() -> Self {
        Self {
            opacity: 1.0,
            tint: Color::BLACK,
            reference_thickness: 1.0,
        }
    }
}

/// Enables runtime shadow contours from a tilemap's solid collision cells.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Component, Schema)]
#[schema(
    id = "nara.TilemapOccluderSource2d",
    version = 1,
    group = "Lighting",
    default,
    authoring_initial
)]
pub struct TilemapOccluderSource2d;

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
