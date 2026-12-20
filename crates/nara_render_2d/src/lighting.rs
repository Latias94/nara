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
pub use nara_render_data::{
    DirectionalLight2d, InvalidOccluderPolygon, LightOccluder2d, LightOccluderShape2d,
    LightShadow2d, Lighting2d, PointLight2d, SpotLight2d, Unlit2d,
};
use nara_render_data::{ParallaxLayer2d, RenderLayers};
#[cfg(test)]
use nara_scene::spatial::Transform2d;
use nara_scene::spatial::{GlobalTransform2d, InheritedVisibility};

use crate::camera::{CameraLayers2d, parallax};

mod tilemap;
pub use tilemap::TilemapOccluder2d;

/// Point and spot lights share this budget in each view.
/// Each 16x16 tile stores 32 mask words (32 MiB at WebGPU Core's 8192²).
/// Two 16-lane Z groups write disjoint words with no workgroup storage.
/// The 1,024 local lights occupy 48 KiB in a separate storage binding.
pub const MAX_LIGHTS_2D: usize = 1_024;
/// Each view keeps the brightest directional lights by peak radiance, breaking ties by
/// ascending entity ID. Their uniform array is independent of the local light bitsets.
pub const MAX_DIRECTIONAL_LIGHTS_2D: usize = 8;
// CPU contours rasterize into the fixed-size shadow field before GPU dispatch.
pub(crate) const MAX_LIGHT_OCCLUDERS: usize = 1_024;
#[cfg(test)]
const MAX_OCCLUDER_VERTICES: usize = LightOccluderShape2d::MAX_VERTICES;
pub(crate) const SHADOW_OVERSCAN: f32 = 0.2;
const MAX_HDR_CHANNEL: f32 = 65_504.0;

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

/// Point and spot lights share local slots. Directional lights have their own budget.
/// Occluders compete only within the selected shadow casters' influence.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct LightingStats2d {
    pub directional_lights: LightingBudgetCount2d,
    pub point_lights: LightingBudgetCount2d,
    pub spot_lights: LightingBudgetCount2d,
    pub occluders: LightingBudgetCount2d,
}

