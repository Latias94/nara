//! Material recipes, shading modes and time-of-day lighting shared by both passes.

use nara::prelude::*;

/// Visual shading mode selectable at runtime (`1` / `2` / `3`) or via CLI `--style`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToonStyle {
    /// Crisp 3-band anime cel shading with hue-shifted cool shadows and sharp specular.
    AnimeCel = 0,
    /// Stylized comic / Spider-Verse mode with rotated screen-space Ben-Day halftone dots.
    ComicHalftone = 1,
    /// Soft Ghibli-inspired painterly ramp with gentle transitions and warm bounce light.
    SoftGhibli = 2,
}

impl ToonStyle {
    pub const fn label(self) -> &'static str {
        match self {
            Self::AnimeCel => "Anime Cel (3-Band Hue-Shifted)",
            Self::ComicHalftone => "Comic Halftone (Ben-Day Screentone)",
            Self::SoftGhibli => "Soft Ghibli (Painterly Ramp)",
        }
    }
}

/// Time-of-day atmospheric lighting preset (`T` key or CLI `--preset`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TimeOfDay {
    Noon = 0,
    Sunset = 1,
    Night = 2,
}

impl TimeOfDay {
    pub const fn label(self) -> &'static str {
        match self {
            Self::Noon => "Sunlit Noon (Cerulean Sky)",
            Self::Sunset => "Golden Sunset (Vermilion Twilight)",
            Self::Night => "Moonlit Shrine (Lantern Glow)",
        }
    }

    pub const fn next(self) -> Self {
        match self {
            Self::Noon => Self::Sunset,
            Self::Sunset => Self::Night,
            Self::Night => Self::Noon,
        }
    }

    pub fn lighting(self) -> SkyLightingPreset {
        match self {
            Self::Noon => SkyLightingPreset {
                sun_dir: Vec3::new(-0.48, -0.74, -0.46).normalize(),
                sun_color: Vec3::new(1.32, 1.24, 1.05),
                shadow_tint: Vec3::new(0.24, 0.34, 0.68),
                bounce_tint: Vec3::new(0.16, 0.28, 0.14),
                sky_zenith: Vec3::new(0.025, 0.18, 0.72),
                sky_mid: Vec3::new(0.09, 0.44, 0.88),
                sky_horizon: Vec3::new(0.48, 0.76, 0.96),
                cloud_lit: Vec3::new(1.18, 1.15, 1.08),
                cloud_shadow: Vec3::new(0.32, 0.48, 0.78),
                sun_disc_color: Vec3::new(2.6, 2.2, 1.4),
                fog_color: Vec3::new(0.38, 0.68, 0.94),
                fog_density: 0.0085,
                ink_color: Vec3::new(0.018, 0.022, 0.055),
                lantern_scale: 0.35,
                star_strength: 0.0,
            },
            Self::Sunset => SkyLightingPreset {
                sun_dir: Vec3::new(-0.76, -0.30, -0.57).normalize(),
                sun_color: Vec3::new(1.65, 0.72, 0.28),
                shadow_tint: Vec3::new(0.18, 0.10, 0.40),
                bounce_tint: Vec3::new(0.30, 0.11, 0.07),
                sky_zenith: Vec3::new(0.045, 0.032, 0.24),
                sky_mid: Vec3::new(0.46, 0.11, 0.26),
                sky_horizon: Vec3::new(1.32, 0.38, 0.11),
                cloud_lit: Vec3::new(1.55, 0.68, 0.26),
                cloud_shadow: Vec3::new(0.22, 0.09, 0.28),
                sun_disc_color: Vec3::new(3.4, 1.35, 0.35),
                fog_color: Vec3::new(0.74, 0.26, 0.18),
                fog_density: 0.012,
                ink_color: Vec3::new(0.04, 0.014, 0.045),
                lantern_scale: 1.75,
                star_strength: 0.22,
            },
            Self::Night => SkyLightingPreset {
                sun_dir: Vec3::new(0.48, -0.66, -0.58).normalize(),
                sun_color: Vec3::new(0.26, 0.44, 0.92),
                shadow_tint: Vec3::new(0.045, 0.075, 0.22),
                bounce_tint: Vec3::new(0.04, 0.06, 0.13),
                sky_zenith: Vec3::new(0.005, 0.010, 0.042),
                sky_mid: Vec3::new(0.016, 0.034, 0.11),
                sky_horizon: Vec3::new(0.042, 0.075, 0.19),
                cloud_lit: Vec3::new(0.11, 0.18, 0.38),
                cloud_shadow: Vec3::new(0.022, 0.036, 0.095),
                sun_disc_color: Vec3::new(1.75, 2.0, 2.65),
                fog_color: Vec3::new(0.024, 0.048, 0.13),
                fog_density: 0.011,
                ink_color: Vec3::new(0.008, 0.012, 0.035),
                lantern_scale: 3.1,
                star_strength: 1.0,
            },
        }
    }
}

