use nara_core::Vec2;
use nara_ecs::Component;
use nara_reflect::{Schema, SchemaValue};

#[cfg(any(feature = "rapier", feature = "baryx"))]
use crate::nonnegative_finite;
use crate::{CollisionLayerMask, PhysicsAreaOverrideMode, Sensor2d};

/// Radial acceleration centered at an offset in the area collider's local space.
#[derive(Clone, Copy, Debug, PartialEq, SchemaValue)]
pub struct PointGravity2d {
    pub center_offset: Vec2,
    /// Acceleration toward the center at `unit_distance`. Negative values repel.
    pub strength: f32,
    /// Reference distance for inverse-square falloff. Zero gives constant acceleration.
    pub unit_distance: f32,
    /// Positive distance floor for the inverse-square falloff.
    pub min_distance: f32,
}

impl Default for PointGravity2d {
    fn default() -> Self {
        Self {
            center_offset: Vec2::ZERO,
            strength: 0.0,
            unit_distance: 0.0,
            min_distance: 0.01,
        }
    }
}

#[cfg(any(feature = "rapier", feature = "baryx"))]
impl PointGravity2d {
    fn is_valid(self) -> bool {
        self.center_offset.is_finite()
            && self.strength.is_finite()
            && nonnegative_finite(self.unit_distance)
            && crate::positive_finite(self.min_distance)
    }
}

/// Buoyancy and damping for the submerged fraction of a body's world bounds.
#[derive(Clone, Copy, Debug, PartialEq, SchemaValue)]
pub struct Buoyancy2d {
    /// Mass per unit area per unit depth. Density `1.0` matches a default-density body.
    pub fluid_density: f32,
    /// World-space fluid height. `None` uses the area collider's world AABB maximum Y.
    pub surface_y: Option<f32>,
    /// Extra linear damping at full submersion, in inverse seconds.
    pub linear_drag: f32,
    /// Extra angular damping at full submersion, in inverse seconds.
    pub angular_drag: f32,
}

impl Default for Buoyancy2d {
    fn default() -> Self {
        Self {
            fluid_density: 1.0,
            surface_y: None,
            linear_drag: 0.0,
            angular_drag: 0.0,
        }
    }
}

#[cfg(any(feature = "rapier", feature = "baryx"))]
impl Buoyancy2d {
    fn is_valid(self) -> bool {
        nonnegative_finite(self.fluid_density)
            && self.surface_y.is_none_or(f32::is_finite)
            && nonnegative_finite(self.linear_drag)
            && nonnegative_finite(self.angular_drag)
    }
}

/// Applies local effects to overlapping dynamic bodies, including dynamic sensors.
/// The area's own body is excluded.
///
/// Bilateral collision groups and `affected_layers` both apply. Gravity and damping resolve
/// independently against the body's authored settings. Wind, buoyancy, and fluid drag add
/// across all overlapping areas. Invalid areas report through `PhysicsWorld2d::body_error`.
/// Spawning an area supplies [`Sensor2d`]; also give the entity a collider shape.
#[derive(Component, Clone, Copy, Debug, PartialEq, Schema)]
#[require(Sensor2d)]
#[schema(
    id = "nara.PhysicsArea2d",
    version = 1,
    group = "Physics",
    default,
    authoring_initial
)]
pub struct PhysicsArea2d {
    /// Higher values apply first. Ties follow ascending entity identity order.
    pub priority: i32,
    pub affected_layers: CollisionLayerMask,
    pub gravity_mode: PhysicsAreaOverrideMode,
    /// World-space acceleration in scene units per second squared.
    pub gravity: Option<Vec2>,
    /// Adds radial acceleration to this area's directional gravity contribution.
    pub point_gravity: Option<PointGravity2d>,
    pub linear_damping_mode: PhysicsAreaOverrideMode,
    /// Linear velocity damping, in inverse seconds.
    pub linear_damping: Option<f32>,
    pub angular_damping_mode: PhysicsAreaOverrideMode,
    /// Angular velocity damping, in inverse seconds.
    pub angular_damping: Option<f32>,
    /// World-space acceleration, in scene units per second squared, independent of body mass.
    pub wind_acceleration: Vec2,
    pub buoyancy: Option<Buoyancy2d>,
    pub enabled: bool,
}

impl Default for PhysicsArea2d {
    fn default() -> Self {
        Self {
            priority: 0,
            affected_layers: CollisionLayerMask::ALL,
            gravity_mode: PhysicsAreaOverrideMode::Combine,
            gravity: None,
            point_gravity: None,
            linear_damping_mode: PhysicsAreaOverrideMode::Combine,
            linear_damping: None,
            angular_damping_mode: PhysicsAreaOverrideMode::Combine,
            angular_damping: None,
            wind_acceleration: Vec2::ZERO,
            buoyancy: None,
            enabled: true,
        }
    }
}

