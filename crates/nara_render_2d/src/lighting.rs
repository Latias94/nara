//! World-space lighting for the composited 2D scene layer.

#[cfg(feature = "wgpu")]
use std::sync::{Mutex, Weak};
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
    DirectionalLight2d, Emissive2d, InvalidOccluderPolygon, LightBlendMode2d, LightInfluence2d,
    LightMaskChannel2d, LightOccluder2d, LightOccluderOptions2d, LightOccluderShape2d,
    LightReceiver2d, LightShadow2d, LightSurface2d, LightTransmittance2d, LightZRange2d,
    Lighting2d, LightingRaster2d, LightingSnap2d, LocalLightOptics2d, Msaa2d, PointLight2d,
    SelfShadow2d, SpotLight2d, TilemapOccluderSource2d, Unlit2d,
};
use nara_render_data::{ParallaxLayer2d, RenderLayers};
#[cfg(test)]
use nara_scene::spatial::Transform;
use nara_scene::spatial::{GlobalTransform, InheritedVisibility};

use crate::camera::parallax;

#[cfg(feature = "wgpu")]
mod gi;
#[cfg(feature = "wgpu")]
pub use gi::{Gi2dBudget, Gi2dDiagnostics, Gi2dViewDiagnostics};
#[cfg(feature = "wgpu")]
pub(crate) use gi::{GiCapture, GiEmitter, publish_gi};
mod metadata;
mod selection;
mod shadow_grid;
mod tilemap;
#[cfg(feature = "wgpu")]
pub(crate) use metadata::owner_words;
use metadata::{
    CasterMetadata2d, LightMetadata2d, SelectedDirectionalLight2d, SelectedLocalLight2d,
};
#[cfg(any(feature = "wgpu", test))]
use selection::SelectedLights2d;
pub(crate) use shadow_grid::default_max_field_axis;
#[cfg(all(feature = "wgpu", test))]
pub(crate) use shadow_grid::{DESKTOP_MAX_FIELD_AXIS, WASM_MAX_FIELD_AXIS};
#[cfg(feature = "wgpu")]
pub(crate) use shadow_grid::{MAX_FIELD_AXIS, ShadowGrid};
pub use tilemap::TilemapOccluder2d;
#[cfg(feature = "tilemap-source-hydration")]
pub(crate) use tilemap::hydrate_tilemap_occluders;

/// Point and spot lights share this budget in each view.
/// Each 16x16 tile stores 32 mask words (32 MiB at WebGPU Core's 8192²).
/// Two 16-lane Z groups write disjoint words with no workgroup storage.
/// The 1,024 local light records occupy 128 KiB in a separate storage binding.
pub const MAX_LIGHTS_2D: usize = 1_024;
/// Each view keeps the brightest directional lights by peak radiance, breaking ties by
/// ascending entity ID. Directional records are evaluated independently of the local light bitsets.
pub const MAX_DIRECTIONAL_LIGHTS_2D: usize = 8;
#[cfg(any(feature = "wgpu", test))]
pub(crate) const MAX_RASTER_LIGHTS_2D: usize = 32;
#[cfg(any(feature = "wgpu", test))]
pub(crate) const MAX_RASTER_DIRECTIONAL_LIGHTS_2D: usize = 4;
// CPU contours rasterize into the fixed-size shadow field before GPU dispatch.
pub(crate) const MAX_LIGHT_OCCLUDERS: usize = 1_024;
#[cfg(test)]
const MAX_OCCLUDER_VERTICES: usize = LightOccluderShape2d::MAX_VERTICES;
const MAX_HDR_CHANNEL: f32 = nara_core::MAX_HALF_FLOAT;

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
    /// Tiled BVH budget. Raster reports its geometry budget in `occluders`.
    pub bvh_occluders: LightingBudgetCount2d,
    /// Unique loaded cookie images and those assigned an atlas region in the recorded view.
    pub cookie_images: LightingBudgetCount2d,
}

