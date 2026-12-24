use nara_asset::{AssetSlot, image::ImageAsset};
use nara_core::{Color, LinearRgb, Vec2, Vec3};
use nara_ecs::Component;
use nara_render_data::RenderLayers;
use nara_scene::spatial::Transform;
use nara_sprite_anim::TextureRegion;

/// Orientation of the visible card. The local front is +Z and up is +Y.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub enum Sprite3dFacingMode {
    Fixed,
    #[default]
    CylindricalY,
    Spherical,
    /// Fraction of camera elevation applied to the card, from upright to fully facing.
    TiltedCylindrical {
        pitch_compensation: f32,
    },
}

#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub enum Sprite3dShadowPolicy {
    None,
    /// Cast from the entity's XY plane independently of camera orientation.
    FollowTransform,
    #[default]
    FaceLight,
    /// An upright, light-facing card with its foot at the given local height.
    ShadowProxy {
        size: Vec2,
        y_offset: f32,
    },
}

/// Alpha-tested sprite in world space. Size and pivot describe the untrimmed canvas.
#[derive(Component, Clone, Debug)]
#[require(Transform)]
pub struct Sprite3d {
    pub image: AssetSlot<ImageAsset>,
    /// Linear tangent-space RGB, sharing the albedo atlas layout.
    pub normal_map: Option<AssetSlot<ImageAsset>>,
    /// Full canvas dimensions in world units at unit transform scale.
    pub size: Vec2,
    /// Y-up normalized anchor relative to canvas center. Bottom center is (0, -0.5).
    pub pivot: Vec2,
    pub uv_rect: TextureRegion,
    /// Extra Y-up offset in fractions of the original canvas, mirrored with the image.
    pub trim_offset: Vec2,
    pub flip_x: bool,
    pub flip_y: bool,
    pub tint: Color,
    /// Linear white hit flash, from zero (off) to one (solid white).
    pub flash_white: f32,
    /// Alpha zero disables the four-neighbor outline.
    pub outline_color: Color,
    pub outline_width_texels: f32,
    pub alpha_cutoff: f32,
    pub facing_mode: Sprite3dFacingMode,
    /// Blend the shading normal toward world +Y for overhead lighting.
    pub normal_bend: f32,
    /// Wrap amount for diffuse light near the terminator, in 0..=1.
    pub wrap_diffuse: f32,
    pub rim_color: LinearRgb,
    pub rim_strength: f32,
    /// Temporal history rejection weight for covered pixels.
    pub reactive_strength: f32,
    /// Limit magnified texel transitions to one screen pixel.
    pub sharp_bilinear: bool,
    pub shadow_policy: Sprite3dShadowPolicy,
    pub cast_local_shadows: bool,
    pub receive_shadows: bool,
    /// An explicit RenderLayers component on the entity overrides this mask.
    pub render_layers: RenderLayers,
    pub double_sided: bool,
}

