//! World-space lighting for the composited 2D scene layer.

#[cfg(feature = "wgpu")]
use std::sync::{Mutex, PoisonError, Weak};
use std::{cell::RefCell, sync::Arc};

use nara_core::{Color, Vec2, Vec3};
use nara_ecs::{
    Component, Entity, Resource, With, World,
    bevy_ecs::{query::QueryState, world::WorldId},
};
use nara_render_core::{ExtractedView, ViewMapping2d};
#[cfg(feature = "wgpu")]
use nara_render_core::{RenderTarget, RenderViewId};
pub use nara_render_data::{LightOccluder2d, Lighting2d, PointLight2d, SpotLight2d, Unlit2d};
use nara_render_data::{ParallaxLayer2d, RenderLayers};
#[cfg(test)]
use nara_scene::spatial::Transform2d;
use nara_scene::spatial::{GlobalTransform2d, InheritedVisibility};

use crate::camera::{CameraLayers2d, parallax};

/// Point and spot lights share this budget in each view.
pub const MAX_LIGHTS_2D: usize = 512;
pub(crate) const MAX_LIGHT_OCCLUDERS: usize = 128;
const MAX_OCCLUDER_VERTICES: usize = 64;
pub(crate) const SHADOW_OVERSCAN: f32 = 0.2;
const MAX_HDR_CHANNEL: f32 = 65_504.0;

/// Shadow settings shared by the point and spot lights on an entity.
#[derive(Debug, Clone, Copy, PartialEq, Component)]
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

/// Geometry for a [`LightOccluder2d`]. Rectangles use the authored half extents.
/// Polygon vertices are local to the entity, and the final edge closes the polygon.
#[derive(Debug, Default, Clone, PartialEq, Component)]
#[require(LightOccluder2d)]
pub enum LightOccluderShape2d {
    #[default]
    Rect,
    Polygon(Vec<Vec2>),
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
        if !valid_polygon(&vertices) {
            return Err(InvalidOccluderPolygon);
        }
        Ok(Self::Polygon(vertices))
    }
}

/// Global fallback when a view has no authored [`Lighting2d`].
#[derive(Debug, Default, Clone, Copy, Resource)]
pub struct LightingDefaults2d(pub Lighting2d);

/// Usage of a 2D lighting budget after the view's eligibility filters.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct LightingBudgetCount2d {
    /// Eligible entries before selection enforces the budget.
    pub submitted: usize,
    /// Entries selected for GPU lighting.
    pub applied: usize,
}

impl LightingBudgetCount2d {
    #[must_use]
    pub const fn dropped(self) -> usize {
        self.submitted.saturating_sub(self.applied)
    }
}

/// Point and spot lights compete for the same slots. Occluders have a separate budget and
/// compete only if their bounds overlap a selected light's influence.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct LightingStats2d {
    pub point_lights: LightingBudgetCount2d,
    pub spot_lights: LightingBudgetCount2d,
    pub occluders: LightingBudgetCount2d,
}

impl LightingStats2d {
    #[must_use]
    pub const fn has_overflow(self) -> bool {
        self.point_lights.dropped() != 0
            || self.spot_lights.dropped() != 0
            || self.occluders.dropped() != 0
    }
}

/// Budget usage recorded for a view and its physical output destination.
#[cfg(feature = "wgpu")]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ViewLightingStats2d {
    pub view: RenderViewId,
    pub target: RenderTarget,
    pub counts: LightingStats2d,
}

/// World resource for inspecting the latest recorded 2D lighting passes.
///
/// The sprite rendering plugin installs it. Views that encode a lighting pass publish their
/// counts, including views within budget. Results expire when the renderer begins a new
/// submission, aborts the current one, or clears its device caches.
#[cfg(feature = "wgpu")]
#[derive(Debug, Default, Clone, Resource)]
pub struct LightingDiagnostics2d(Arc<Mutex<RecordedLightingStats>>);

#[cfg(feature = "wgpu")]
#[derive(Debug, Default)]
struct RecordedLightingStats {
    // The pass can expire these stats by dropping its token without accessing the world.
    frame: Weak<()>,
    views: Vec<ViewLightingStats2d>,
}