#[cfg(any(feature = "rapier", feature = "baryx"))]
impl PhysicsArea2d {
    pub(crate) fn is_valid(self) -> bool {
        self.gravity.is_none_or(Vec2::is_finite)
            && self.point_gravity.is_none_or(PointGravity2d::is_valid)
            && self.linear_damping.is_none_or(nonnegative_finite)
            && self.angular_damping.is_none_or(nonnegative_finite)
            && self.wind_acceleration.is_finite()
            && self.buoyancy.is_none_or(Buoyancy2d::is_valid)
    }
}

#[cfg(any(feature = "rapier", feature = "baryx"))]
pub(crate) mod effects {
    use super::*;
    use nara_physics::{AreaProperty, FluidEffects, point_acceleration, submerged_fraction};

    /// Geometry needed by area effects, expressed entirely in scene units.
    pub(crate) struct AreaSample<'a> {
        settings: &'a PhysicsArea2d,
        origin: Vec2,
        right: Vec2,
        surface: Option<f32>,
    }

    impl<'a> AreaSample<'a> {
        pub(crate) fn new(
            settings: &'a PhysicsArea2d,
            origin: Vec2,
            right: Vec2,
            top: impl FnOnce() -> f32,
        ) -> Self {
            Self {
                settings,
                origin,
                right,
                surface: settings
                    .buoyancy
                    .map(|fluid| fluid.surface_y.unwrap_or_else(top)),
            }
        }
    }

    pub(crate) struct AreaEffectResolver {
        pub(crate) center: Vec2,
        pub(crate) vertical_bounds: [f32; 2],
        pub(crate) mass: f32,
        pub(crate) gravity: Vec2,
        pub(crate) gravity_scale: f32,
        pub(crate) damping: [f32; 2],
        pub(crate) authored_force: Vec2,
    }

    #[derive(Clone, Copy, PartialEq)]
    pub(crate) struct AreaEffect {
        pub(crate) gravity_scale: f32,
        pub(crate) damping: [f32; 2],
        pub(crate) extra_force: Vec2,
    }

    impl AreaEffectResolver {
        /// Samples arrive in descending priority order. Accumulate in double precision
        /// and validate the sum that will actually be installed in the solver.
        pub(crate) fn resolve<'a>(
            self,
            areas: impl Iterator<Item = AreaSample<'a>>,
            unit_area: impl FnOnce() -> f32,
        ) -> Option<AreaEffect> {
            let mut gravity = AreaProperty::default();
            let mut linear = AreaProperty::default();
            let mut angular = AreaProperty::default();
            let mut wind = Vec2::ZERO.as_dvec2();
            let mut fluid_effects = FluidEffects::default();
            let center = self.center.as_dvec2();
            for area in areas {
                let settings = area.settings;

                if gravity.accepts(settings.gravity_mode)
                    && (settings.gravity.is_some() || settings.point_gravity.is_some())
                {
                    let mut acceleration = settings.gravity.unwrap_or_default().as_dvec2();
                    if let Some(point) = settings.point_gravity {
                        let right = area.right.as_dvec2();
                        let offset = point.center_offset.as_dvec2();
                        let radial_center =
                            area.origin.as_dvec2() + right * offset.x + right.perp() * offset.y;
                        let direction = radial_center - center;
                        let distance = direction.length();
                        if distance > 0.0 {
                            acceleration += direction / distance
                                * point_acceleration(
                                    point.strength,
                                    point.unit_distance,
                                    point.min_distance,
                                    distance,
                                );
                        }
                    }
                    gravity.contribute(settings.gravity_mode, acceleration);
                }
                if let Some(damping) = settings.linear_damping {
                    linear.contribute(settings.linear_damping_mode, f64::from(damping));
                }
                if let Some(damping) = settings.angular_damping {
                    angular.contribute(settings.angular_damping_mode, f64::from(damping));
                }
                wind += settings.wind_acceleration.as_dvec2();
                if let (Some(fluid), Some(surface)) = (settings.buoyancy, area.surface) {
                    let [bottom, top] = self.vertical_bounds;
                    let fraction = submerged_fraction(bottom, top, surface);
                    fluid_effects.contribute(
                        fraction,
                        fluid.fluid_density,
                        fluid.linear_drag,
                        fluid.angular_drag,
                    );
                }
            }

            let baseline = self.gravity.as_dvec2() * f64::from(self.gravity_scale);
            let resolved = gravity.resolve(baseline);
            let force = (resolved.unwrap_or_default() + wind) * f64::from(self.mass);
            let extra_force = fluid_effects
                .apply_buoyancy(force, resolved.unwrap_or(baseline), || {
                    f64::from(unit_area())
                })
                .as_vec2();
            let damping = fluid_effects.resolve_damping(linear, angular, self.damping);
            ((self.authored_force + extra_force).is_finite()
                && damping.into_iter().all(nonnegative_finite))
            .then_some(AreaEffect {
                gravity_scale: if resolved.is_some() {
                    0.0
                } else {
                    self.gravity_scale
                },
                damping,
                extra_force,
            })
        }
    }
}

#[cfg(all(test, any(feature = "rapier", feature = "baryx")))]
mod tests {
    use super::{
        effects::{AreaEffectResolver, AreaSample},
        *,
    };
    use crate::{
        Collider2d, MassProperties2d, Physics2dPlugin, PhysicsAreaEvent2d, PhysicsWorld2d,
        RigidBody2d, Velocity2d, simulation::TEST_BACKENDS,
    };
    use nara_app::App;
    use nara_ecs::{MessageCursor, Messages};
    use std::time::Duration;