impl LightingStats2d {
    #[must_use]
    pub const fn has_overflow(self) -> bool {
        self.directional_lights.dropped() != 0
            || self.point_lights.dropped() != 0
            || self.spot_lights.dropped() != 0
            || self.occluders.dropped() != 0
            || self.bvh_occluders.dropped() != 0
            || self.cookie_images.dropped() != 0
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
        let recorded = crate::lock_or_reset(&self.0);
        if let Some(_frame) = recorded.frame.upgrade() {
            recorded.views.clone()
        } else {
            Vec::new()
        }
    }

    pub(crate) fn record(&self, frame: &Arc<()>, stats: ViewLightingStats2d) {
        let mut recorded = crate::lock_or_reset(&self.0);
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

pub(crate) fn valid_light_range(position: Vec2, radius: f32) -> bool {
    position.is_finite() && radius.is_finite() && radius > 0.0
}

fn capture_point(
    light: &PointLight2d,
    position: Vec2,
    blend_mode: LightBlendMode2d,
) -> Option<ExtractedPointLight2d> {
    if !valid_light_range(position, light.radius)
        || !light.intensity.is_finite()
        || light.intensity <= 0.0
    {
        return None;
    }
    let radiance = capture_radiance(light.color, light.intensity, blend_mode)?;
    Some(ExtractedPointLight2d {
        position,
        radius: light.radius,
        radiance,
        shadow: LightShadow2d::default(),
    })
}

fn capture_spot(
    spot: &SpotLight2d,
    transform: &GlobalTransform,
    blend_mode: LightBlendMode2d,
) -> Option<ExtractedSpotLight2d> {
    let direction = spot.world_direction(transform)?;
    let light = capture_point(
        &PointLight2d {
            color: spot.color,
            intensity: spot.intensity,
            radius: spot.radius,
        },
        transform.translation().truncate(),
        blend_mode,
    )?;
    Some(ExtractedSpotLight2d {
        light,
        direction,
        inner_cos: spot.inner_angle.cos(),
        outer_cos: spot.outer_angle.cos(),
    })
}

fn capture_occluder_into(
    blocker: &LightOccluder2d,
    shape: Option<&LightOccluderShape2d>,
    transform: &GlobalTransform,
    metadata: CasterMetadata2d,
    arena: &mut Vec<Vec2>,
) -> Option<PendingOccluder> {
    let trim = metadata.options.trim_scale;
    let affine = crate::projected_affine(transform)?;
    if let Some(LightOccluderShape2d::Polygon(vertices)) = shape {
        let vertices = vertices.as_slice();
        let center = (vertices.iter().copied().reduce(Vec2::min)? * 0.5)
            + (vertices.iter().copied().reduce(Vec2::max)? * 0.5);
        let transform_point = |point: Vec2| {
            let point = if trim == 1.0 {
                point
            } else {
                center.lerp(point, trim)
            };
            affine.transform_point2(point)
        };
        if let &[a, b, c, d] = vertices {
            let points = [a, b, c, d].map(transform_point);
            let (min, max) = contour_bounds(&points)?;
            return Some(PendingOccluder {
                min,
                max,
                vertices: PendingVertices::Quad(points),
                metadata,
            });
        }
        let start = arena.len();
        let (start_u32, len_u32) = PendingVertices::arena_range(start, vertices.len())?;
        arena.extend(vertices.iter().copied().map(transform_point));
        let Some((min, max)) = contour_bounds(&arena[start..]) else {
            arena.truncate(start);
            return None;
        };
        return Some(PendingOccluder {
            min,
            max,
            vertices: PendingVertices::Arena {
                start: start_u32,
                len: len_u32,
            },
            metadata,
        });
    }
    if !blocker.half_extents.is_finite() || blocker.half_extents.min_element() <= 0.0 {
        return None;
    }
    let linear = affine.matrix2;
    let local_half = blocker.half_extents * trim;
    if local_half.min_element() <= 0.0 {
        return None;
    }
    if linear.x_axis.y != 0.0 || linear.y_axis.x != 0.0 {
        let mut corners = [
            -local_half,
            Vec2::new(local_half.x, -local_half.y),
            local_half,
            Vec2::new(-local_half.x, local_half.y),
        ]
        .map(|corner| affine.transform_point2(corner));
        let (min, max, signed_area) = contour_bounds_and_area(&corners)?;
        if signed_area < 0.0 {
            corners.reverse();
        }
        return Some(PendingOccluder {
            min,
            max,
            vertices: PendingVertices::Quad(corners),
            metadata,
        });
    }
    let half_extents = linear.x_axis.abs() * local_half.x + linear.y_axis.abs() * local_half.y;
    let center = affine.translation;
    let min = center - half_extents;
    let max = center + half_extents;
    (min.is_finite() && max.is_finite() && min.cmplt(max).all()).then_some(PendingOccluder {
        min,
        max,
        vertices: PendingVertices::Rect,
        metadata,
    })
}

fn contour_bounds(vertices: &[Vec2]) -> Option<(Vec2, Vec2)> {
    contour_bounds_and_area(vertices).map(|(min, max, _)| (min, max))
}

fn contour_bounds_and_area(vertices: &[Vec2]) -> Option<(Vec2, Vec2, f64)> {
    let origin = vertices.first()?.as_dvec2();
    let area: f64 = vertices
        .windows(2)
        .map(|pair| (pair[0].as_dvec2() - origin).perp_dot(pair[1].as_dvec2() - origin))
        .sum();
    if !area.is_finite() || area == 0.0 {
        return None;
    }
    Some((
        vertices.iter().copied().reduce(Vec2::min)?,
        vertices.iter().copied().reduce(Vec2::max)?,
        area,
    ))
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
    transform: &GlobalTransform,
    blend_mode: LightBlendMode2d,
) -> Option<ExtractedDirectionalLight2d> {
    let direction = light.world_direction(transform)?;
    let radiance = capture_radiance(light.color, light.intensity, blend_mode)?;
    Some(ExtractedDirectionalLight2d {
        direction,
        radiance,
        elevation: light.elevation,
        shadow_distance: light.shadow_distance,
        angular_radius: light.angular_radius,
        casts_shadows: light.casts_shadows && light.shadow_distance > 0.0,
    })
}

fn capture_radiance(color: Color, intensity: f32, blend_mode: LightBlendMode2d) -> Option<Vec3> {
    let radiance = (nonnegative_rgb(color)? * intensity).min(Vec3::splat(MAX_HDR_CHANNEL));
    (radiance != Vec3::ZERO || blend_mode == LightBlendMode2d::Mix).then_some(radiance)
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

#[derive(Debug, Clone)]
enum OccluderVertices {
    Rect,
    Quad([Vec2; 4]),
    Arena {
        vertices: Arc<[Vec2]>,
        start: u32,
        len: u32,
    },
}

#[derive(Clone, Copy)]
enum PendingVertices {
    Rect,
    Quad([Vec2; 4]),
    Arena { start: u32, len: u32 },
}

impl PendingVertices {
    fn arena_range(start: usize, len: usize) -> Option<(u32, u32)> {
        if len == 0 {
            return None;
        }
        let start = u32::try_from(start).ok()?;
        let len = u32::try_from(len).ok()?;
        start.checked_add(len)?;
        Some((start, len))
    }

    fn push_arena(arena: &mut Vec<Vec2>, points: &[Vec2]) -> Option<Self> {
        let (start, len) = Self::arena_range(arena.len(), points.len())?;
        arena.extend_from_slice(points);
        Some(Self::Arena { start, len })
    }
}

#[derive(Clone, Copy)]
struct PendingOccluder {
    min: Vec2,
    max: Vec2,
    vertices: PendingVertices,
    metadata: CasterMetadata2d,
}

impl PendingOccluder {
    fn new(min: Vec2, max: Vec2, vertices: PendingVertices) -> Self {
        Self {
            min,
            max,
            vertices,
            metadata: CasterMetadata2d::default(),
        }
    }

    fn with_metadata(mut self, metadata: CasterMetadata2d) -> Self {
        self.metadata = metadata;
        self
    }

    fn freeze(self, shared: Option<&Arc<[Vec2]>>) -> ExtractedLightOccluder2d {
        let vertices = match self.vertices {
            PendingVertices::Rect => OccluderVertices::Rect,
            PendingVertices::Quad(points) => OccluderVertices::Quad(points),
            PendingVertices::Arena { start, len } => OccluderVertices::Arena {
                vertices: Arc::clone(
                    shared.expect("arena occluder requires non-empty shared polygon arena"),
                ),
                start,
                len,
            },
        };
        ExtractedLightOccluder2d {
            min: self.min,
            max: self.max,
            vertices,
            translation: Vec2::ZERO,
            metadata: self.metadata,
        }
    }
}

enum OccluderVerticesIter<'a> {
    Inline {
        points: [Vec2; 4],
        index: usize,
    },
    Arena {
        points: std::slice::Iter<'a, Vec2>,
        translation: Vec2,
    },
}

impl Iterator for OccluderVerticesIter<'_> {
    type Item = Vec2;

    fn next(&mut self) -> Option<Self::Item> {
        match self {
            Self::Inline { points, index } => {
                let point = *points.get(*index)?;
                *index += 1;
                Some(point)
            }
            Self::Arena {
                points,
                translation,
            } => points.next().map(|&point| point + *translation),
        }
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        let remaining = self.len();
        (remaining, Some(remaining))
    }
}

impl ExactSizeIterator for OccluderVerticesIter<'_> {
    fn len(&self) -> usize {
        match self {
            Self::Inline { index, .. } => 4 - *index,
            Self::Arena { points, .. } => points.len(),
        }
    }
}

