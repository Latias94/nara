use nara_core::Color;
use nara_ecs::Component;
use nara_reflect::Schema;

use crate::spatial::Transform;

use nara_reflect::ComponentCodecError;
use std::f32::consts::{FRAC_PI_3, PI};
#[derive(nara_reflect::SchemaValue, Clone, Copy, Debug, PartialEq)]
pub enum CameraKind {
    #[schema(discriminant = 0)]
    Flat2d,
    #[schema(discriminant = 1)]
    Pbr3d,
}
#[derive(nara_reflect::SchemaValue, Clone, Copy, Debug, PartialEq)]
pub enum CameraShadingSource {
    #[schema(discriminant = 0)]
    Lit,
    #[schema(discriminant = 1)]
    Unlit,
    #[schema(discriminant = 2)]
    Normals,
    #[schema(discriminant = 3)]
    AmbientOcclusion,
    #[schema(discriminant = 4)]
    Wireframe,
}
#[derive(nara_reflect::SchemaValue, Clone, Copy, Debug, PartialEq)]
pub struct RasterRect {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}
#[derive(nara_reflect::SchemaValue, Clone, Copy, Debug, PartialEq)]
pub struct UnitRect {
    pub left: f32,
    pub top: f32,
    pub right: f32,
    pub bottom: f32,
}
#[derive(nara_reflect::SchemaValue, Clone, Copy, Debug, PartialEq)]
pub struct PixelCanvasSource {
    pub width: u32,
    pub height: u32,
    pub integer_scaling: bool,
    pub pixel_snap: bool,
    pub nearest_sampling: bool,
}
#[derive(Component, Schema, Debug, Clone, Copy, PartialEq)]
#[require(Transform)]
#[schema(
    crate = "nara_reflect",
    id = "nara.Camera",
    version = 1,
    default,
    authoring_initial, validate=Self::validate_schema,
    component_capabilities(scene, inspect, edit),
    field_capabilities(scene, inspect, edit)
)]
pub struct CameraSource {
    pub enabled: bool,
    pub viewport: Option<RasterRect>,
    pub normalized_viewport: Option<UnitRect>,
    pub clear_color: Option<Color>,
    pub viewport_clear: bool,
    pub order: i32,
    pub render_layers: Option<u64>,
    pub pipeline: CameraKind,
    pub orthographic_height: Option<f32>,
    pub zoom: f32,
    pub fov_y: f32,
    pub near: f32,
    pub far: Option<f32>,
    pub pixel_art: Option<PixelCanvasSource>,
    pub parallax: bool,
    pub aspect_ratio: Option<f32>,
    pub msaa_4x: bool,
    pub shading: CameraShadingSource,
    pub exposure: f32,
}
impl Default for PixelCanvasSource {
    fn default() -> Self {
        Self {
            width: 320,
            height: 180,
            integer_scaling: true,
            pixel_snap: true,
            nearest_sampling: true,
        }
    }
}
impl Default for CameraSource {
    fn default() -> Self {
        Self::flat_2d()
    }
}
impl CameraSource {
    pub const fn flat_2d() -> Self {
        Self {
            enabled: true,
            viewport: None,
            normalized_viewport: None,
            clear_color: None,
            viewport_clear: false,
            order: 0,
            render_layers: None,
            pipeline: CameraKind::Flat2d,
            orthographic_height: None,
            zoom: 1.,
            fov_y: FRAC_PI_3,
            near: 0.1,
            far: None,
            pixel_art: None,
            parallax: true,
            aspect_ratio: None,
            msaa_4x: false,
            shading: CameraShadingSource::Lit,
            exposure: 0.,
        }
    }
    pub const fn pbr_3d() -> Self {
        Self {
            pipeline: CameraKind::Pbr3d,
            ..Self::flat_2d()
        }
    }
    pub fn effective_layers(&self, input: Option<u64>) -> u64 {
        self.render_layers.or(input).unwrap_or(1)
    }
    pub fn height(&self) -> Option<f32> {
        self.orthographic_height.or_else(|| {
            (self.pipeline == CameraKind::Flat2d)
                .then(|| self.pixel_art.map_or(720., |v| v.height as f32))
        })
    }
    pub fn validate(&self) -> Result<(), ComponentCodecError> {
        self.validate_schema()
    }
    fn validate_schema(&self) -> Result<(), ComponentCodecError> {
        let check = |ok, field| {
            if ok {
                Ok(())
            } else {
                Err(ComponentCodecError::invalid_field(
                    field,
                    "valid camera configuration",
                ))
            }
        };
        let positive = |v: f32| v.is_finite() && v > 0.;
        check(
            self.viewport.is_none_or(|v| {
                self.normalized_viewport.is_none()
                    && v.width > 0
                    && v.height > 0
                    && v.x.checked_add(v.width).is_some()
                    && v.y.checked_add(v.height).is_some()
            }),
            "viewport",
        )?;
        check(
            self.normalized_viewport.is_none_or(|v| {
                0. <= v.left
                    && v.left < v.right
                    && v.right <= 1.
                    && 0. <= v.top
                    && v.top < v.bottom
                    && v.bottom <= 1.
            }),
            "normalized_viewport",
        )?;
        check(
            self.clear_color
                .is_none_or(|c| [c.r, c.g, c.b, c.a].into_iter().all(f32::is_finite)),
            "clear_color",
        )?;
        check(
            self.pixel_art.is_none_or(|p| p.width > 0 && p.height > 0),
            "pixel_art",
        )?;
        check(self.aspect_ratio.is_none_or(positive), "aspect_ratio")?;
        check(self.exposure.is_finite(), "exposure")?;
        check(
            self.fov_y.is_normal() && self.fov_y > 0. && self.fov_y < PI,
            "fov_y",
        )?;
        match self.pipeline {
            CameraKind::Flat2d => check(
                self.fov_y == FRAC_PI_3
                    && self.aspect_ratio.is_none()
                    && !self.msaa_4x
                    && self.shading == CameraShadingSource::Lit
                    && self.exposure == 0.,
                "pipeline",
            )?,
            CameraKind::Pbr3d => check(self.parallax && self.pixel_art.is_none(), "pipeline")?,
        }
        if let Some(h) = self.height() {
            check(
                positive(h) && positive(self.zoom) && positive(h / self.zoom),
                "orthographic_height",
            )?;
            let far = self.far.unwrap_or(1000.);
            check(
                self.near >= 0. && far.is_finite() && far > self.near,
                "near",
            )?;
            let half = h / self.zoom * 0.5;
            let width = half * self.aspect_ratio.unwrap_or(1.);
            let matrix = nara_core::camera::rh::proj::directx::orthographic(
                -width, width, -half, half, far, self.near,
            );
            check(
                positive(half)
                    && positive(width)
                    && matrix.is_finite()
                    && matrix.x_axis.x != 0.
                    && matrix.y_axis.y != 0.,
                "orthographic_height",
            )
        } else {
            check(self.zoom == 1., "zoom")?;
            check(
                positive(self.near) && self.far.is_none_or(|v| v.is_finite() && v > self.near),
                "near",
            )?;
            let aspect = self.aspect_ratio.unwrap_or(1.);
            let matrix = nara_core::camera::rh::proj::directx::perspective_infinite_reverse(
                self.fov_y, aspect, self.near,
            );
            check(
                matrix.is_finite() && matrix.x_axis.x != 0. && matrix.y_axis.y != 0.,
                "fov_y",
            )?;
            check(
                self.far.is_none_or(|far| {
                    let near = f64::from(self.near);
                    let far = f64::from(far);
                    ((far * (near / (far - near))) as f32).is_finite()
                }),
                "far",
            )
        }
    }
}