    #[test]
    fn individually_finite_forces_cannot_overflow_the_accumulator() {
        let area = PhysicsArea2d {
            wind_acceleration: Vec2::X * f32::MAX,
            ..Default::default()
        };
        let resolve = |authored_force| {
            AreaEffectResolver {
                center: Vec2::ZERO,
                vertical_bounds: [-1.0, 1.0],
                mass: 1.0,
                gravity: Vec2::ZERO,
                gravity_scale: 1.0,
                damping: [0.0; 2],
                authored_force,
            }
            .resolve(
                std::iter::once(AreaSample::new(&area, Vec2::ZERO, Vec2::X, || 1.0)),
                || 1.0,
            )
        };
        assert!(resolve(area.wind_acceleration).is_none());
        assert_eq!(
            resolve(-area.wind_acceleration).unwrap().extra_force,
            area.wind_acceleration
        );
    }

    #[test]
    fn dynamic_sensors_receive_area_forces_and_a_single_exit_on_disable() {
        for &backend in TEST_BACKENDS {
            let mut app = App::new();
            app.add_plugin(Physics2dPlugin::with_backend(backend))
                .unwrap();
            let world = app.world_mut().unwrap();
            world
                .resource_mut::<PhysicsWorld2d>()
                .set_gravity(Vec2::ZERO)
                .unwrap();
            let area = world
                .spawn((
                    Collider2d::circle(3.0),
                    PhysicsArea2d {
                        wind_acceleration: Vec2::X * 5.0,
                        ..Default::default()
                    },
                ))
                .id();
            let body = world
                .spawn((
                    RigidBody2d::Dynamic,
                    Sensor2d,
                    Collider2d::circle(0.5),
                    MassProperties2d::mass(2.0),
                    Velocity2d::default(),
                ))
                .id();
            let mut cursor = MessageCursor::<PhysicsAreaEvent2d>::default();
            let mut events = |app: &App| {
                cursor
                    .read(app.world().resource::<Messages<PhysicsAreaEvent2d>>())
                    .copied()
                    .collect::<Vec<_>>()
            };
            let dt = Duration::from_millis(20);
            app.step_fixed(dt).unwrap();
            assert_eq!(
                events(&app),
                [PhysicsAreaEvent2d::Entered { area, body }],
                "{backend:?}"
            );
            let velocity = app.world().get::<Velocity2d>(body).unwrap().linear;
            assert!(
                velocity.abs_diff_eq(Vec2::X * 0.1, 1.0e-5),
                "{backend:?}: {velocity:?}"
            );
            app.world_mut()
                .unwrap()
                .get_mut::<PhysicsArea2d>(area)
                .unwrap()
                .enabled = false;
            app.step_fixed(dt).unwrap();
            assert_eq!(
                events(&app),
                [PhysicsAreaEvent2d::Exited { area, body }],
                "{backend:?}"
            );
            app.step_fixed(dt).unwrap();
            assert!(events(&app).is_empty());
            assert!(
                app.world()
                    .get::<Velocity2d>(body)
                    .unwrap()
                    .linear
                    .abs_diff_eq(velocity, 1.0e-5)
            );
        }
    }

    #[test]
    fn damping_and_zero_gravity_changes_wake_sleepers_once() {
        for &backend in TEST_BACKENDS {
            let mut app = App::new();
            app.add_plugin(Physics2dPlugin::with_backend(backend))
                .unwrap();
            let world = app.world_mut().unwrap();
            world
                .resource_mut::<PhysicsWorld2d>()
                .set_gravity(Vec2::ZERO)
                .unwrap();
            let area = world
                .spawn((Collider2d::circle(3.0), PhysicsArea2d::default()))
                .id();
            let body = world
                .spawn((RigidBody2d::Dynamic, Collider2d::circle(0.5)))
                .id();
            let sleeping = |app: &App| {
                app.world()
                    .resource::<PhysicsWorld2d>()
                    .committed_bodies()
                    .into_iter()
                    .find(|sample| sample.entity == body)
                    .unwrap()
                    .sleeping
            };
            let dt = Duration::from_millis(20);
            for settings in [
                PhysicsArea2d {
                    linear_damping: Some(2.0),
                    ..Default::default()
                },
                PhysicsArea2d {
                    gravity_mode: PhysicsAreaOverrideMode::Replace,
                    gravity: Some(Vec2::ZERO),
                    ..Default::default()
                },
                PhysicsArea2d::default(),
            ] {
                for _ in 0..160 {
                    app.step_fixed(dt).unwrap();
                }
                assert!(sleeping(&app), "{backend:?} failed to settle");
                app.world_mut().unwrap().entity_mut(area).insert(settings);
                app.step_fixed(dt).unwrap();
                assert!(
                    !sleeping(&app),
                    "{backend:?} failed to wake for {settings:?}"
                );
            }
        }
    }
}
