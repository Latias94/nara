use nara_ecs::Component;
use nara_reflect::{Schema, SchemaValue};

/// Anchoring policy for the toroidal 2D shallow-water wake domain.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, SchemaValue)]
pub enum WaterWakeAnchor3d {
    /// Centers the toroidal wake domain around the active view camera.
    #[default]
    #[schema(discriminant = 0)]
    Camera,
    /// Centers the toroidal wake domain around the owning entity's world transform.
    #[schema(discriminant = 1)]
    Entity,
}

/// Real-time 2D shallow-water dynamic vessel wake simulation attached to a [`crate::Water3d`] entity.
#[derive(Clone, Copy, Debug, PartialEq, Component, Schema)]
#[schema(
    id = "nara.WaterWakeField3d",
    version = 1,
    group = "World",
    default,
    authoring_initial
)]
pub struct WaterWakeField3d {
    /// Horizontal world-space domain span in meters (default 64.0 m -> 0.25 m/cell at 256^2).
    pub domain_size_m: f32,
    /// Requested grid side (clamped to power-of-two by `RenderBudgetPreset`: 128/256/512).
    pub resolution: u32,
    /// Effective gravity-wave phase speed `c = sqrt(g * H_eff)` in m/s (default 3.5 m/s).
    pub wave_speed: f32,
    /// Linear interior viscous damping (1/s, default 0.12).
    pub damping: f32,
    /// Eddy viscosity diffusion coefficient (m^2/s, default 0.03).
    pub viscosity: f32,
    /// Maximum vertical wake displacement clamp (m, default 2.5).
    pub max_displacement: f32,
    /// Outer PML absorbing sponge width in texels (default 16, clamped to `8..=resolution/4`).
    pub pml_texels: u32,
    /// Anchor mode (camera-following or entity-following).
    pub anchor: WaterWakeAnchor3d,
    pub enabled: bool,
}

impl Default for WaterWakeField3d {
    fn default() -> Self {
        Self {
            domain_size_m: 64.0,
            resolution: 256,
            wave_speed: 3.5,
            damping: 0.12,
            viscosity: 0.03,
            max_displacement: 2.5,
            pml_texels: 16,
            anchor: WaterWakeAnchor3d::Camera,
            enabled: true,
        }
    }
}

impl WaterWakeField3d {
    render_setters!(
        with_domain_size_m(domain_size_m: f32),
        with_resolution(resolution: u32),
        with_wave_speed(wave_speed: f32),
        with_damping(damping: f32),
        with_viscosity(viscosity: f32),
        with_max_displacement(max_displacement: f32),
        with_pml_texels(pml_texels: u32),
        with_anchor(anchor: WaterWakeAnchor3d),
        with_enabled(enabled: bool),
    );

    /// Resolves a power-of-two simulation grid side clamped to `[64, max_resolution]`.
    #[must_use]
    pub fn resolved_resolution(&self, max_resolution: u32) -> u32 {
        let cap = max_resolution.clamp(64, 512).next_power_of_two().min(512);
        let requested = self.resolution.clamp(64, cap);
        let mut pot = 64u32;
        while pot.saturating_mul(2) <= requested {
            pot *= 2;
        }
        pot
    }

    /// Resolves PML sponge thickness in texels for `resolution`.
    #[must_use]
    pub fn resolved_pml_texels(&self, resolution: u32) -> u32 {
        let max_pml = (resolution / 4).max(8);
        self.pml_texels.clamp(8, max_pml)
    }

    /// Returns a finite, sanitized copy safe for simulation and GPU uniform packing.
    #[must_use]
    pub fn sanitized(&self) -> Self {
        let f = |v: f32, default: f32, lo: f32, hi: f32| {
            if v.is_finite() {
                v.clamp(lo, hi)
            } else {
                default
            }
        };
        let d = Self::default();
        Self {
            domain_size_m: f(self.domain_size_m, d.domain_size_m, 4.0, 512.0),
            resolution: self.resolution.clamp(64, 512),
            wave_speed: f(self.wave_speed, d.wave_speed, 0.25, 25.0),
            damping: f(self.damping, d.damping, 0.0, 10.0),
            viscosity: f(self.viscosity, d.viscosity, 0.0, 4.0),
            max_displacement: f(self.max_displacement, d.max_displacement, 0.05, 16.0),
            pml_texels: self.pml_texels.clamp(8, 128),
            anchor: self.anchor,
            enabled: self.enabled,
        }
    }
}