#[derive(Clone, Copy)]
pub struct SkyLightingPreset {
    pub sun_dir: Vec3,
    pub sun_color: Vec3,
    pub shadow_tint: Vec3,
    pub bounce_tint: Vec3,
    pub sky_zenith: Vec3,
    pub sky_mid: Vec3,
    pub sky_horizon: Vec3,
    pub cloud_lit: Vec3,
    pub cloud_shadow: Vec3,
    pub sun_disc_color: Vec3,
    pub fog_color: Vec3,
    pub fog_density: f32,
    pub ink_color: Vec3,
    pub lantern_scale: f32,
    pub star_strength: f32,
}

/// Runtime settings read by both the L4 `ToonShrinePipeline` and L2 `InkCreasePostProcess`.
#[derive(Debug, Clone, Resource)]
pub struct ToonSettings {
    pub style: ToonStyle,
    pub time_of_day: TimeOfDay,
    pub outlines_enabled: bool,
    pub shadows_enabled: bool,
    pub shadow_filter: ShadowFilterMode,
    pub bloom_enabled: bool,
    pub time_seconds: f32,
}

impl ToonSettings {
    pub fn new(style: ToonStyle, time_of_day: TimeOfDay) -> Self {
        Self {
            style,
            time_of_day,
            outlines_enabled: true,
            shadows_enabled: true,
            shadow_filter: ShadowFilterMode::Pcf,
            bloom_enabled: true,
            time_seconds: 2.0,
        }
    }
}

/// Per-entity stylized cel material attached alongside `Mesh3d` and `Transform`.
#[derive(Debug, Clone, Component)]
pub struct ToonMaterial {
    pub base_color: Color,
    /// Multiplies and hue-shifts the shadowed side instead of darkening to flat gray.
    pub shadow_color: Color,
    pub emissive: Vec3,
    pub specular_strength: f32,
    pub specular_threshold: f32,
    pub rim_strength: f32,
    /// Colored ink outline tint (dark saturated version of albedo avoids muddy pure black).
    pub outline_color: Color,
    /// Screen-space outline thickness in pixels (0.0 disables inverted-hull extrusion).
    pub outline_width: f32,
    /// Lifts vertex normals toward +Y (0.0..0.85) for fluffy Ghibli-style tree foliage.
    pub foliage_lift: f32,
    pub cast_shadow: bool,
}

impl ToonMaterial {
    pub fn matte(base_color: Color) -> Self {
        Self {
            base_color,
            shadow_color: hue_shifted_shadow(base_color),
            emissive: Vec3::ZERO,
            specular_strength: 0.14,
            specular_threshold: 0.94,
            rim_strength: 0.55,
            outline_color: tinted_ink(base_color),
            outline_width: 2.2,
            foliage_lift: 0.0,
            cast_shadow: true,
        }
    }

    pub fn ceramic(base_color: Color) -> Self {
        Self {
            specular_strength: 0.55,
            specular_threshold: 0.90,
            rim_strength: 0.78,
            outline_width: 2.4,
            ..Self::matte(base_color)
        }
    }

    pub fn foliage(base_color: Color, shadow_color: Color) -> Self {
        Self {
            base_color,
            shadow_color,
            emissive: Vec3::ZERO,
            specular_strength: 0.08,
            specular_threshold: 0.95,
            rim_strength: 0.72,
            outline_color: tinted_ink(shadow_color),
            outline_width: 2.1,
            foliage_lift: 0.62,
            cast_shadow: true,
        }
    }

    pub fn emissive(base_color: Color, emissive: Vec3) -> Self {
        Self {
            base_color,
            shadow_color: base_color,
            emissive,
            specular_strength: 0.25,
            specular_threshold: 0.92,
            rim_strength: 0.35,
            outline_color: tinted_ink(base_color),
            outline_width: 1.4,
            foliage_lift: 0.0,
            cast_shadow: false,
        }
    }

    pub fn with_outline(mut self, width: f32) -> Self {
        self.outline_width = width;
        self
    }

    pub fn with_shadow(mut self, shadow_color: Color) -> Self {
        self.shadow_color = shadow_color;
        self
    }

    pub fn with_emissive(mut self, emissive: Vec3) -> Self {
        self.emissive = emissive;
        self
    }

    pub fn without_shadow_cast(mut self) -> Self {
        self.cast_shadow = false;
        self
    }
}

fn hue_shifted_shadow(base: Color) -> Color {
    // Shift shadows slightly cooler (boost blue/violet relative to red/green) like anime color keys.
    Color::rgb(
        (base.r * 0.52).clamp(0.02, 1.0),
        (base.g * 0.56).clamp(0.03, 1.0),
        (base.b * 0.72 + 0.07).clamp(0.06, 1.0),
    )
}

fn tinted_ink(base: Color) -> Color {
    Color::rgb(
        (base.r * 0.22 + 0.02).clamp(0.02, 0.26),
        (base.g * 0.20 + 0.02).clamp(0.02, 0.24),
        (base.b * 0.28 + 0.05).clamp(0.04, 0.32),
    )
}

impl Default for ToonSettings {
    fn default() -> Self {
        Self::new(ToonStyle::AnimeCel, TimeOfDay::Noon)
    }
}
