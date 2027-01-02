use nara_core::{Color, Vec2, Vec3};
use nara_ecs::Component;
use nara_reflect::{Schema, SchemaValue};
use nara_render_data::RenderLayers;
use nara_scene::spatial::{Transform, Visibility};

/// Perimeter boundary condition for a localized [`ShallowWaterDomain3d`].
#[derive(Clone, Copy, Debug, Default, PartialEq, SchemaValue)]
pub enum ShallowWaterBoundary3d {
    /// Reflective no-normal-flow basin walls.
    #[default]
    #[schema(discriminant = 0)]
    ClosedWall,
    /// Zero-gradient transmissive outflow boundary.
    #[schema(discriminant = 1)]
    OpenOutflow,
    /// Fixed water stage elevation `stage_y` (in domain-local Y) along the perimeter.
    #[schema(discriminant = 2)]
    ConstantStage { stage_y: f32 },
}

/// Initial fluid state when a [`ShallowWaterDomain3d`] initializes or resets.
#[derive(Clone, Copy, Debug, Default, PartialEq, SchemaValue)]
pub enum ShallowWaterInitialFill3d {
    /// Completely dry bed (`h = 0`).
    #[default]
    #[schema(discriminant = 0)]
    Dry,
    /// Constant horizontal water surface `stage_y` (domain-local Y); fills where `stage_y > bed`.
    #[schema(discriminant = 1)]
    UniformStage { stage_y: f32 },
    /// Constant water depth `depth` above the local bed across the domain.
    #[schema(discriminant = 2)]
    UniformDepth { depth: f32 },
    /// Dam-break discontinuity splitting the domain along local X (`split_axis_x = true`) or Z.
    #[schema(discriminant = 3)]
    DamSplit {
        split_axis_x: bool,
        split_local: f32,
        low_stage_y: f32,
        high_stage_y: f32,
    },
}

/// Localized 2D shallow-water simulation domain (Audusse hydrostatic reconstruction + Rusanov flux)
/// for pools, lock chambers, dam breaks, spillways, and terraced streams.
#[derive(Clone, Copy, Debug, PartialEq, Component, Schema)]
#[schema(
    id = "nara.ShallowWaterDomain3d",
    version = 1,
    group = "World",
    default,
    authoring_initial
)]
#[require(Transform, Visibility)]
pub struct ShallowWaterDomain3d {
    /// Horizontal domain footprint `(size_x, size_z)` in meters.
    pub size: Vec2,
    /// Simulation grid side (clamped to power-of-two by `RenderBudgetPreset`: 64..=512).
    pub resolution: u32,
    /// Gravitational acceleration (m/s^2, default 9.81).
    pub gravity: f32,
    /// Manning bed roughness coefficient `n` (s/m^(1/3), default 0.025).
    pub manning_n: f32,
    /// Minimum wet depth threshold (m, default 0.002).
    pub dry_epsilon: f32,
    pub boundary_mode: ShallowWaterBoundary3d,
    pub initial_fill: ShallowWaterInitialFill3d,
    pub shallow_color: Color,
    pub deep_color: Color,
    pub absorption: Vec3,
    pub foam_color: Color,
    pub roughness: f32,
    /// Steps an authoritative CPU solver in `SpatialFixedSet::UpdateWater` and composes into
    /// [`crate::HydrologyField3d`] so buoyancy & floaters respond to live shallow-water currents.
    pub cpu_simulation: bool,
    /// Increment to trigger a clean re-seed from [`Self::initial_fill`].
    pub reset_revision: u32,
    pub enabled: bool,
    pub render_layers: RenderLayers,
}

impl Default for ShallowWaterDomain3d {
    fn default() -> Self {
        Self {
            size: Vec2::splat(32.0),
            resolution: 128,
            gravity: super::GRAVITY,
            manning_n: 0.025,
            dry_epsilon: 0.002,
            boundary_mode: ShallowWaterBoundary3d::ClosedWall,
            initial_fill: ShallowWaterInitialFill3d::Dry,
            shallow_color: Color::rgb(0.06, 0.48, 0.42),
            deep_color: Color::rgb(0.01, 0.07, 0.12),
            absorption: Vec3::new(0.85, 0.32, 0.16),
            foam_color: Color::rgb(0.88, 0.96, 0.96),
            roughness: 0.14,
            cpu_simulation: false,
            reset_revision: 0,
            enabled: true,
            render_layers: RenderLayers::DEFAULT,
        }
    }
}

impl ShallowWaterDomain3d {
    render_setters!(
        with_size(size: Vec2),
        with_resolution(resolution: u32),
        with_gravity(gravity: f32),
        with_manning_n(manning_n: f32),
        with_dry_epsilon(dry_epsilon: f32),
        with_boundary_mode(boundary_mode: ShallowWaterBoundary3d),
        with_initial_fill(initial_fill: ShallowWaterInitialFill3d),
        with_shallow_color(shallow_color: Color),
        with_deep_color(deep_color: Color),
        with_absorption(absorption: Vec3),
        with_foam_color(foam_color: Color),
        with_roughness(roughness: f32),
        with_cpu_simulation(cpu_simulation: bool),
        with_reset_revision(reset_revision: u32),
        with_enabled(enabled: bool),
        with_render_layers(render_layers: RenderLayers),
    );

    #[must_use]
    pub fn is_valid(&self) -> bool {
        self.enabled
            && self.size.is_finite()
            && self.size.min_element() >= 0.5
            && self.gravity.is_finite()
            && self.gravity > 0.0
    }