#[cfg(feature = "wgpu")]
impl LightingDiagnostics2d {
    #[must_use]
    pub fn views(&self) -> Vec<ViewLightingStats2d> {
        let recorded = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(_frame) = recorded.frame.upgrade() {
            recorded.views.clone()
        } else {
            Vec::new()
        }
    }

    pub(crate) fn record(&self, frame: &Arc<()>, stats: ViewLightingStats2d) {
        let mut recorded = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let frame = Arc::downgrade(frame);
        if !recorded.frame.ptr_eq(&frame) {
            recorded.frame = frame;
            recorded.views.clear();
        }
        if let Some(previous) = recorded
            .views
            .iter_mut()
            .find(|previous| previous.view == stats.view && previous.target == stats.target)
        {
            *previous = stats;
        } else {
            recorded.views.push(stats);
        }
    }
}

fn capture_point(light: &PointLight2d, position: Vec2) -> Option<ExtractedPointLight2d> {
    if !position.is_finite()
        || !light.radius.is_finite()
        || light.radius <= 0.0
        || !light.intensity.is_finite()
        || light.intensity <= 0.0
    {
        return None;
    }
    let radiance =
        (nonnegative_rgb(light.color)? * light.intensity).min(Vec3::splat(MAX_HDR_CHANNEL));
    (radiance != Vec3::ZERO).then_some(ExtractedPointLight2d {
        position,
        radius: light.radius,
        radiance,
        shadow: LightShadow2d::default(),
    })
}

fn capture_spot(spot: &SpotLight2d, transform: &GlobalTransform2d) -> Option<ExtractedSpotLight2d> {
    let direction = spot.world_direction(transform)?;
    let light = capture_point(
        &PointLight2d {
            color: spot.color,
            intensity: spot.intensity,
            radius: spot.radius,
        },
        transform.translation(),
    )?;
    Some(ExtractedSpotLight2d {
        light,
        direction,
        inner_cos: spot.inner_angle.cos(),
        outer_cos: spot.outer_angle.cos(),
    })
}

fn capture_occluder(
    blocker: &LightOccluder2d,
    shape: Option<&LightOccluderShape2d>,
    transform: &GlobalTransform2d,
) -> Option<ExtractedLightOccluder2d> {
    if let Some(LightOccluderShape2d::Polygon(vertices)) = shape {
        let vertices = if vertices.len() >= 4 && vertices.first() == vertices.last() {
            &vertices[..vertices.len() - 1]
        } else {
            vertices.as_slice()
        };
        if !valid_polygon(vertices) || transform.affine().matrix2.determinant() == 0.0 {
            return None;
        }
        let points: Arc<[Vec2]> = vertices
            .iter()
            .map(|&point| transform.affine().transform_point2(point))
            .collect();
        if points.iter().any(|point| !point.is_finite()) {
            return None;
        }
        let (min, max) = points.iter().fold(
            (Vec2::splat(f32::INFINITY), Vec2::splat(f32::NEG_INFINITY)),
            |(min, max), &point| (min.min(point), max.max(point)),
        );
        return min.cmplt(max).all().then_some(ExtractedLightOccluder2d {
            min,
            max,
            polygon: Some(points),
            translation: Vec2::ZERO,
        });
    }
    if !blocker.half_extents.is_finite() || blocker.half_extents.min_element() <= 0.0 {
        return None;
    }
    let linear = transform.affine().matrix2;
    let half_extents =
        linear.x_axis.abs() * blocker.half_extents.x + linear.y_axis.abs() * blocker.half_extents.y;
    let center = transform.translation();
    let min = center - half_extents;
    let max = center + half_extents;
    (min.is_finite() && max.is_finite() && min.cmplt(max).all())
        .then_some(ExtractedLightOccluder2d::rect(min, max))
}

fn valid_polygon(points: &[Vec2]) -> bool {
    if !(3..=MAX_OCCLUDER_VERTICES).contains(&points.len())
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

/// A point light captured in world space.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ExtractedPointLight2d {
    pub position: Vec2,
    pub radius: f32,
    pub radiance: Vec3,
    pub shadow: LightShadow2d,
}