impl Sprite3d {
    #[must_use]
    pub fn new(image: impl Into<AssetSlot<ImageAsset>>) -> Self {
        Self {
            image: image.into(),
            normal_map: None,
            size: Vec2::ONE,
            pivot: Vec2::new(0., -0.5),
            uv_rect: TextureRegion::FULL,
            trim_offset: Vec2::ZERO,
            flip_x: false,
            flip_y: false,
            tint: Color::WHITE,
            flash_white: 0.,
            outline_color: Color {
                a: 0.,
                ..Color::BLACK
            },
            outline_width_texels: 1.,
            alpha_cutoff: 0.5,
            facing_mode: Default::default(),
            normal_bend: 0.,
            wrap_diffuse: 0.,
            rim_color: LinearRgb::WHITE,
            rim_strength: 0.,
            reactive_strength: 0.85,
            sharp_bilinear: true,
            shadow_policy: Default::default(),
            cast_local_shadows: true,
            receive_shadows: true,
            render_layers: Default::default(),
            double_sided: true,
        }
    }
    #[must_use]
    pub fn with_normal_map(mut self, image: impl Into<AssetSlot<ImageAsset>>) -> Self {
        self.normal_map = Some(image.into());
        self
    }
    #[must_use]
    pub fn with_outline(mut self, color: Color, width_texels: f32) -> Self {
        self.outline_color = color;
        self.outline_width_texels = width_texels;
        self
    }
    #[must_use]
    pub fn with_rim(mut self, color: LinearRgb, strength: f32) -> Self {
        self.rim_color = color;
        self.rim_strength = strength;
        self
    }
    #[must_use]
    pub fn with_size(mut self, value: Vec2) -> Self {
        self.size = value;
        self
    }
    #[must_use]
    pub fn with_pivot(mut self, value: Vec2) -> Self {
        self.pivot = value;
        self
    }
    #[must_use]
    pub fn with_uv_rect(mut self, value: TextureRegion) -> Self {
        self.uv_rect = value;
        self
    }
    #[must_use]
    pub fn with_facing_mode(mut self, value: Sprite3dFacingMode) -> Self {
        self.facing_mode = value;
        self
    }
    #[must_use]
    pub fn with_shadow_policy(mut self, value: Sprite3dShadowPolicy) -> Self {
        self.shadow_policy = value;
        self
    }
    #[must_use]
    pub fn with_tint(mut self, value: Color) -> Self {
        self.tint = value;
        self
    }
    #[must_use]
    pub fn with_render_layers(mut self, value: RenderLayers) -> Self {
        self.render_layers = value;
        self
    }
    #[must_use]
    pub fn with_alpha_cutoff(mut self, value: f32) -> Self {
        self.alpha_cutoff = value;
        self
    }
    #[must_use]
    pub fn with_flip_x(mut self, value: bool) -> Self {
        self.flip_x = value;
        self
    }
    #[must_use]
    pub fn with_flip_y(mut self, value: bool) -> Self {
        self.flip_y = value;
        self
    }
    #[must_use]
    pub fn with_normal_bend(mut self, value: f32) -> Self {
        self.normal_bend = value;
        self
    }
    #[must_use]
    pub fn with_wrap_diffuse(mut self, value: f32) -> Self {
        self.wrap_diffuse = value;
        self
    }
    #[must_use]
    pub fn with_reactive_strength(mut self, value: f32) -> Self {
        self.reactive_strength = value;
        self
    }
    #[must_use]
    pub fn with_flash_white(mut self, value: f32) -> Self {
        self.flash_white = value;
        self
    }
    #[must_use]
    pub fn with_sharp_bilinear(mut self, value: bool) -> Self {
        self.sharp_bilinear = value;
        self
    }
    #[must_use]
    pub fn with_cast_local_shadows(mut self, value: bool) -> Self {
        self.cast_local_shadows = value;
        self
    }
    #[must_use]
    pub fn with_receive_shadows(mut self, value: bool) -> Self {
        self.receive_shadows = value;
        self
    }
    #[must_use]
    pub fn with_double_sided(mut self, value: bool) -> Self {
        self.double_sided = value;
        self
    }
    #[must_use]
    pub fn with_trim_offset(mut self, value: Vec2) -> Self {
        self.trim_offset = value;
        self
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Sprite3dDirectionMode {
    #[default]
    FourWay,
    EightWay,
}

/// Y-up offset from the center of the visible quad, in fractions of its full extent.
#[derive(Debug, Clone, PartialEq)]
pub struct Sprite3dSocket {
    pub name: String,
    pub offset: Vec2,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Sprite3dSlice {
    /// Region inside the active animation frame, or absolute UVs without animation.
    pub uv_rect: TextureRegion,
    pub flip_x: bool,
    pub sockets: Vec<Sprite3dSocket>,
}
impl Sprite3dSlice {
    pub fn new(uv_rect: TextureRegion) -> Self {
        Self {
            uv_rect,
            flip_x: false,
            sockets: Vec::new(),
        }
    }
}

/// Slots start at the front and rotate around +Y (from +Z toward +X).
#[derive(Debug, Clone, Component, Default)]
pub struct Sprite3dDirectionalSet {
    /// World direction. Zero follows the entity's local +Z axis.
    pub logical_facing: Vec3,
    pub mode: Sprite3dDirectionMode,
    /// Missing slots use the sprite's original region and animation.
    pub slices: Vec<Sprite3dSlice>,
}

#[derive(Debug, Clone, Copy)]
pub struct ResolvedSprite3dDirection<'a> {
    pub index: usize,
    pub slice: Option<&'a Sprite3dSlice>,
}
