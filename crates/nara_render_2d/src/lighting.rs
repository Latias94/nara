//! World-space lighting for the composited 2D scene layer.

use std::{cell::RefCell, sync::Arc};

use nara_core::{Color, Vec2, Vec3};
use nara_ecs::{
    Component, Entity, Resource, World,
    bevy_ecs::{query::QueryState, world::WorldId},
};
use nara_render_core::{ExtractedView, ViewMapping2d};
use nara_render_data::RenderLayers;
use nara_scene::spatial::{GlobalTransform2d, InheritedVisibility, Transform2d};

use crate::camera::CameraLayers2d;

pub(crate) const MAX_LIGHTS: usize = 16;
pub(crate) const MAX_LIGHT_OCCLUDERS: usize = 32;
const MAX_HDR_CHANNEL: f32 = 65_504.0;

/// Keeps an entity's 2D draw colors independent of ambient light, local lights, and shadows.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Component)]
pub struct Unlit2d;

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

/// A cone of light aimed along a local direction, with soft falloff between its half-angles.
#[derive(Debug, Clone, Copy, PartialEq, Component)]
#[require(Transform2d)]
pub struct SpotLight2d {
    /// Linear RGB tint. The alpha channel is ignored.
    pub color: Color,
    pub intensity: f32,
    /// Positive world-space radius, independent of entity scale.
    pub radius: f32,
    /// Inner half-angle in radians, in `0.0..=outer_angle`.
    pub inner_angle: f32,
    /// Outer half-angle in radians, greater than zero and at most π.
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
    fn world_direction(self, transform: &GlobalTransform2d) -> Option<Vec2> {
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

    fn capture(self, transform: &GlobalTransform2d) -> Option<ExtractedSpotLight2d> {
        let direction = self.world_direction(transform)?;
        let light = PointLight2d {
            color: self.color,
            intensity: self.intensity,
            radius: self.radius,
        }
        .capture(transform.translation())?;
        Some(ExtractedSpotLight2d {
            light,
            direction,
            inner_cos: self.inner_angle.cos(),
            outer_cos: self.outer_angle.cos(),
        })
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
    /// Linear RGB multiplier before local lights are added. White is neutral. Alpha is ignored.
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

/// A spotlight captured with its world-space direction and angular falloff bounds.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ExtractedSpotLight2d {
    pub light: ExtractedPointLight2d,
    pub direction: Vec2,
    pub inner_cos: f32,
    pub outer_cos: f32,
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
    spot_lights: Vec<ExtractedSpotLight2d>,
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
    pub fn spot_lights(&self) -> &[ExtractedSpotLight2d] {
        &self.0.spot_lights
    }

    #[must_use]
    pub fn occluders(&self) -> &[ExtractedLightOccluder2d] {
        &self.0.occluders
    }
}

/// Captures illumination for the default render layer using the completed 2D spatial state.
///
/// Keeps up to 16 local lights and 32 relevant blockers in ascending entity ID order. Neutral
/// ambient with an empty light list returns `None`.
#[must_use]
pub fn capture_lighting_2d(world: &World) -> Option<LightingSnapshot2d> {
    LightingSources::capture(world).select(None, RenderLayers::DEFAULT)
}

/// Captures illumination for a 2D view. Lights sharing its render layers compete for 16 slots,
/// ordered by viewport overlap and then center distance minus radius. Blockers share the
/// view's layers and must overlap a selected light's influence circle.
#[must_use]
pub fn capture_view_lighting_2d(world: &World, view: &ExtractedView) -> Option<LightingSnapshot2d> {
    LightingSources::capture(world).for_view(world, view)
}

pub(crate) struct LightingSources {
    ambient: Vec3,
    lights: Vec<LightSource<LocalLight>>,
    occluders: Vec<LightSource<ExtractedLightOccluder2d>>,
}

struct LightSource<T> {
    entity: Entity,
    layers: RenderLayers,
    value: T,
}

#[derive(Clone, Copy)]
enum LocalLight {
    Point(ExtractedPointLight2d),
    Spot(ExtractedSpotLight2d),
}

impl LocalLight {
    fn influence(self) -> ExtractedPointLight2d {
        match self {
            Self::Point(light) => light,
            Self::Spot(spot) => spot.light,
        }
    }
}

impl LightingSources {
    pub(crate) fn capture(world: &World) -> Self {
        // The read-only capture entry points share one world's query states per render thread.
        thread_local! {
            static EXTRACTOR: RefCell<Option<(WorldId, LightingExtractor2d)>> = const { RefCell::new(None) };
        }
        EXTRACTOR.with_borrow_mut(|cache| {
            let id = world.id();
            let (cached, extractor) =
                cache.get_or_insert_with(|| (id, LightingExtractor2d::default()));
            if *cached != id {
                *cached = id;
                *extractor = LightingExtractor2d::default();
            }
            extractor.capture(world)
        })
    }

    pub(crate) fn for_view(
        &self,
        world: &World,
        view: &ExtractedView,
    ) -> Option<LightingSnapshot2d> {
        let mapping = view.mapping_2d()?;
        let layers = CameraLayers2d::for_view(world.get_resource(), view, |entity| {
            world.get::<RenderLayers>(entity).copied()
        });
        self.select(Some(mapping), layers)
    }

    fn select(
        &self,
        mapping: Option<ViewMapping2d>,
        layers: RenderLayers,
    ) -> Option<LightingSnapshot2d> {
        let mut lights = Vec::new();
        for source in self
            .lights
            .iter()
            .filter(|source| layers.intersects(source.layers))
        {
            let rank = mapping.map_or((false, 0.0), |mapping| {
                light_rank(mapping, source.value.influence())
            });
            insert_bounded(
                &mut lights,
                (rank, source.entity.to_bits()),
                source.value,
                MAX_LIGHTS,
            );
        }
        if lights.is_empty() && self.ambient == Vec3::ONE {
            return None;
        }

        let mut blockers = Vec::new();
        if !lights.is_empty() {
            for source in self
                .occluders
                .iter()
                .filter(|source| layers.intersects(source.layers))
            {
                if lights
                    .iter()
                    .any(|(_, light)| source.value.overlaps_light(light.influence()))
                {
                    insert_bounded(
                        &mut blockers,
                        source.entity.to_bits(),
                        source.value,
                        MAX_LIGHT_OCCLUDERS,
                    );
                }
            }
        }
        let mut point_lights = Vec::new();
        let mut spot_lights = Vec::new();
        for (_, light) in lights {
            match light {
                LocalLight::Point(light) => point_lights.push(light),
                LocalLight::Spot(spot) => spot_lights.push(spot),
            }
        }
        Some(LightingSnapshot2d(Arc::new(LightingData {
            ambient: self.ambient,
            point_lights,
            spot_lights,
            occluders: blockers.into_iter().map(|(_, blocker)| blocker).collect(),
        })))
    }
}

type SourceQuery<C> = (
    Entity,
    &'static C,
    &'static GlobalTransform2d,
    &'static InheritedVisibility,
);

#[derive(Default)]
struct LightingExtractor2d {
    points: Option<QueryState<SourceQuery<PointLight2d>>>,
    spots: Option<QueryState<SourceQuery<SpotLight2d>>>,
    blockers: Option<QueryState<SourceQuery<LightOccluder2d>>>,
}

impl LightingExtractor2d {
    fn capture(&mut self, world: &World) -> LightingSources {
        let ambient = world
            .get_resource::<Lighting2d>()
            .and_then(|settings| nonnegative_rgb(settings.ambient))
            .map_or(Vec3::ONE, |rgb| rgb.min(Vec3::splat(MAX_HDR_CHANNEL)));
        let mut lights = Vec::new();
        lights.extend(capture_sources(
            &mut self.points,
            world,
            |light, transform| {
                light
                    .capture(transform.translation())
                    .map(LocalLight::Point)
            },
        ));
        lights.extend(capture_sources(
            &mut self.spots,
            world,
            |light, transform| light.capture(transform).map(LocalLight::Spot),
        ));
        let occluders = if lights.is_empty() {
            Vec::new()
        } else {
            capture_sources(&mut self.blockers, world, |blocker, transform| {
                blocker.capture(transform)
            })
        };
        LightingSources {
            ambient,
            lights,
            occluders,
        }
    }
}

fn capture_sources<C: Component, T>(
    query: &mut Option<QueryState<SourceQuery<C>>>,
    world: &World,
    capture: impl Fn(&C, &GlobalTransform2d) -> Option<T>,
) -> Vec<LightSource<T>> {
    let query = if let Some(query) = query {
        query.update_archetypes(world);
        query
    } else if let Some(state) = QueryState::try_new(world) {
        query.insert(state)
    } else {
        return Vec::new();
    };
    query
        .iter_manual(world)
        .filter_map(|(entity, component, transform, visibility)| {
            if !visibility.get() {
                return None;
            }
            Some(LightSource {
                entity,
                layers: world
                    .get::<RenderLayers>(entity)
                    .copied()
                    .unwrap_or_default(),
                value: capture(component, transform)?,
            })
        })
        .collect()
}

fn light_rank(mapping: ViewMapping2d, light: ExtractedPointLight2d) -> (bool, f64) {
    let matrix = mapping.clip_to_world_matrix();
    let offset = light.position.as_dvec2() - matrix.z_axis.truncate().as_dvec2();
    let radius = f64::from(light.radius);
    let overlaps = mapping
        .world_to_clip(light.position)
        .abs()
        .cmple(Vec2::ONE)
        .all()
        || {
            // Test distance to the edges in world units so rotated and non-uniform views work too.
            let x = matrix.x_axis.truncate().as_dvec2();
            let y = matrix.y_axis.truncate().as_dvec2();
            [
                (-x - y, 2.0 * x),
                (x - y, 2.0 * y),
                (x + y, -2.0 * x),
                (y - x, -2.0 * y),
            ]
            .into_iter()
            .any(|(start, span)| {
                let relative = offset - start;
                let t = (relative.dot(span) / span.length_squared()).clamp(0.0, 1.0);
                (relative - span * t).length_squared() <= radius * radius
            })
        };
    (!overlaps, offset.length() - radius)
}

fn nonnegative_rgb(color: Color) -> Option<Vec3> {
    let rgb = Vec3::new(color.r, color.g, color.b);
    rgb.is_finite().then_some(rgb.max(Vec3::ZERO))
}

fn insert_bounded<K: PartialOrd, T>(entries: &mut Vec<(K, T)>, key: K, value: T, limit: usize) {
    let index = entries.partition_point(|(other, _)| *other <= key);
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

    #[test]
    fn spotlight_outline_has_world_space_rays_arc_and_inner_hint() {
        let origin = Vec2::new(3.0, 4.0);
        let pose = GlobalTransform2d::from_transform(
            Transform2d::from_rotation(std::f32::consts::FRAC_PI_2)
                .with_translation(origin)
                .with_scale(Vec2::splat(2.0)),
        );
        let light = SpotLight2d {
            radius: 2.0,
            ..Default::default()
        };
        let mut lines = Vec::new();
        light.outline(&pose, |from, to| lines.push((from, to)));
        assert_eq!(lines.len(), 28);
        assert_eq!(lines[0].0, origin);
        assert_eq!(lines[1].0, lines[0].1);
        assert!(lines[12].1.abs_diff_eq(origin + Vec2::Y * 2.0, 1e-5));
        assert_eq!(lines[25], (origin, lines[24].1));
        assert!((lines[26].1.distance(origin) - 1.2).abs() < 1e-5);
        SpotLight2d {
            enabled: false,
            ..light
        }
        .outline(&pose, |_, _| panic!("disabled cone"));
    }

    #[test]
    fn lighting_capture_sees_new_archetypes_and_worlds() {
        let mut first = World::new();
        first.spawn((PointLight2d::default(), InheritedVisibility::VISIBLE));
        let before = capture_lighting_2d(&first).unwrap();
        assert_eq!(before.point_lights().len(), 1);
        first.spawn((
            PointLight2d::default(),
            InheritedVisibility::VISIBLE,
            LightOccluder2d::default(),
        ));
        let after = capture_lighting_2d(&first).unwrap();
        assert_eq!(after.point_lights().len(), 2);
        assert_eq!(after.occluders().len(), 1);
        assert_eq!(before.point_lights().len(), 1);

        let mut second = World::new();
        assert!(capture_lighting_2d(&second).is_none());
        second.spawn((SpotLight2d::default(), InheritedVisibility::VISIBLE));
        let after_switch = capture_lighting_2d(&second).unwrap();
        assert_eq!(after_switch.spot_lights().len(), 1);
        assert!(after_switch.point_lights().is_empty());
        assert_eq!(capture_lighting_2d(&first).unwrap().point_lights().len(), 2);
    }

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
        for index in 0..MAX_LIGHTS + 4 {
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
        assert_eq!(snapshot.point_lights().len(), MAX_LIGHTS);
        for (light, (_, x)) in snapshot.point_lights().iter().zip(lights) {
            assert_eq!(light.position.x, x);
        }
        assert_eq!(snapshot.occluders().len(), MAX_LIGHT_OCCLUDERS);
        for (blocker, (_, x)) in snapshot.occluders().iter().zip(blockers) {
            assert_eq!(blocker.min.x, x - 0.5);
        }
    }

    #[test]
    fn view_selection_prefers_viewport_overlap_then_center_distance_minus_radius() {
        use nara_render_core::{RenderTarget, RenderViewId, ViewportRect};

        let mut world = World::new();
        for index in 0..MAX_LIGHTS + 4 {
            world.spawn((
                PointLight2d {
                    radius: 1.0,
                    ..Default::default()
                },
                Transform2d::from_xy(200.0 + index as f32, 0.0),
            ));
        }
        let edge = Vec2::new(4.5, 0.0);
        let center = Vec2::new(0.0, 1.0);
        let large = Vec2::new(6.0, 0.0);
        for (position, radius) in [
            (edge, 1.0),
            (center, 0.5),
            (large, 8.0),
            (Vec2::new(0.0, 2.5), 0.1),
        ] {
            world.spawn((
                PointLight2d {
                    radius,
                    ..Default::default()
                },
                Transform2d::from_translation(position),
            ));
        }
        let camera = world.spawn_empty().id();
        let viewport = ViewportRect::new(0, 0, 200, 100).unwrap();
        let view = ExtractedView::from_camera(
            RenderViewId::try_acquire().unwrap(),
            camera,
            RenderTarget::PrimaryWindow,
            viewport,
            ViewMapping2d::orthographic(nara_core::Mat3::IDENTITY, 4.0, viewport).unwrap(),
            0,
            None,
        );
        spatial_schedule(&mut world).run(&mut world);
        let snapshot = capture_view_lighting_2d(&world, &view).unwrap();
        assert_eq!(snapshot.point_lights().len(), MAX_LIGHTS);
        let nearest: Vec<_> = snapshot.point_lights()[..3]
            .iter()
            .map(|light| light.position)
            .collect();
        assert_eq!(nearest, [large, center, edge]);

        let far_view = ExtractedView {
            mapping: ViewMapping2d::orthographic(
                nara_core::Mat3::from_translation(Vec2::new(210.0, 0.0)),
                4.0,
                viewport,
            )
            .unwrap()
            .into(),
            ..view
        };
        let far = capture_view_lighting_2d(&world, &far_view).unwrap();
        assert_eq!(far.point_lights()[0].position, Vec2::new(210.0, 0.0));
    }

    #[test]
    fn spotlights_capture_transformed_directions_and_validate_the_cone() {
        let mut world = World::new();
        let parent = world
            .spawn(
                Transform2d::from_xy(4.0, 3.0)
                    .with_rotation(std::f32::consts::FRAC_PI_2)
                    .with_scale(Vec2::new(2.0, 3.0)),
            )
            .id();
        let spot = SpotLight2d {
            radius: 4.0,
            inner_angle: 0.2,
            outer_angle: 0.8,
            ..Default::default()
        };
        world.spawn((spot, ChildOf(parent), Transform2d::from_xy(1.0, 0.0)));
        world.spawn(SpotLight2d {
            enabled: false,
            ..spot
        });
        world.spawn(SpotLight2d {
            direction: Vec2::ZERO,
            ..spot
        });
        world.spawn(SpotLight2d {
            inner_angle: 0.9,
            ..spot
        });
        world.spawn(SpotLight2d {
            outer_angle: f32::NAN,
            ..spot
        });
        spatial_schedule(&mut world).run(&mut world);
        let snapshot = capture_lighting_2d(&world).unwrap();
        let [captured] = snapshot.spot_lights() else {
            panic!("one valid spotlight")
        };
        assert!(captured.direction.abs_diff_eq(Vec2::Y, 1e-5));
        assert!(
            captured
                .light
                .position
                .abs_diff_eq(Vec2::new(4.0, 5.0), 1e-5)
        );
        assert_eq!(captured.light.radius, spot.radius);
        assert_eq!(captured.inner_cos, spot.inner_angle.cos());
        assert_eq!(captured.outer_cos, spot.outer_angle.cos());
    }
}