/// A spotlight captured with its world-space direction and angular falloff bounds.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ExtractedSpotLight2d {
    pub light: ExtractedPointLight2d,
    pub direction: Vec2,
    pub inner_cos: f32,
    pub outer_cos: f32,
}

/// A captured shadow blocker with conservative world-space bounds.
#[derive(Debug, Clone, PartialEq)]
pub struct ExtractedLightOccluder2d {
    pub min: Vec2,
    pub max: Vec2,
    polygon: Option<Arc<[Vec2]>>,
    translation: Vec2,
}

impl ExtractedLightOccluder2d {
    fn rect(min: Vec2, max: Vec2) -> Self {
        Self {
            min,
            max,
            polygon: None,
            translation: Vec2::ZERO,
        }
    }

    /// World-space outline in winding order. The final edge closes the outline.
    pub fn vertices(&self) -> impl Iterator<Item = Vec2> + '_ {
        let [min, max] = [self.min, self.max];
        let rect = [min, Vec2::new(max.x, min.y), max, Vec2::new(min.x, max.y)];
        let polygon = self.polygon.as_deref().unwrap_or(&[]);
        rect.into_iter()
            .take(if self.polygon.is_none() {
                rect.len()
            } else {
                0
            })
            .chain(polygon.iter().map(|point| *point + self.translation))
    }

    fn translated(&self, min: Vec2, max: Vec2) -> Self {
        Self {
            min,
            max,
            polygon: self.polygon.clone(),
            translation: if self.polygon.is_some() {
                min - self.min
            } else {
                Vec2::ZERO
            },
        }
    }

    pub(crate) fn overlaps_light(&self, light: ExtractedPointLight2d) -> bool {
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
    stats: LightingStats2d,
    #[cfg(feature = "wgpu")]
    diagnostics: Option<LightingDiagnostics2d>,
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

    /// Returns the eligible and budgeted counts from this capture.
    #[must_use]
    pub fn stats(&self) -> LightingStats2d {
        self.0.stats
    }

    #[cfg(feature = "wgpu")]
    pub(crate) fn diagnostics(&self) -> Option<&LightingDiagnostics2d> {
        self.0.diagnostics.as_ref()
    }
}

/// Captures illumination for the default render layer using the completed 2D spatial state.
///
/// Budgets local lights and relevant blockers in ascending entity ID order. Neutral ambient
/// with an empty light list returns `None`.
#[must_use]
pub fn capture_lighting_2d(world: &World) -> Option<LightingSnapshot2d> {
    let sources = LightingSources::capture(world);
    sources.select(None, RenderLayers::DEFAULT, sources.ambient, |_, point| {
        point
    })
}

/// Captures illumination for a 2D view. Lights sharing its render layers are ordered by
/// viewport overlap, distance and strength. Blockers prioritize the viewport and the lights
/// that illuminate it.
#[must_use]
pub fn capture_view_lighting_2d(world: &World, view: &ExtractedView) -> Option<LightingSnapshot2d> {
    LightingSources::capture(world).for_view(world, view)
}

pub(crate) struct LightingSources {
    ambient: Vec3,
    lights: Vec<LightSource<LocalLight>>,
    occluders: Vec<LightSource<ExtractedLightOccluder2d>>,
    has_parallax: bool,
    #[cfg(feature = "wgpu")]
    diagnostics: Option<LightingDiagnostics2d>,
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

    fn positioned(mut self, position: Vec2) -> Option<Self> {
        let point = match &mut self {
            Self::Point(point) => point,
            Self::Spot(spot) => &mut spot.light,
        };
        point.position = position;
        point.position.is_finite().then_some(self)
    }

    fn with_shadow(mut self, shadow: Option<&LightShadow2d>) -> Self {
        if let Some(&shadow) = shadow {
            let light = match &mut self {
                Self::Point(light) => light,
                Self::Spot(spot) => &mut spot.light,
            };
            light.shadow = LightShadow2d {
                source_radius: if shadow.source_radius.is_finite() {
                    shadow.source_radius.clamp(0.0, light.radius)
                } else {
                    0.0
                },
                ..shadow
            };
        }
        self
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
        let ambient = world
            .get::<Lighting2d>(view.camera_entity)
            .and_then(|settings| ambient_radiance(settings.ambient))
            .unwrap_or(self.ambient);
        self.select(Some(mapping), layers, ambient, |entity, point| {
            if self.has_parallax
                && let Some(pose) = parallax::world_placement(world, entity, mapping)
            {
                pose.place(point)
            } else {
                point
            }
        })
    }