/// A captured shadow blocker with conservative world-space bounds.
#[derive(Debug, Clone)]
pub struct ExtractedLightOccluder2d {
    pub min: Vec2,
    pub max: Vec2,
    vertices: OccluderVertices,
    translation: Vec2,
    pub(crate) metadata: CasterMetadata2d,
}

impl PartialEq for ExtractedLightOccluder2d {
    fn eq(&self, other: &Self) -> bool {
        self.min == other.min
            && self.max == other.max
            && self.metadata == other.metadata
            && (matches!(
                (&self.vertices, &other.vertices),
                (OccluderVertices::Rect, OccluderVertices::Rect)
            ) || (self.vertex_count() == other.vertex_count()
                && self.vertices().eq(other.vertices())))
    }
}

impl ExtractedLightOccluder2d {
    /// Captures one visible authored rectangle or polygon for a world-space overlay.
    /// This also works in scenes without an active shadow-casting light.
    pub fn for_entity(world: &World, entity: Entity) -> Option<Self> {
        if !world.get::<InheritedVisibility>(entity)?.get()
            || world.get::<RenderLayers>(entity).copied() == Some(RenderLayers::NONE)
        {
            return None;
        }
        let mut arena = Vec::new();
        let pending = capture_occluder_into(
            world.get::<LightOccluder2d>(entity)?,
            world.get(entity),
            world.get::<GlobalTransform>(entity)?,
            CasterMetadata2d::capture(world, entity),
            &mut arena,
        )?;
        let shared = (!arena.is_empty()).then(|| Arc::from(arena.as_slice()));
        Some(pending.freeze(shared.as_ref()))
    }

