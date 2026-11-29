//! World-space lighting for the composited 2D scene layer.

use std::sync::Arc;

use nara_core::{Color, Vec2, Vec3};
use nara_ecs::{Component, Entity, Resource, World};
use nara_scene::spatial::{GlobalTransform2d, InheritedVisibility, Transform2d};

pub(crate) const MAX_POINT_LIGHTS: usize = 16;
pub(crate) const MAX_LIGHT_OCCLUDERS: usize = 32;
const MAX_HDR_CHANNEL: f32 = 65_504.0;

/// An omnidirectional light centered on the entity's propagated 2D position.
#[derive(Debug, Clone, Copy, PartialEq, Component)]
#[require(Transform2d)]
pub struct PointLight2d {
    /// Linear RGB tint. The alpha channel is ignored.
    pub color: Color,
    /// Nonnegative multiplier applied to the light's color.
    pub intensity: f32,
    /// Positive world-space radius, independent of the entity's scale.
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
    fn capture(self, position: Vec2) -> Option<ExtractedPointLight2d> {
        if !position.is_finite()
            || !self.radius.is_finite()
            || self.radius <= 0.0
            || !self.intensity.is_finite()
            || self.intensity <= 0.0
        {
            return None;
        }
        let radiance =
            (nonnegative_rgb(self.color)? * self.intensity).min(Vec3::splat(MAX_HDR_CHANNEL));
        (radiance != Vec3::ZERO).then_some(ExtractedPointLight2d {
            position,
            radius: self.radius,
            radiance,
        })
    }
}

/// A hard shadow blocker centered on the entity's propagated 2D position.
///
/// The blocker is the world-space axis-aligned bounding box of the transformed local rectangle.
#[derive(Debug, Clone, Copy, PartialEq, Component)]
#[require(Transform2d)]
pub struct LightOccluder2d {
    /// Positive half width and half height in local units.
    pub half_extents: Vec2,
}

impl Default for LightOccluder2d {
    fn default() -> Self {
        Self {
            half_extents: Vec2::splat(0.5),
        }
    }
}

impl LightOccluder2d {
    fn capture(self, transform: &GlobalTransform2d) -> Option<ExtractedLightOccluder2d> {
        if !self.half_extents.is_finite() || self.half_extents.min_element() <= 0.0 {
            return None;
        }
        let linear = transform.affine().matrix2;
        let half_extents =
            linear.x_axis.abs() * self.half_extents.x + linear.y_axis.abs() * self.half_extents.y;
        let center = transform.translation();
        let min = center - half_extents;
        let max = center + half_extents;
        (min.is_finite() && max.is_finite() && min.cmplt(max).all())
            .then_some(ExtractedLightOccluder2d { min, max })
    }
}

/// Global illumination settings for 2D views.
#[derive(Debug, Clone, Copy, PartialEq, Resource)]
pub struct Lighting2d {
    /// Linear RGB multiplier before point lights are added. White is neutral. Alpha is ignored.
    pub ambient: Color,
}

impl Default for Lighting2d {
    fn default() -> Self {
        Self {
            ambient: Color::WHITE,
        }
    }
}

/// A point light captured in world space.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ExtractedPointLight2d {
    pub position: Vec2,
    pub radius: f32,
    pub radiance: Vec3,
}

/// The world-space bounds of a captured shadow blocker.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ExtractedLightOccluder2d {
    pub min: Vec2,
    pub max: Vec2,
}

impl ExtractedLightOccluder2d {
    pub(crate) fn overlaps_light(self, light: ExtractedPointLight2d) -> bool {
        let nearest = light.position.clamp(self.min, self.max);
        // Widen before subtracting and squaring to cover the finite f32 coordinate range.
        let offset = nearest.as_dvec2() - light.position.as_dvec2();
        let radius = f64::from(light.radius);
        offset.length_squared() <= radius * radius
    }
}