    fn select(
        &self,
        mapping: Option<ViewMapping2d>,
        layers: RenderLayers,
        ambient: Vec3,
        place: impl Fn(Entity, Vec2) -> Vec2,
    ) -> Option<LightingSnapshot2d> {
        let mut lights = Vec::new();
        let mut stats = LightingStats2d::default();
        for source in self
            .lights
            .iter()
            .filter(|source| layers.intersects(source.layers))
        {
            let Some(light) = source
                .value
                .positioned(place(source.entity, source.value.influence().position))
            else {
                continue;
            };
            match light {
                LocalLight::Point(_) => stats.point_lights.submitted += 1,
                LocalLight::Spot(_) => stats.spot_lights.submitted += 1,
            }
            let rank = mapping.map_or((false, 0.0, 0.0), |mapping| {
                light_rank(mapping, light.influence())
            });
            lights.push((
                (
                    rank,
                    source.entity.to_bits(),
                    matches!(light, LocalLight::Spot(_)),
                ),
                light,
            ));
        }
        if lights.is_empty() && ambient == Vec3::ONE {
            return None;
        }

        lights.sort_unstable_by(|(left, _), (right, _)| {
            left.partial_cmp(right).unwrap_or(std::cmp::Ordering::Equal)
        });
        lights.truncate(MAX_LIGHTS_2D);

        let view_bounds = mapping.and_then(|mapping| view_world_bounds(mapping, 0.0));
        let shadow_bounds = mapping.and_then(|mapping| view_world_bounds(mapping, SHADOW_OVERSCAN));
        let mut blockers = Vec::new();
        if lights
            .iter()
            .any(|(_, light)| light.influence().shadow.casts_shadows)
        {
            for source in self
                .occluders
                .iter()
                .filter(|source| layers.intersects(source.layers))
            {
                let min = place(source.entity, source.value.min);
                let max = place(source.entity, source.value.max);
                let overlaps =
                    |(lower, upper): (Vec2, Vec2)| min.cmple(upper).all() && lower.cmple(max).all();
                if !min.is_finite()
                    || !max.is_finite()
                    || !min.cmplt(max).all()
                    || shadow_bounds.is_some_and(|bounds| !overlaps(bounds))
                {
                    continue;
                }
                let blocker = source.value.translated(min, max);
                // Visible lights sort first, so the first overlapping shadow caster also
                // tells us whether the blocker can affect a receiver in this view.
                let Some((((offscreen_light, _, _), _, _), _)) =
                    lights.iter().find(|(_, light)| {
                        let light = light.influence();
                        light.shadow.casts_shadows && blocker.overlaps_light(light)
                    })
                else {
                    continue;
                };
                let offscreen_blocker = view_bounds.is_some_and(|bounds| !overlaps(bounds));
                stats.occluders.submitted += 1;
                insert_bounded(
                    &mut blockers,
                    (*offscreen_light, offscreen_blocker, source.entity.to_bits()),
                    blocker,
                    MAX_LIGHT_OCCLUDERS,
                );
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
        stats.point_lights.applied = point_lights.len();
        stats.spot_lights.applied = spot_lights.len();
        stats.occluders.applied = blockers.len();
        Some(LightingSnapshot2d(Arc::new(LightingData {
            ambient,
            point_lights,
            spot_lights,
            occluders: blockers.into_iter().map(|(_, blocker)| blocker).collect(),
            stats,
            #[cfg(feature = "wgpu")]
            diagnostics: self.diagnostics.clone(),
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
    parallax: Option<QueryState<(), With<ParallaxLayer2d>>>,
}

impl LightingExtractor2d {
    fn capture(&mut self, world: &World) -> LightingSources {
        let ambient = world
            .get_resource::<LightingDefaults2d>()
            .and_then(|settings| ambient_radiance(settings.0.ambient))
            .unwrap_or(Vec3::ONE);
        let mut lights = Vec::new();
        lights.extend(capture_sources(
            &mut self.points,
            world,
            |entity, light, transform| {
                capture_point(light, transform.translation())
                    .map(|light| LocalLight::Point(light).with_shadow(world.get(entity)))
            },
        ));
        lights.extend(capture_sources(
            &mut self.spots,
            world,
            |entity, light, transform| {
                capture_spot(light, transform)
                    .map(|light| LocalLight::Spot(light).with_shadow(world.get(entity)))
            },
        ));
        let occluders = if !lights
            .iter()
            .any(|light| light.value.influence().shadow.casts_shadows)
        {
            Vec::new()
        } else {
            capture_sources(&mut self.blockers, world, |entity, blocker, transform| {
                capture_occluder(blocker, world.get(entity), transform)
            })
        };
        LightingSources {
            ambient,
            has_parallax: !lights.is_empty() && self.has_parallax(world),
            lights,
            occluders,
            #[cfg(feature = "wgpu")]
            diagnostics: world.get_resource::<LightingDiagnostics2d>().cloned(),
        }
    }

    fn has_parallax(&mut self, world: &World) -> bool {
        let query = if let Some(query) = &mut self.parallax {
            query.update_archetypes(world);
            query
        } else if let Some(query) = QueryState::try_new(world) {
            self.parallax.insert(query)
        } else {
            return false;
        };
        query.iter_manual(world).next().is_some()
    }
}

fn ambient_radiance(color: Color) -> Option<Vec3> {
    nonnegative_rgb(color).map(|rgb| rgb.min(Vec3::splat(MAX_HDR_CHANNEL)))
}

fn capture_sources<C: Component, T>(
    query: &mut Option<QueryState<SourceQuery<C>>>,
    world: &World,
    capture: impl Fn(Entity, &C, &GlobalTransform2d) -> Option<T>,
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
                value: capture(entity, component, transform)?,
            })
        })
        .collect()
}

pub(crate) fn view_world_bounds(mapping: ViewMapping2d, overscan: f32) -> Option<(Vec2, Vec2)> {
    let matrix = mapping.clip_to_world_matrix();
    let center = matrix.z_axis.truncate();
    let half_extent =
        (matrix.x_axis.truncate().abs() + matrix.y_axis.truncate().abs()) * (1.0 + 2.0 * overscan);
    let (min, max) = (center - half_extent, center + half_extent);
    (min.is_finite() && max.is_finite() && min.cmplt(max).all()).then_some((min, max))
}

fn light_rank(mapping: ViewMapping2d, light: ExtractedPointLight2d) -> (bool, f64, f32) {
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
    (
        !overlaps,
        offset.length() - radius,
        -light.radiance.max_element(),
    )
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
        let blocker = ExtractedLightOccluder2d::rect(Vec2::new(3.0, 4.0), Vec2::new(5.0, 6.0));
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
                    shadow: LightShadow2d::default(),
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
            let blocker =
                ExtractedLightOccluder2d::rect(Vec2::splat(corner), Vec2::splat(corner.next_up()));
            assert!(!blocker.overlaps_light(ExtractedPointLight2d {
                position: Vec2::ZERO,
                radius,
                radiance: Vec3::ONE,
                shadow: LightShadow2d::default(),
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
            &[ExtractedLightOccluder2d::rect(
                Vec2::new(1.5, -0.5),
                Vec2::new(2.5, 0.5)
            )]
        );
    }

    #[test]
    fn neutral_ambient_hidden_lights_and_invalid_inputs_skip_lighting() {
        let mut world = World::new();
        assert!(capture_lighting_2d(&world).is_none());
        world.insert_resource(LightingDefaults2d(Lighting2d {
            ambient: Color::rgb(1.0, f32::INFINITY, 0.0),
        }));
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

        world.resource_mut::<LightingDefaults2d>().0.ambient =
            Color::rgba(-1.0, 0.25, 2.0, f32::NAN);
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
        for index in 0..MAX_LIGHTS_2D + 4 {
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
        assert_eq!(snapshot.point_lights().len(), MAX_LIGHTS_2D);
        let stats = snapshot.stats();
        assert_eq!(stats.point_lights.submitted, MAX_LIGHTS_2D + 4);
        assert_eq!(stats.point_lights.applied, MAX_LIGHTS_2D);
        assert_eq!(stats.point_lights.dropped(), 4);
        assert_eq!(stats.occluders.submitted, MAX_LIGHT_OCCLUDERS + 4);
        assert_eq!(stats.occluders.applied, MAX_LIGHT_OCCLUDERS);
        assert_eq!(stats.occluders.dropped(), 4);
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
        for index in 0..MAX_LIGHTS_2D + 4 {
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
        assert_eq!(snapshot.point_lights().len(), MAX_LIGHTS_2D);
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
    fn view_lighting_follows_parallax_emitters_and_blockers() {
        use nara_render_core::{RenderTarget, RenderViewId, ViewportRect};

        let mut world = World::new();
        let authored = Vec2::new(50.0, 60.0);
        let layer = world
            .spawn((
                Transform2d::from_translation(authored),
                ParallaxLayer2d {
                    factor: Vec2::splat(0.5),
                    offset: Vec2::ONE,
                },
            ))
            .id();
        let child = world
            .spawn((
                ChildOf(layer),
                PointLight2d::default(),
                SpotLight2d::default(),
                LightOccluder2d::default(),
            ))
            .id();
        spatial_schedule(&mut world).run(&mut world);

        let camera = world.spawn_empty().id();
        let viewport = ViewportRect::new(0, 0, 16, 16).unwrap();
        let sources = LightingSources::capture(&world);
        for center in [Vec2::ZERO, Vec2::new(8.0, -4.0)] {
            let mapping = ViewMapping2d::orthographic(
                nara_core::Mat3::from_translation(center),
                16.0,
                viewport,
            )
            .unwrap();
            let view = ExtractedView::from_camera(
                RenderViewId::try_acquire().unwrap(),
                camera,
                RenderTarget::PrimaryWindow,
                viewport,
                mapping,
                0,
                None,
            );
            let snapshot = sources.for_view(&world, &view).unwrap();
            let expected = Vec2::ONE + center * 0.5;
            assert_eq!(snapshot.point_lights()[0].position, expected);
            assert_eq!(snapshot.spot_lights()[0].light.position, expected);
            assert_eq!(snapshot.occluders()[0].min, expected - Vec2::splat(0.5));
            assert_eq!(snapshot.occluders()[0].max, expected + Vec2::splat(0.5));
        }
        assert_eq!(
            world.get::<GlobalTransform2d>(child).unwrap().translation(),
            authored
        );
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
    #[test]
    fn eligible_offscreen_blockers_cannot_starve_the_visible_blocker() {
        use nara_render_core::{RenderTarget, RenderViewId, ViewportRect};

        let mut world = World::new();
        let camera = world.spawn_empty().id();
        world.spawn(PointLight2d {
            radius: 2.0,
            ..Default::default()
        });
        world.spawn((
            PointLight2d {
                radius: 0.65,
                ..Default::default()
            },
            Transform2d::from_xy(13.0, 0.0),
        ));
        let mut blockers: Vec<_> = (0..=MAX_LIGHT_OCCLUDERS)
            .map(|_| {
                world
                    .spawn((LightOccluder2d::default(), Transform2d::from_xy(13.0, 0.0)))
                    .id()
            })
            .collect();
        blockers.sort_unstable_by_key(|entity| entity.to_bits());
        world
            .entity_mut(*blockers.last().unwrap())
            .insert(Transform2d::default());
        spatial_schedule(&mut world).run(&mut world);
        let viewport = ViewportRect::new(0, 0, 32, 32).unwrap();
        let view = ExtractedView::from_camera(
            RenderViewId::try_acquire().unwrap(),
            camera,
            RenderTarget::PrimaryWindow,
            viewport,
            ViewMapping2d::orthographic(nara_core::Mat3::IDENTITY, 20.0, viewport).unwrap(),
            0,
            None,
        );
        let capture = capture_view_lighting_2d(&world, &view).unwrap();
        assert_eq!(capture.stats().occluders.dropped(), 1);
        assert_eq!(capture.occluders()[0].min, Vec2::splat(-0.5));
        assert_eq!(capture.occluders()[1].min, Vec2::new(12.5, -0.5));
    }

    #[test]
    fn equal_distance_lights_sort_by_strength_then_entity_id() {
        use nara_render_core::{RenderTarget, RenderViewId, ViewportRect};

        let mut world = World::new();
        let camera = world.spawn_empty().id();
        world.spawn(PointLight2d {
            radius: 1.0,
            intensity: 0.1,
            ..Default::default()
        });
        let mut equally_bright = [Vec2::X, Vec2::NEG_X].map(|position| {
            let light = PointLight2d {
                radius: 2.0,
                intensity: 0.8,
                ..Default::default()
            };
            (
                world
                    .spawn((light, Transform2d::from_translation(position)))
                    .id(),
                position,
            )
        });
        equally_bright.sort_unstable_by_key(|(entity, _)| entity.to_bits());
        spatial_schedule(&mut world).run(&mut world);
        let viewport = ViewportRect::new(0, 0, 32, 32).unwrap();
        let view = ExtractedView::from_camera(
            RenderViewId::try_acquire().unwrap(),
            camera,
            RenderTarget::PrimaryWindow,
            viewport,
            ViewMapping2d::orthographic(nara_core::Mat3::IDENTITY, 4.0, viewport).unwrap(),
            0,
            None,
        );
        let snapshot = capture_view_lighting_2d(&world, &view).unwrap();
        let ordered: Vec<_> = snapshot
            .point_lights()
            .iter()
            .map(|light| light.position)
            .collect();
        assert_eq!(
            ordered,
            [equally_bright[0].1, equally_bright[1].1, Vec2::ZERO]
        );
    }
    #[test]
    fn polygon_capture_preserves_a_concave_outline_under_affine_transform() {
        let points = [
            Vec2::ZERO,
            Vec2::new(4.0, 0.0),
            Vec2::ONE,
            Vec2::new(0.0, 4.0),
        ];
        let closed = points.into_iter().chain([points[0]]).collect();
        let polygon = LightOccluderShape2d::polygon(closed).unwrap();
        let mut world = World::new();
        let blocker = world
            .spawn((
                polygon,
                Transform2d::from_xy(2.0, 3.0)
                    .with_scale(Vec2::new(-2.0, 0.5))
                    .with_rotation(std::f32::consts::FRAC_PI_4),
            ))
            .id();
        world.spawn(PointLight2d::default());
        spatial_schedule(&mut world).run(&mut world);
        let snapshot = capture_lighting_2d(&world).unwrap();
        let [blocker_shape] = snapshot.occluders() else {
            panic!("expected the polygon")
        };
        let affine = world.get::<GlobalTransform2d>(blocker).unwrap().affine();
        let transformed = points.map(|point| affine.transform_point2(point));
        assert_eq!(blocker_shape.vertices().collect::<Vec<_>>(), transformed);
        for point in transformed {
            assert!(point.cmpge(blocker_shape.min).all() && point.cmple(blocker_shape.max).all());
        }
    }

    #[test]
    fn rejects_invalid_polygon_inputs() {
        let crossing = vec![
            Vec2::ZERO,
            Vec2::new(2.0, 2.0),
            Vec2::new(0.0, 3.0),
            Vec2::new(2.0, 0.0),
        ];
        for points in [
            vec![Vec2::ZERO, Vec2::X],
            vec![Vec2::ZERO, Vec2::X, Vec2::X * 2.0],
            vec![Vec2::ZERO, Vec2::X, Vec2::NAN],
            vec![Vec2::ZERO; MAX_OCCLUDER_VERTICES + 1],
            crossing,
        ] {
            assert_eq!(
                LightOccluderShape2d::polygon(points),
                Err(InvalidOccluderPolygon)
            );
        }
    }

    #[test]
    fn disabled_shadow_casters_do_not_select_blockers() {
        let mut world = World::new();
        world.spawn((
            PointLight2d::default(),
            LightShadow2d {
                casts_shadows: false,
                source_radius: 1.0,
            },
        ));
        world.spawn(LightOccluder2d::default());
        spatial_schedule(&mut world).run(&mut world);
        let snapshot = capture_lighting_2d(&world).unwrap();
        assert!(!snapshot.point_lights()[0].shadow.casts_shadows);
        assert!(snapshot.occluders().is_empty());
    }
}