    #[must_use]
    pub fn sanitized(&self) -> Self {
        let mut out = *self;
        out.size = Vec2::new(
            if out.size.x.is_finite() {
                out.size.x.clamp(0.5, 512.0)
            } else {
                32.0
            },
            if out.size.y.is_finite() {
                out.size.y.clamp(0.5, 512.0)
            } else {
                32.0
            },
        );
        out.gravity = if out.gravity.is_finite() && out.gravity > 0.0 {
            out.gravity.clamp(0.1, 40.0)
        } else {
            super::GRAVITY
        };
        out.manning_n = if out.manning_n.is_finite() {
            out.manning_n.clamp(0.0, 0.25)
        } else {
            0.025
        };
        out.dry_epsilon = if out.dry_epsilon.is_finite() {
            out.dry_epsilon.clamp(1.0e-5, 0.1)
        } else {
            0.002
        };
        out.roughness = if out.roughness.is_finite() {
            out.roughness.clamp(0.04, 1.0)
        } else {
            0.14
        };
        out.boundary_mode = match out.boundary_mode {
            ShallowWaterBoundary3d::ConstantStage { stage_y } => {
                if stage_y.is_finite() {
                    ShallowWaterBoundary3d::ConstantStage {
                        stage_y: stage_y.clamp(-10_000.0, 10_000.0),
                    }
                } else {
                    ShallowWaterBoundary3d::ClosedWall
                }
            }
            other => other,
        };
        out.initial_fill = match out.initial_fill {
            ShallowWaterInitialFill3d::Dry => ShallowWaterInitialFill3d::Dry,
            ShallowWaterInitialFill3d::UniformStage { stage_y } => {
                if stage_y.is_finite() {
                    ShallowWaterInitialFill3d::UniformStage {
                        stage_y: stage_y.clamp(-10_000.0, 10_000.0),
                    }
                } else {
                    ShallowWaterInitialFill3d::Dry
                }
            }
            ShallowWaterInitialFill3d::UniformDepth { depth } => {
                if depth.is_finite() && depth > 0.0 {
                    ShallowWaterInitialFill3d::UniformDepth {
                        depth: depth.clamp(0.0, 500.0),
                    }
                } else {
                    ShallowWaterInitialFill3d::Dry
                }
            }
            ShallowWaterInitialFill3d::DamSplit {
                split_axis_x,
                split_local,
                low_stage_y,
                high_stage_y,
            } => {
                if split_local.is_finite() && low_stage_y.is_finite() && high_stage_y.is_finite() {
                    ShallowWaterInitialFill3d::DamSplit {
                        split_axis_x,
                        split_local: split_local.clamp(-10_000.0, 10_000.0),
                        low_stage_y: low_stage_y.clamp(-10_000.0, 10_000.0),
                        high_stage_y: high_stage_y.clamp(-10_000.0, 10_000.0),
                    }
                } else {
                    ShallowWaterInitialFill3d::Dry
                }
            }
        };
        out
    }

    #[must_use]
    pub fn resolved_resolution(&self, max_resolution: u32) -> u32 {
        let cap = max_resolution.clamp(32, 512).next_power_of_two().min(512);
        let requested = self.resolution.clamp(32, cap);
        let mut pot = 32u32;
        while pot.saturating_mul(2) <= requested {
            pot *= 2;
        }
        pot
    }
}

/// Volumetric fluid inflow or drain source coupled into intersecting [`ShallowWaterDomain3d`]s.
#[derive(Clone, Copy, Debug, PartialEq, Component, Schema)]
#[schema(
    id = "nara.ShallowWaterSource3d",
    version = 1,
    group = "World",
    default,
    authoring_initial
)]
#[require(Transform, Visibility)]
pub struct ShallowWaterSource3d {
    /// Horizontal source disk radius in meters.
    pub radius: f32,
    /// Volumetric inflow (`> 0`) or drain (`< 0`) rate in m^3/s.
    pub flow_rate_m3_s: f32,
    /// Horizontal velocity injected with the inflow (m/s, world space).
    pub velocity_hint: Vec2,
    /// Foam generation rate in `[0, 4]` around the source disk.
    pub foam_injection: f32,
    pub enabled: bool,
    pub render_layers: RenderLayers,
}

impl Default for ShallowWaterSource3d {
    fn default() -> Self {
        Self {
            radius: 1.5,
            flow_rate_m3_s: 2.0,
            velocity_hint: Vec2::ZERO,
            foam_injection: 0.6,
            enabled: true,
            render_layers: RenderLayers::DEFAULT,
        }
    }
}

impl ShallowWaterSource3d {
    render_setters!(
        with_radius(radius: f32),
        with_flow_rate_m3_s(flow_rate_m3_s: f32),
        with_velocity_hint(velocity_hint: Vec2),
        with_foam_injection(foam_injection: f32),
        with_enabled(enabled: bool),
        with_render_layers(render_layers: RenderLayers),
    );

    #[must_use]
    pub fn sanitized(&self) -> Option<Self> {
        if !self.enabled
            || !self.radius.is_finite()
            || !self.flow_rate_m3_s.is_finite()
            || !self.velocity_hint.is_finite()
            || !self.foam_injection.is_finite()
            || self.radius <= 0.0
            || self.flow_rate_m3_s.abs() <= 1.0e-6
        {
            return None;
        }
        let vel = self.velocity_hint;
        let speed = vel.length();
        let clamped_vel = if speed > 32.0 {
            vel * (32.0 / speed)
        } else {
            vel
        };
        Some(Self {
            radius: self.radius.clamp(0.05, 64.0),
            flow_rate_m3_s: self.flow_rate_m3_s.clamp(-2_000.0, 2_000.0),
            velocity_hint: clamped_vel,
            foam_injection: self.foam_injection.clamp(0.0, 4.0),
            enabled: true,
            render_layers: self.render_layers,
        })
    }
}