/// Immutable illumination captured after spatial propagation. Clones share the captured data.
#[derive(Debug, Clone)]
pub struct LightingSnapshot2d(Arc<LightingData>);

#[derive(Debug)]
struct LightingData {
    ambient: Vec3,
    point_lights: Vec<ExtractedPointLight2d>,
    occluders: Vec<ExtractedLightOccluder2d>,
}

impl LightingSnapshot2d {
    #[must_use]
    pub fn ambient(&self) -> Vec3 {
        self.0.ambient
    }

    #[must_use]
    pub fn point_lights(&self) -> &[ExtractedPointLight2d] {
        &self.0.point_lights
    }

    #[must_use]
    pub fn occluders(&self) -> &[ExtractedLightOccluder2d] {
        &self.0.occluders
    }
}

/// Captures visible lights and relevant blockers using the world's propagated 2D spatial state.
///
/// Keeps up to 16 lights and 32 blockers, each in ascending entity ID order within this world.
/// Blockers must overlap a captured light's influence circle. Invalid lights and blockers are
/// skipped, and nonfinite ambient RGB uses white. Neutral ambient with no lights returns `None`.
#[must_use]
pub fn capture_lighting_2d(world: &World) -> Option<LightingSnapshot2d> {
    let ambient = world
        .get_resource::<Lighting2d>()
        .and_then(|settings| nonnegative_rgb(settings.ambient))
        .map_or(Vec3::ONE, |rgb| rgb.min(Vec3::splat(MAX_HDR_CHANNEL)));

    let mut point_lights = Vec::new();
    if let Some(mut query) = world.try_query::<(
        Entity,
        &PointLight2d,
        &GlobalTransform2d,
        &InheritedVisibility,
    )>() {
        for (entity, light, transform, visibility) in query.iter(world) {
            if visibility.get()
                && let Some(light) = light.capture(transform.translation())
            {
                insert_bounded(&mut point_lights, entity, light, MAX_POINT_LIGHTS);
            }
        }
    }
    if point_lights.is_empty() && ambient == Vec3::ONE {
        return None;
    }
    let point_lights: Vec<_> = point_lights.into_iter().map(|(_, light)| light).collect();

    let mut occluders = Vec::new();
    if !point_lights.is_empty()
        && let Some(mut query) = world.try_query::<(
            Entity,
            &LightOccluder2d,
            &GlobalTransform2d,
            &InheritedVisibility,
        )>()
    {
        for (entity, occluder, transform, visibility) in query.iter(world) {
            if visibility.get()
                && let Some(occluder) = occluder.capture(transform)
                && point_lights
                    .iter()
                    .any(|&light| occluder.overlaps_light(light))
            {
                insert_bounded(&mut occluders, entity, occluder, MAX_LIGHT_OCCLUDERS);
            }
        }
    }
    let occluders = occluders
        .into_iter()
        .map(|(_, occluder)| occluder)
        .collect();
    Some(LightingSnapshot2d(Arc::new(LightingData {
        ambient,
        point_lights,
        occluders,
    })))
}

fn nonnegative_rgb(color: Color) -> Option<Vec3> {
    let rgb = Vec3::new(color.r, color.g, color.b);
    rgb.is_finite().then_some(rgb.max(Vec3::ZERO))
}