    #[cfg(test)]
    fn rect(min: Vec2, max: Vec2) -> Self {
        Self {
            min,
            max,
            vertices: OccluderVertices::Rect,
            translation: Vec2::ZERO,
            metadata: CasterMetadata2d::default(),
        }
    }

    #[cfg(test)]
    fn with_metadata(mut self, metadata: CasterMetadata2d) -> Self {
        self.metadata = metadata;
        self
    }

    #[cfg(test)]
    pub(super) fn is_rect(&self) -> bool {
        matches!(self.vertices, OccluderVertices::Rect)
    }

    #[cfg(test)]
    pub(super) fn is_quad(&self) -> bool {
        matches!(self.vertices, OccluderVertices::Quad(_))
    }

    #[cfg(test)]
    pub(crate) fn arena_arc(&self) -> Option<&Arc<[Vec2]>> {
        match &self.vertices {
            OccluderVertices::Arena { vertices, .. } => Some(vertices),
            OccluderVertices::Rect | OccluderVertices::Quad(_) => None,
        }
    }

    /// World-space outline in winding order. The final edge closes the outline.
    pub fn vertices(&self) -> impl Iterator<Item = Vec2> + '_ {
        match &self.vertices {
            OccluderVertices::Rect => {
                let [min, max] = [self.min, self.max];
                OccluderVerticesIter::Inline {
                    points: [min, Vec2::new(max.x, min.y), max, Vec2::new(min.x, max.y)],
                    index: 0,
                }
            }
            OccluderVertices::Quad(points) => OccluderVerticesIter::Inline {
                points: if self.translation == Vec2::ZERO {
                    *points
                } else {
                    points.map(|point| point + self.translation)
                },
                index: 0,
            },
            OccluderVertices::Arena {
                vertices,
                start,
                len,
            } => {
                let start = *start as usize;
                let end = start + *len as usize;
                OccluderVerticesIter::Arena {
                    points: vertices[start..end].iter(),
                    translation: self.translation,
                }
            }
        }
    }

    pub(crate) fn vertex_count(&self) -> usize {
        match &self.vertices {
            OccluderVertices::Rect | OccluderVertices::Quad(_) => 4,
            OccluderVertices::Arena { len, .. } => *len as usize,
        }
    }

    fn translated(&self, min: Vec2, max: Vec2) -> Self {
        let delta = min - self.min;
        match &self.vertices {
            OccluderVertices::Rect => Self {
                min,
                max,
                vertices: OccluderVertices::Rect,
                translation: Vec2::ZERO,
                metadata: self.metadata,
            },
            OccluderVertices::Quad(points) => Self {
                min,
                max,
                vertices: OccluderVertices::Quad(if delta == Vec2::ZERO {
                    *points
                } else {
                    points.map(|point| point + delta)
                }),
                translation: Vec2::ZERO,
                metadata: self.metadata,
            },
            OccluderVertices::Arena { .. } => Self {
                min,
                max,
                vertices: self.vertices.clone(),
                translation: self.translation + delta,
                metadata: self.metadata,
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
    #[cfg(feature = "wgpu")]
    gi: GiCapture,
    ambient: Vec3,
    directional_lights: Vec<ExtractedDirectionalLight2d>,
    point_lights: Vec<ExtractedPointLight2d>,
    spot_lights: Vec<ExtractedSpotLight2d>,
    occluders: Vec<ExtractedLightOccluder2d>,
    stats: LightingStats2d,
    #[cfg(any(feature = "wgpu", test))]
    selected: selection::ViewSelection2d,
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

    #[cfg(any(feature = "wgpu", test))]
    pub(crate) fn selected_lights(
        &self,
        max_local: usize,
        max_directional: usize,
    ) -> SelectedLights2d<'_> {
        self.0.selected.lights(max_local, max_directional)
    }

    #[cfg(any(feature = "wgpu", test))]
    pub(crate) fn selected_occluders(&self, raster: bool) -> &[ExtractedLightOccluder2d] {
        self.0.selected.occluders(raster)
    }

    #[cfg(any(feature = "wgpu", test))]
    pub(crate) fn selected_stats(&self, raster: bool) -> LightingStats2d {
        if raster {
            self.0.selected.raster_stats
        } else {
            self.stats()
        }
    }

    #[cfg(any(feature = "wgpu", test))]
    pub(crate) fn raster(&self) -> LightingRaster2d {
        self.0.selected.raster
    }

    #[cfg(any(feature = "wgpu", test))]
    pub(crate) fn requires_forward(&self) -> bool {
        self.0.selected.requires_forward
    }

    #[cfg(any(feature = "wgpu", test))]
    pub(crate) fn uses_shadow_field(&self) -> bool {
        #[cfg(feature = "wgpu")]
        if self.gi().requests_field() {
            return true;
        }
        self.0.selected.uses_shadow_field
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
    sources.select(
        None,
        RenderLayers::DEFAULT,
        sources.ambient,
        LightingRaster2d::default(),
        |_, point| point,
    )
}

/// Captures illumination for a 2D view. Lights sharing its render layers are ordered by
/// viewport overlap, distance and strength. Blockers prioritize the viewport and the lights
/// that illuminate it.
#[must_use]
pub fn capture_view_lighting_2d(world: &World, view: &ExtractedView) -> Option<LightingSnapshot2d> {
    LightingSources::capture(world).for_view(world, view)
}

pub(crate) struct LightingSources {
    #[cfg(feature = "wgpu")]
    emitters: Vec<LightSource<Vec<GiEmitter>>>,
    #[cfg(feature = "wgpu")]
    gi_budget: Gi2dBudget,
    ambient: Vec3,
    lights: Vec<LightSource<SelectedLocalLight2d>>,
    directional: selection::RankedDirectionals,
    occluders: Vec<LightSource<ExtractedLightOccluder2d>>,
    anchors: nara_ecs::bevy_ecs::entity::EntityHashMap<parallax::ParallaxAnchor2d>,
    #[cfg(feature = "wgpu")]
    diagnostics: Option<LightingDiagnostics2d>,
}

impl Default for LightingSources {
    fn default() -> Self {
        Self {
            ambient: Vec3::ONE,
            #[cfg(feature = "wgpu")]
            emitters: Vec::new(),
            #[cfg(feature = "wgpu")]
            gi_budget: Gi2dBudget::default(),
            lights: Vec::new(),
            directional: Default::default(),
            occluders: Vec::new(),
            anchors: Default::default(),
            #[cfg(feature = "wgpu")]
            diagnostics: None,
        }
    }
}

#[derive(Clone, Copy, Default)]
pub(crate) struct LightingView2d {
    pub(crate) gi: crate::Gi2dSettings,
    pub(crate) disable_parallax: bool,
    pub(crate) raster: LightingRaster2d,
    ambient: Option<Vec3>,
}

impl LightingView2d {
    pub(crate) fn capture(world: &World, view: &ExtractedView) -> Self {
        Self {
            gi: world
                .get::<crate::Gi2dSettings>(view.camera_entity)
                .copied()
                .unwrap_or_default(),
            disable_parallax: !parallax::enabled(world, view),
            ambient: world
                .get::<Lighting2d>(view.camera_entity)
                .and_then(|settings| ambient_radiance(settings.ambient)),
            raster: metadata::camera_raster(world, view.camera_entity),
        }
    }
}

struct LightSource<T> {
    entity: Entity,
    layers: RenderLayers,
    value: T,
}

#[derive(Debug, Clone, Copy)]
pub(crate) enum LocalLight {
    Point(ExtractedPointLight2d),
    Spot(ExtractedSpotLight2d),
}

impl LocalLight {
    pub(crate) fn influence(self) -> ExtractedPointLight2d {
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
        self.select_view(view, LightingView2d::capture(world, view))
    }

    pub(crate) fn select_view(
        &self,
        view: &ExtractedView,
        settings: LightingView2d,
    ) -> Option<LightingSnapshot2d> {
        let mapping = view.mapping_2d()?;
        self.select_with_gi(
            settings.gi,
            Some((mapping, view.viewport.extent())),
            view.view_layers.into(),
            settings.ambient.unwrap_or(self.ambient),
            settings.raster,
            |entity, point| {
                if settings.disable_parallax {
                    return point;
                }
                self.anchors
                    .get(&entity)
                    .and_then(|anchor| anchor.placement(mapping))
                    .map_or(point, |pose| pose.place(point))
            },
        )
    }

    #[cfg(feature = "wgpu")]
    pub(crate) fn for_view_or_neutral(
        &self,
        view: &ExtractedView,
        settings: LightingView2d,
    ) -> Option<LightingSnapshot2d> {
        self.select_view(view, settings).or_else(|| {
            view.mapping_2d()?;
            Some(LightingSnapshot2d(Arc::new(LightingData {
                ambient: Vec3::ONE,
                gi: GiCapture::default(),
                directional_lights: Vec::new(),
                point_lights: Vec::new(),
                spot_lights: Vec::new(),
                occluders: Vec::new(),
                stats: LightingStats2d::default(),
                selected: selection::ViewSelection2d::default(),
                diagnostics: self.diagnostics.clone(),
            })))
        })
    }
}

type SourceQuery<C> = (
    Entity,
    &'static C,
    &'static GlobalTransform,
    &'static InheritedVisibility,
);

#[derive(Default)]
struct LightingExtractor2d {
    cameras: Option<QueryState<&'static crate::Gi2dSettings>>,
    #[cfg(feature = "wgpu")]
    emitters: Option<QueryState<SourceQuery<Emissive2d>>>,
    directional: Option<QueryState<SourceQuery<DirectionalLight2d>>>,
    points: Option<QueryState<SourceQuery<PointLight2d>>>,
    spots: Option<QueryState<SourceQuery<SpotLight2d>>>,
    blockers: Option<QueryState<SourceQuery<LightOccluder2d>>>,
    tilemaps: Option<QueryState<SourceQuery<TilemapOccluder2d>>>,
    parallax: Option<QueryState<(), With<ParallaxLayer2d>>>,
    polygon_arena: Vec<Vec2>,
    pending_occluders: Vec<LightSource<PendingOccluder>>,
    tilemap_scratch: Vec<PendingOccluder>,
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
                let metadata = LightMetadata2d::capture(world, entity);
                let light = LocalLight::Point(capture_point(
                    light,
                    transform.translation().truncate(),
                    metadata.influence.blend_mode,
                )?)
                .with_shadow(world.get(entity));
                Some(SelectedLocalLight2d::capture(
                    world, metadata, light, transform,
                ))
            },
        ));
        lights.extend(capture_sources(
            &mut self.spots,
            world,
            |entity, light, transform| {
                let metadata = LightMetadata2d::capture(world, entity);
                let light = LocalLight::Spot(capture_spot(
                    light,
                    transform,
                    metadata.influence.blend_mode,
                )?)
                .with_shadow(world.get(entity));
                Some(SelectedLocalLight2d::capture(
                    world, metadata, light, transform,
                ))
            },
        ));
        let directional = capture_with_layers(
            &mut self.directional,
            world,
            |sun, layers| {
                sun.render_layers
                    .intersection(layers.unwrap_or(RenderLayers::ALL))
            },
            |entity, light, transform| {
                let metadata = LightMetadata2d::capture(world, entity);
                Some(SelectedDirectionalLight2d {
                    #[cfg(any(feature = "wgpu", test))]
                    uses_shadow_field: false,
                    light: capture_directional(light, transform, metadata.influence.blend_mode)?,
                    metadata,
                })
            },
        );
        let directional = selection::RankedDirectionals::new(directional);
        if self.cameras.is_none() {
            self.cameras = QueryState::try_new(world);
        }
        let gi = self.cameras.as_mut().is_some_and(|query| {
            query.update_archetypes(world);
            query.iter_manual(world).any(|settings| settings.enabled)
        });
        #[cfg(feature = "wgpu")]
        let emitters = if gi {
            capture_sources(&mut self.emitters, world, |entity, emission, transform| {
                crate::sprite_render::surface::gi_emitters(world, entity, emission, transform)
            })
        } else {
            Vec::new()
        };
        let occluders = if !gi
            && !directional.casts_shadows()
            && !lights
                .iter()
                .any(|light| light.value.light.influence().shadow.casts_shadows)
        {
            Vec::new()
        } else {
            self.polygon_arena.clear();
            self.pending_occluders.clear();
            for_each_source(
                &mut self.blockers,
                world,
                |entity, layers, blocker, transform| {
                    if let Some(value) = capture_occluder_into(
                        blocker,
                        world.get(entity),
                        transform,
                        CasterMetadata2d::capture(world, entity),
                        &mut self.polygon_arena,
                    ) {
                        self.pending_occluders.push(LightSource {
                            entity,
                            layers,
                            value,
                        });
                    }
                },
            );
            for_each_source(
                &mut self.tilemaps,
                world,
                |entity, layers, cache, transform| {
                    let Some(map) = world.get::<crate::tilemap::Tilemap>(entity) else {
                        return;
                    };
                    let mut metadata = CasterMetadata2d::capture(world, entity);
                    // Separate collision runs must keep sharing their authored edges.
                    metadata.options.trim_scale = 1.0;
                    self.tilemap_scratch.clear();
                    cache.capture_into(
                        map,
                        transform,
                        &mut self.polygon_arena,
                        &mut self.tilemap_scratch,
                    );
                    self.pending_occluders
                        .extend(self.tilemap_scratch.drain(..).map(|value| LightSource {
                            entity,
                            layers,
                            value: value.with_metadata(metadata),
                        }));
                },
            );
            let shared =
                (!self.polygon_arena.is_empty()).then(|| Arc::from(self.polygon_arena.as_slice()));
            self.pending_occluders
                .drain(..)
                .map(|source| LightSource {
                    entity: source.entity,
                    layers: source.layers,
                    value: source.value.freeze(shared.as_ref()),
                })
                .collect()
        };
        let mut anchors = nara_ecs::bevy_ecs::entity::EntityHashMap::default();
        if (gi || !lights.is_empty() || !occluders.is_empty()) && self.has_parallax(world) {
            let mut scratch = parallax::ParallaxScratch::default();
            #[cfg(feature = "wgpu")]
            anchors.extend(emitters.iter().filter_map(|source| {
                Some((source.entity, scratch.world_anchor(world, source.entity)?))
            }));
            anchors.extend(
                lights
                    .iter()
                    .map(|light| light.entity)
                    .chain(occluders.iter().map(|blocker| blocker.entity))
                    .filter_map(|entity| Some((entity, scratch.world_anchor(world, entity)?))),
            );
        }
        LightingSources {
            #[cfg(feature = "wgpu")]
            emitters,
            #[cfg(feature = "wgpu")]
            gi_budget: world.get_resource().copied().unwrap_or_default(),
            ambient,
            anchors,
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

fn for_each_source<C: Component>(
    query: &mut Option<QueryState<SourceQuery<C>>>,
    world: &World,
    mut visit: impl FnMut(Entity, RenderLayers, &C, &GlobalTransform),
) {
    let query = if let Some(query) = query {
        query.update_archetypes(world);
        query
    } else if let Some(state) = QueryState::try_new(world) {
        query.insert(state)
    } else {
        return;
    };
    for (entity, component, transform, visibility) in query.iter_manual(world) {
        if !visibility.get() {
            continue;
        }
        let layers = world
            .get::<RenderLayers>(entity)
            .copied()
            .unwrap_or_default();
        if layers == RenderLayers::NONE {
            continue;
        }
        visit(entity, layers, component, transform);
    }
}

fn capture_sources<C: Component, T>(
    query: &mut Option<QueryState<SourceQuery<C>>>,
    world: &World,
    capture: impl Fn(Entity, &C, &GlobalTransform) -> Option<T>,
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
    capture: impl Fn(Entity, &C, &GlobalTransform) -> Option<T>,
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

fn nonnegative_rgb(color: Color) -> Option<Vec3> {
    let rgb = Vec3::new(color.r, color.g, color.b);
    rgb.is_finite().then_some(rgb.max(Vec3::ZERO))
}

#[cfg(test)]
#[path = "../tests/unit/lighting/tests.rs"]
mod tests;