impl LightingStats2d {
    #[must_use]
    pub const fn has_overflow(self) -> bool {
        self.directional_lights.dropped() != 0
            || self.point_lights.dropped() != 0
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
        let vertices = vertices.as_slice();
        if transform.affine().matrix2.determinant() == 0.0 {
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

/// Parallel illumination with a normalized world-space direction of ray travel.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ExtractedDirectionalLight2d {
    pub direction: Vec2,
    pub radiance: Vec3,
    pub elevation: f32,
    pub shadow_distance: f32,
    pub angular_radius: f32,
    pub casts_shadows: bool,
}

fn capture_directional(
    light: &DirectionalLight2d,
    transform: &GlobalTransform2d,
) -> Option<ExtractedDirectionalLight2d> {
    let direction = light.world_direction(transform)?;
    let radiance =
        (nonnegative_rgb(light.color)? * light.intensity).min(Vec3::splat(MAX_HDR_CHANNEL));
    (radiance != Vec3::ZERO).then_some(ExtractedDirectionalLight2d {
        direction,
        radiance,
        elevation: light.elevation,
        shadow_distance: light.shadow_distance,
        angular_radius: light.angular_radius,
        casts_shadows: light.casts_shadows && light.shadow_distance > 0.0,
    })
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
    directional_lights: Vec<ExtractedDirectionalLight2d>,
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
    pub fn directional_lights(&self) -> &[ExtractedDirectionalLight2d] {
        &self.0.directional_lights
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
    directional: Vec<LightSource<ExtractedDirectionalLight2d>>,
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
        let mut directional_lights = Vec::new();
        for source in self
            .directional
            .iter()
            .filter(|source| layers.intersects(source.layers))
        {
            stats.directional_lights.submitted += 1;
            if directional_lights.len() < MAX_DIRECTIONAL_LIGHTS_2D {
                directional_lights.push(source.value);
            }
        }
        stats.directional_lights.applied = directional_lights.len();
        if lights.is_empty() && directional_lights.is_empty() && ambient == Vec3::ONE {
            return None;
        }

        lights.sort_unstable_by(|(left, _), (right, _)| {
            left.partial_cmp(right).unwrap_or(std::cmp::Ordering::Equal)
        });
        lights.truncate(MAX_LIGHTS_2D);

        let view_bounds = mapping.and_then(|mapping| view_world_bounds(mapping, 0.0));
        let shadow_bounds = mapping.and_then(|mapping| view_world_bounds(mapping, SHADOW_OVERSCAN));
        let mut blockers = Vec::new();
        let sweeps: Vec<_> = directional_lights
            .iter()
            .filter(|light| light.casts_shadows)
            .map(|light| directional_shadow_region(mapping, *light))
            .collect();
        if !sweeps.is_empty()
            || lights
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
                let offscreen_light = if sweeps.iter().any(|overlaps| overlaps(min, max)) {
                    false
                } else if let Some((((offscreen, _, _), _, _), _)) =
                    lights.iter().find(|(_, light)| {
                        let light = light.influence();
                        light.shadow.casts_shadows && blocker.overlaps_light(light)
                    })
                {
                    *offscreen
                } else {
                    continue;
                };
                let offscreen_blocker = view_bounds.is_some_and(|bounds| !overlaps(bounds));
                stats.occluders.submitted += 1;
                blockers.push((
                    (offscreen_light, offscreen_blocker, source.entity.to_bits()),
                    blocker,
                ));
                // Bound temporary storage even in a heavily over-budget city. Partition
                // in batches instead of shifting up to 1,024 contours on each insertion.
                if blockers.len() == 2 * MAX_LIGHT_OCCLUDERS {
                    blockers.select_nth_unstable_by_key(MAX_LIGHT_OCCLUDERS, |entry| entry.0);
                    blockers.truncate(MAX_LIGHT_OCCLUDERS);
                }
            }
            blockers.sort_unstable_by_key(|entry| entry.0);
            blockers.truncate(MAX_LIGHT_OCCLUDERS);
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
            directional_lights,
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
    directional: Option<QueryState<SourceQuery<DirectionalLight2d>>>,
    points: Option<QueryState<SourceQuery<PointLight2d>>>,
    spots: Option<QueryState<SourceQuery<SpotLight2d>>>,
    blockers: Option<QueryState<SourceQuery<LightOccluder2d>>>,
    tilemaps: Option<QueryState<SourceQuery<TilemapOccluder2d>>>,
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
        let mut directional = capture_with_layers(
            &mut self.directional,
            world,
            |sun, layers| {
                sun.render_layers
                    .intersection(layers.unwrap_or(RenderLayers::ALL))
            },
            |_, light, transform| capture_directional(light, transform),
        );
        directional.sort_unstable_by(|a, b| {
            b.value
                .radiance
                .max_element()
                .total_cmp(&a.value.radiance.max_element())
                .then_with(|| a.entity.to_bits().cmp(&b.entity.to_bits()))
        });
        let occluders = if !directional.iter().any(|source| source.value.casts_shadows)
            && !lights
                .iter()
                .any(|light| light.value.influence().shadow.casts_shadows)
        {
            Vec::new()
        } else {
            let mut blockers =
                capture_sources(&mut self.blockers, world, |entity, blocker, transform| {
                    capture_occluder(blocker, world.get(entity), transform)
                });
            let groups = capture_sources(&mut self.tilemaps, world, |entity, cache, transform| {
                Some(cache.capture(world.get::<crate::tilemap::Tilemap>(entity)?, transform))
            });
            for group in groups {
                blockers.extend(group.value.into_iter().map(|value| LightSource {
                    entity: group.entity,
                    layers: group.layers,
                    value,
                }));
            }
            blockers
        };
        LightingSources {
            ambient,
            has_parallax: (!lights.is_empty() || !occluders.is_empty()) && self.has_parallax(world),
            directional,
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
    capture_with_layers(
        query,
        world,
        |_, layers| layers.unwrap_or_default(),
        capture,
    )
}

fn capture_with_layers<C: Component, T>(
    query: &mut Option<QueryState<SourceQuery<C>>>,
    world: &World,
    layers: impl Fn(&C, Option<RenderLayers>) -> RenderLayers,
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
            let layers = layers(component, world.get::<RenderLayers>(entity).copied());
            if layers == RenderLayers::NONE {
                return None;
            }
            Some(LightSource {
                entity,
                layers,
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

// Project the swept viewport and blocker onto their edge normals. The far end
// expands by the penumbra radius. Without a view all receivers are eligible.
fn directional_shadow_region(
    mapping: Option<ViewMapping2d>,
    light: ExtractedDirectionalLight2d,
) -> impl Fn(Vec2, Vec2) -> bool {
    let intervals = mapping.map(|mapping| {
        let matrix = mapping.clip_to_world_matrix();
        let center = matrix.z_axis.truncate().as_dvec2();
        let x = matrix.x_axis.truncate().as_dvec2();
        let y = matrix.y_axis.truncate().as_dvec2();
        let direction = light.direction.as_dvec2();
        let distance = f64::from(light.shadow_distance);
        let radius = distance * f64::from(light.angular_radius.tan());
        [
            Vec2::X.as_dvec2(),
            Vec2::Y.as_dvec2(),
            x.perp(),
            y.perp(),
            direction.perp(),
        ]
        .map(|axis| {
            let start = center.dot(axis);
            let half = x.dot(axis).abs() + y.dot(axis).abs();
            let end = start - direction.dot(axis) * distance;
            let padding = radius * axis.length();
            (
                axis,
                start.min(end - padding) - half,
                start.max(end + padding) + half,
            )
        })
    });
    move |min, max| {
        intervals.as_ref().is_none_or(|axes| {
            let center = (min.as_dvec2() + max.as_dvec2()) * 0.5;
            let half = (max.as_dvec2() - min.as_dvec2()) * 0.5;
            axes.iter().all(|&(axis, lo, hi)| {
                let mid = center.dot(axis);
                let span = half.dot(axis.abs());
                mid + span >= lo && mid - span <= hi
            })
        })
    }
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

#[cfg(test)]
#[path = "../tests/unit/lighting/tests.rs"]
mod tests;