fn insert_bounded<T>(entries: &mut Vec<(u64, T)>, entity: Entity, value: T, limit: usize) {
    let key = entity.to_bits();
    let index = entries.partition_point(|(other, _)| *other < key);
    if index < limit {
        if entries.len() == limit {
            entries.pop();
        }
        entries.insert(index, (key, value));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nara_ecs::Schedule;
    use nara_scene::spatial::{ChildOf, Visibility, propagate_spatial, register_spatial};

    fn spatial_schedule(world: &mut World) -> Schedule {
        register_spatial(world);
        let mut schedule = Schedule::default();
        schedule.add_systems(propagate_spatial);
        schedule
    }

    #[test]
    fn overlap_uses_distance_to_the_nearest_point_including_tangency() {
        let blocker = ExtractedLightOccluder2d {
            min: Vec2::new(3.0, 4.0),
            max: Vec2::new(5.0, 6.0),
        };
        for (position, radius, overlaps) in [
            (Vec2::new(4.0, 5.0), 0.5, true),
            (Vec2::new(2.0, 5.0), 1.0, true),
            (Vec2::ZERO, 5.0, true),
            (Vec2::ZERO, f32::from_bits(5.0_f32.to_bits() - 1), false),
        ] {
            assert_eq!(
                blocker.overlaps_light(ExtractedPointLight2d {
                    position,
                    radius,
                    radiance: Vec3::ONE,
                }),
                overlaps,
                "position {position:?}, radius {radius}"
            );
        }
    }

    #[test]
    fn overlap_handles_extreme_finite_distances() {
        for (radius, corner) in [
            (f32::from_bits(1), f32::from_bits(1)),
            (f32::MAX, f32::MAX * 0.75),
        ] {
            let blocker = ExtractedLightOccluder2d {
                min: Vec2::splat(corner),
                max: Vec2::splat(corner.next_up()),
            };
            assert!(!blocker.overlaps_light(ExtractedPointLight2d {
                position: Vec2::ZERO,
                radius,
                radiance: Vec3::ONE,
            }));
        }
    }

    #[test]
    fn diagonal_misses_leave_room_for_a_blocker_later_in_entity_order() {
        let mut world = World::new();
        world.spawn(PointLight2d {
            radius: 5.0,
            ..Default::default()
        });
        let mut blockers: Vec<_> = (0..=MAX_LIGHT_OCCLUDERS)
            .map(|_| world.spawn(LightOccluder2d::default()).id())
            .collect();
        blockers.sort_unstable_by_key(|id| id.to_bits());
        let last = blockers.pop().unwrap();
        for blocker in blockers {
            world
                .entity_mut(blocker)
                .insert(Transform2d::from_xy(4.5, 4.5));
        }
        world
            .entity_mut(last)
            .insert(Transform2d::from_xy(2.0, 0.0));
        spatial_schedule(&mut world).run(&mut world);

        let snapshot = capture_lighting_2d(&world).unwrap();
        assert_eq!(
            snapshot.occluders(),
            &[ExtractedLightOccluder2d {
                min: Vec2::new(1.5, -0.5),
                max: Vec2::new(2.5, 0.5),
            }]
        );
    }

    #[test]
    fn neutral_ambient_hidden_lights_and_invalid_inputs_skip_lighting() {
        let mut world = World::new();
        assert!(capture_lighting_2d(&world).is_none());
        world.insert_resource(Lighting2d {
            ambient: Color::rgb(1.0, f32::INFINITY, 0.0),
        });
        let hidden = world
            .spawn((Transform2d::default(), Visibility::Hidden))
            .id();
        world.spawn((PointLight2d::default(), ChildOf(hidden)));
        world.spawn(PointLight2d {
            radius: f32::NAN,
            ..Default::default()
        });
        world.spawn(PointLight2d {
            color: Color::BLACK,
            ..Default::default()
        });
        world.spawn(LightOccluder2d::default());
        spatial_schedule(&mut world).run(&mut world);
        assert!(capture_lighting_2d(&world).is_none());

        world.resource_mut::<Lighting2d>().ambient = Color::rgba(-1.0, 0.25, 2.0, f32::NAN);
        let ambient_only = capture_lighting_2d(&world).unwrap();
        assert_eq!(ambient_only.ambient(), Vec3::new(0.0, 0.25, 2.0));
        assert!(ambient_only.point_lights().is_empty());
        assert!(ambient_only.occluders().is_empty());
    }

    #[test]
    fn capture_freezes_propagated_positions_bounds_and_visibility() {
        let mut world = World::new();
        let parent = world
            .spawn(Transform2d {
                translation: Vec2::new(10.0, 20.0),
                rotation: std::f32::consts::FRAC_PI_2,
                scale: Vec2::new(-2.0, 3.0),
                ..Default::default()
            })
            .id();
        world.spawn((
            PointLight2d {
                color: Color::rgb(f32::MAX, 0.5, -1.0),
                intensity: 2.0,
                radius: 30.0,
            },
            Transform2d::from_xy(2.0, 1.0),
            ChildOf(parent),
        ));
        world.spawn((
            LightOccluder2d {
                half_extents: Vec2::new(2.0, 1.0),
            },
            ChildOf(parent),
        ));
        world.spawn((
            LightOccluder2d::default(),
            Transform2d::from_xy(1000.0, 1000.0),
        ));
        world.spawn(LightOccluder2d {
            half_extents: Vec2::ZERO,
        });
        let hidden = world
            .spawn((Transform2d::default(), Visibility::Hidden))
            .id();
        world.spawn((LightOccluder2d::default(), ChildOf(hidden)));

        let mut schedule = spatial_schedule(&mut world);
        schedule.run(&mut world);
        let snapshot = capture_lighting_2d(&world).unwrap();
        let [light] = snapshot.point_lights() else {
            panic!("one visible light")
        };
        assert!(light.position.abs_diff_eq(Vec2::new(7.0, 16.0), 1e-5));
        assert_eq!(light.radius, 30.0);
        assert_eq!(light.radiance, Vec3::new(MAX_HDR_CHANNEL, 1.0, 0.0));
        let [occluder] = snapshot.occluders() else {
            panic!("one visible, relevant blocker")
        };
        assert!(occluder.min.abs_diff_eq(Vec2::new(7.0, 16.0), 1e-5));
        assert!(occluder.max.abs_diff_eq(Vec2::new(13.0, 24.0), 1e-5));

        world.entity_mut(parent).insert(Visibility::Hidden);
        schedule.run(&mut world);
        assert!(capture_lighting_2d(&world).is_none());
        assert_eq!(snapshot.point_lights().len(), 1);
        assert_eq!(snapshot.occluders().len(), 1);
    }

    #[test]
    fn capture_caps_by_entity_order_across_archetypes() {
        let mut world = World::new();
        let mut lights = Vec::new();
        for index in 0..MAX_POINT_LIGHTS + 4 {
            let x = index as f32;
            let mut entity = world.spawn((PointLight2d::default(), Transform2d::from_xy(x, 0.0)));
            if index % 2 == 0 {
                entity.insert(Visibility::Visible);
            }
            lights.push((entity.id().to_bits(), x));
        }
        let mut blockers = Vec::new();
        for index in 0..MAX_LIGHT_OCCLUDERS + 4 {
            let x = index as f32;
            let mut entity =
                world.spawn((LightOccluder2d::default(), Transform2d::from_xy(x, 0.0)));
            if index % 2 == 0 {
                entity.insert(Visibility::Visible);
            }
            blockers.push((entity.id().to_bits(), x));
        }
        spatial_schedule(&mut world).run(&mut world);
        lights.sort_unstable_by_key(|(id, _)| *id);
        blockers.sort_unstable_by_key(|(id, _)| *id);

        let snapshot = capture_lighting_2d(&world).unwrap();
        assert_eq!(snapshot.point_lights().len(), MAX_POINT_LIGHTS);
        for (light, (_, x)) in snapshot.point_lights().iter().zip(lights) {
            assert_eq!(light.position.x, x);
        }
        assert_eq!(snapshot.occluders().len(), MAX_LIGHT_OCCLUDERS);
        for (blocker, (_, x)) in snapshot.occluders().iter().zip(blockers) {
            assert_eq!(blocker.min.x, x - 0.5);
        }
    }
}
