use super::{
    Entity, ExtractedDirectionalLight2d, ExtractedLightOccluder2d, ExtractedPointLight2d,
    LightingBudgetCount2d, LightingData, LightingRaster2d, LightingSnap2d, LightingSnapshot2d,
    LightingSources, LightingStats2d, LocalLight, MAX_DIRECTIONAL_LIGHTS_2D, MAX_LIGHT_OCCLUDERS,
    MAX_LIGHTS_2D, RenderLayers, SelectedDirectionalLight2d, SelectedLocalLight2d, Vec2, Vec3,
    ViewMapping2d, shadow_grid::ShadowGrid, view_world_bounds,
};
use nara_render_core::Extent2d;
use std::sync::Arc;

#[cfg(any(feature = "wgpu", test))]
use super::{MAX_RASTER_DIRECTIONAL_LIGHTS_2D, MAX_RASTER_LIGHTS_2D, Msaa2d};

#[cfg(any(feature = "wgpu", test))]
pub(crate) struct SelectedLights2d<'a> {
    pub(crate) locals: &'a [SelectedLocalLight2d],
    pub(crate) directionals: &'a [SelectedDirectionalLight2d],
}

#[cfg(any(feature = "wgpu", test))]
#[derive(Debug, Default)]
pub(super) struct ViewSelection2d {
    locals: Vec<SelectedLocalLight2d>,
    directionals: Vec<SelectedDirectionalLight2d>,
    geometry: Vec<ExtractedLightOccluder2d>,
    raster_geometry: Vec<ExtractedLightOccluder2d>,
    pub(super) raster_stats: LightingStats2d,
    pub(super) raster: LightingRaster2d,
    pub(super) requires_forward: bool,
    pub(super) uses_shadow_field: bool,
}

#[cfg(any(feature = "wgpu", test))]
impl ViewSelection2d {
    pub(super) fn lights(&self, max_local: usize, max_directional: usize) -> SelectedLights2d<'_> {
        SelectedLights2d {
            locals: &self.locals[..self.locals.len().min(max_local)],
            directionals: &self.directionals[..self.directionals.len().min(max_directional)],
        }
    }

    pub(super) fn occluders(&self, raster: bool) -> &[ExtractedLightOccluder2d] {
        if raster {
            &self.raster_geometry
        } else {
            &self.geometry
        }
    }
}

type Bounds = (Vec2, Vec2);
type LocalRank = (bool, f64, f32);
type RankedLocal<'a> = (LocalRank, LocalLight, &'a SelectedLocalLight2d);

// Directional priority is view-independent. Rank once at capture so every view
// (including the smaller raster budget) selects a prefix of the same order.
#[derive(Default)]
pub(super) struct RankedDirectionals(Vec<super::LightSource<SelectedDirectionalLight2d>>);

impl RankedDirectionals {
    pub(super) fn new(mut sources: Vec<super::LightSource<SelectedDirectionalLight2d>>) -> Self {
        sources.sort_unstable_by(|a, b| {
            b.value
                .light
                .radiance
                .max_element()
                .total_cmp(&a.value.light.radiance.max_element())
                .then_with(|| a.entity.to_bits().cmp(&b.entity.to_bits()))
        });
        Self(sources)
    }

    #[cfg(test)]
    pub(super) fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub(super) fn casts_shadows(&self) -> bool {
        self.0.iter().any(|source| source.value.light.casts_shadows)
    }

    fn select(
        &self,
        layers: RenderLayers,
        stats: &mut LightingBudgetCount2d,
    ) -> Vec<SelectedDirectionalLight2d> {
        let mut visible = self
            .0
            .iter()
            .filter(|source| layers.intersects(source.layers));
        let selected: Vec<_> = visible
            .by_ref()
            .take(MAX_DIRECTIONAL_LIGHTS_2D)
            .map(|source| source.value)
            .collect();
        stats.applied = selected.len();
        stats.submitted = stats.applied + visible.count();
        selected
    }
}

impl LightingSources {
    pub(super) fn select(
        &self,
        view: Option<(ViewMapping2d, Extent2d)>,
        layers: RenderLayers,
        ambient: Vec3,
        raster: LightingRaster2d,
        place: impl Fn(Entity, Vec2) -> Vec2,
    ) -> Option<LightingSnapshot2d> {
        self.select_with_gi(Default::default(), view, layers, ambient, raster, place)
    }

    pub(super) fn select_with_gi(
        &self,
        gi: crate::Gi2dSettings,
        view: Option<(ViewMapping2d, Extent2d)>,
        layers: RenderLayers,
        ambient: Vec3,
        raster: LightingRaster2d,
        place: impl Fn(Entity, Vec2) -> Vec2,
    ) -> Option<LightingSnapshot2d> {
        let mapping = view.map(|(mapping, _)| mapping);
        let mut stats = LightingStats2d::default();
        let snap_radius = match raster.snap {
            LightingSnap2d::Continuous => 0.0,
            LightingSnap2d::WorldTexel { size, .. } => size * std::f32::consts::FRAC_1_SQRT_2,
        };
        let mut locals = Vec::new();
        for source in self
            .lights
            .iter()
            .filter(|source| layers.intersects(source.layers))
        {
            let original = source.value.light;
            let Some(light) =
                original.positioned(place(source.entity, original.influence().position))
            else {
                continue;
            };
            match light {
                LocalLight::Point(_) => stats.point_lights.submitted += 1,
                LocalLight::Spot(_) => stats.spot_lights.submitted += 1,
            }
            let rank = mapping.map_or((false, 0.0, 0.0), |mapping| {
                light_rank(mapping, light.influence(), snap_radius)
            });
            locals.push((rank, light, &source.value));
        }
        let directionals = self
            .directional
            .select(layers, &mut stats.directional_lights);
        if !gi.enabled
            && locals.is_empty()
            && directionals.is_empty()
            && ambient == Vec3::ONE
            && raster == LightingRaster2d::default()
        {
            return None;
        }

        locals.sort_unstable_by(|(a, light_a, left), (b, light_b, right)| {
            a.0.cmp(&b.0)
                .then_with(|| a.1.total_cmp(&b.1))
                .then_with(|| a.2.total_cmp(&b.2))
                .then_with(|| {
                    left.metadata
                        .entity
                        .to_bits()
                        .cmp(&right.metadata.entity.to_bits())
                })
                .then_with(|| {
                    matches!(light_a, LocalLight::Spot(_))
                        .cmp(&matches!(light_b, LocalLight::Spot(_)))
                })
        });
        locals.truncate(MAX_LIGHTS_2D);

        let view_bounds = mapping
            .and_then(|mapping| view_world_bounds(mapping, 0.0))
            .map(|(min, max)| {
                (
                    min - Vec2::splat(snap_radius),
                    max + Vec2::splat(snap_radius),
                )
            });
        let field_bounds = view
            .and_then(|(mapping, pixels)| {
                ShadowGrid::new(mapping, pixels)
                    .map(|grid| grid.align_gi(mapping, gi, super::default_max_field_axis(None)))
            })
            .map(ShadowGrid::bounds);
        let shadows = ShadowsInView::new(
            &locals,
            &directionals,
            mapping,
            view_bounds,
            snap_radius,
            true,
        );
        #[cfg(any(feature = "wgpu", test))]
        let raster_shadows = ShadowsInView::new(
            &locals[..locals.len().min(MAX_RASTER_LIGHTS_2D)],
            &directionals[..directionals.len().min(MAX_RASTER_DIRECTIONAL_LIGHTS_2D)],
            mapping,
            view_bounds,
            snap_radius,
            false,
        );
        let mut field = CasterBudget::default();
        #[cfg(any(feature = "wgpu", test))]
        let (mut geometry, mut raster_geometry) =
            (CasterBudget::default(), CasterBudget::default());
        if gi.enabled || !shadows.is_empty() {
            for (index, source) in self.occluders.iter().enumerate() {
                if !layers.intersects(source.layers)
                    || source.value.metadata.transmission() == Vec3::ONE
                {
                    continue;
                }
                let min = place(source.entity, source.value.min);
                let max = place(source.entity, source.value.max);
                if !min.is_finite() || !max.is_finite() || !min.cmplt(max).all() {
                    continue;
                }
                let blocker = source.value.translated(min, max);
                let offscreen = view_bounds.is_some_and(|bounds| !overlaps(&blocker, bounds));
                let outside_field = field_bounds.is_some_and(|bounds| !overlaps(&blocker, bounds));
                let order = (
                    blocker.metadata.owner.unwrap_or(source.entity).to_bits(),
                    index,
                );
                let direct = shadows.rank(&blocker, outside_field);
                if !outside_field
                    && (gi.enabled || (direct.is_some() && !blocker.metadata.requires_geometry()))
                {
                    field.push(
                        (direct.unwrap_or(false), offscreen, outside_field, order),
                        blocker.clone(),
                    );
                }
                #[cfg(any(feature = "wgpu", test))]
                if let Some(offscreen_light) = direct {
                    let rank = (offscreen_light, offscreen, outside_field, order);
                    geometry.push(rank, blocker.clone());
                }
                #[cfg(any(feature = "wgpu", test))]
                if let Some(offscreen_light) = raster_shadows.rank(&blocker, true) {
                    raster_geometry
                        .push((offscreen_light, offscreen, outside_field, order), blocker);
                }
            }
        }

        let (occluders, occluder_stats) = field.finish();
        stats.occluders = occluder_stats;
        let mut point_lights = Vec::new();
        let mut spot_lights = Vec::new();
        for (_, light, _) in &locals {
            match *light {
                LocalLight::Point(light) => point_lights.push(light),
                LocalLight::Spot(light) => spot_lights.push(light),
            }
        }
        stats.point_lights.applied = point_lights.len();
        stats.spot_lights.applied = spot_lights.len();
        let directional_lights = directionals.iter().map(|source| source.light).collect();
        #[cfg(any(feature = "wgpu", test))]
        let selected = {
            let (geometry, bvh_occluders) = geometry.finish();
            let (raster_geometry, raster_occluders) = raster_geometry.finish();
            let mut raster_stats = stats;
            stats.bvh_occluders = bvh_occluders;
            raster_stats.point_lights.applied = locals
                .iter()
                .take(MAX_RASTER_LIGHTS_2D)
                .filter(|(_, light, _)| matches!(light, LocalLight::Point(_)))
                .count();
            raster_stats.spot_lights.applied =
                locals.len().min(MAX_RASTER_LIGHTS_2D) - raster_stats.point_lights.applied;
            raster_stats.directional_lights.applied =
                directionals.len().min(MAX_RASTER_DIRECTIONAL_LIGHTS_2D);
            raster_stats.occluders = raster_occluders;
            let requires_forward = gi.enabled
                || raster.msaa == Msaa2d::X4
                || locals
                    .iter()
                    .any(|(_, _, source)| source.metadata.requires_receiver())
                || directionals
                    .iter()
                    .any(|source| source.metadata.requires_receiver())
                || geometry
                    .iter()
                    .chain(&raster_geometry)
                    .any(|blocker| blocker.metadata.requires_owner());
            let advanced: Vec<_> = geometry
                .iter()
                .filter(|blocker| blocker.metadata.requires_geometry())
                .collect();
            let mut uses_shadow_field = false;
            let locals = locals
                .into_iter()
                .zip(&shadows.locals)
                .map(|((_, light, source), shadow)| {
                    let field = shadow.as_ref().is_some_and(|shadow| {
                        can_use_field(
                            shadow.mask,
                            |blocker| shadow.overlaps(blocker, true),
                            &occluders,
                            &advanced,
                        )
                    });
                    uses_shadow_field |= field;
                    SelectedLocalLight2d {
                        light,
                        uses_shadow_field: field,
                        ..source.clone()
                    }
                })
                .collect();
            let mut directionals = directionals;
            for (source, shadow) in directionals.iter_mut().zip(&shadows.directionals) {
                source.uses_shadow_field = shadow.as_ref().is_some_and(|(mask, sweep)| {
                    can_use_field(
                        *mask,
                        |blocker| sweep.overlaps(blocker),
                        &occluders,
                        &advanced,
                    )
                });
                uses_shadow_field |= source.uses_shadow_field;
            }
            ViewSelection2d {
                locals,
                directionals,
                geometry,
                raster_geometry,
                raster_stats,
                raster,
                requires_forward,
                uses_shadow_field: field_bounds.is_some() && uses_shadow_field,
            }
        };
        Some(LightingSnapshot2d(Arc::new(LightingData {
            #[cfg(feature = "wgpu")]
            gi: self.select_gi(gi, layers, field_bounds, place),
            ambient,
            directional_lights,
            point_lights,
            spot_lights,
            occluders,
            stats,
            #[cfg(any(feature = "wgpu", test))]
            selected,
            #[cfg(feature = "wgpu")]
            diagnostics: self.diagnostics.clone(),
        })))
    }
}

type CasterRank = (bool, bool, bool, (u64, usize));

#[derive(Default)]
struct CasterBudget {
    submitted: usize,
    kept: Vec<(CasterRank, ExtractedLightOccluder2d)>,
}

impl CasterBudget {
    fn push(&mut self, rank: CasterRank, blocker: ExtractedLightOccluder2d) {
        self.submitted += 1;
        self.kept.push((rank, blocker));
        // Limit scratch for dense scenes without shifting the retained contours on each insert.
        if self.kept.len() == 2 * MAX_LIGHT_OCCLUDERS {
            self.kept
                .select_nth_unstable_by_key(MAX_LIGHT_OCCLUDERS, |entry| entry.0);
            self.kept.truncate(MAX_LIGHT_OCCLUDERS);
        }
    }

    fn finish(mut self) -> (Vec<ExtractedLightOccluder2d>, LightingBudgetCount2d) {
        self.kept.sort_unstable_by_key(|entry| entry.0);
        self.kept.truncate(MAX_LIGHT_OCCLUDERS);
        let stats = LightingBudgetCount2d {
            submitted: self.submitted,
            applied: self.kept.len(),
        };
        (
            self.kept.into_iter().map(|(_, blocker)| blocker).collect(),
            stats,
        )
    }
}

struct ShadowsInView {
    locals: Vec<Option<LocalShadow>>,
    directionals: Vec<Option<(u32, DirectionalSweep)>>,
}

struct LocalShadow {
    light: ExtractedPointLight2d,
    mask: u32,
    offscreen: bool,
    swept_bounds: Option<Bounds>,
}

impl LocalShadow {
    fn overlaps(&self, blocker: &ExtractedLightOccluder2d, exact_bounds: bool) -> bool {
        blocker.overlaps_light(self.light)
            && (!exact_bounds
                || self
                    .swept_bounds
                    .is_none_or(|bounds| overlaps(blocker, bounds)))
    }
}

#[cfg(any(feature = "wgpu", test))]
fn can_use_field(
    mask: u32,
    candidate: impl Fn(&ExtractedLightOccluder2d) -> bool,
    field: &[ExtractedLightOccluder2d],
    advanced: &[&ExtractedLightOccluder2d],
) -> bool {
    mask == u32::MAX
        && field.iter().any(&candidate)
        && !advanced.iter().any(|blocker| candidate(blocker))
}

impl ShadowsInView {
    fn new(
        locals: &[RankedLocal<'_>],
        directionals: &[SelectedDirectionalLight2d],
        mapping: Option<ViewMapping2d>,
        view_bounds: Option<Bounds>,
        snap_radius: f32,
        soft: bool,
    ) -> Self {
        let locals = locals
            .iter()
            .map(|(rank, light, source)| {
                let light = light.influence();
                let mask = source.metadata.influence.shadow_cull_mask;
                (light.shadow.casts_shadows && mask != 0).then(|| LocalShadow {
                    light,
                    mask,
                    offscreen: rank.0,
                    swept_bounds: view_bounds.map(|(min, max)| {
                        let aperture = Vec2::splat(if soft {
                            light.shadow.source_radius
                        } else {
                            0.0
                        });
                        (
                            min.min(light.position - aperture),
                            max.max(light.position + aperture),
                        )
                    }),
                })
            })
            .collect();
        let directionals = directionals
            .iter()
            .map(|source| {
                let mask = source.metadata.influence.shadow_cull_mask;
                (source.light.casts_shadows && mask != 0).then(|| {
                    let mut light = source.light;
                    if !soft {
                        light.angular_radius = 0.0;
                    }
                    (mask, DirectionalSweep::new(mapping, light, snap_radius))
                })
            })
            .collect();
        Self {
            locals,
            directionals,
        }
    }

    fn is_empty(&self) -> bool {
        self.locals.iter().all(Option::is_none) && self.directionals.iter().all(Option::is_none)
    }

    fn rank(&self, blocker: &ExtractedLightOccluder2d, exact_bounds: bool) -> Option<bool> {
        let mask = blocker.metadata.options.occluder_mask;
        if self
            .directionals
            .iter()
            .flatten()
            .any(|(cull, sweep)| mask & cull != 0 && sweep.overlaps(blocker))
        {
            return Some(false);
        }
        // Visible lights sort first. The first overlapping light determines whether this
        // blocker competes for the view's budget ahead of offscreen-only casters.
        self.locals
            .iter()
            .flatten()
            .find(|shadow| mask & shadow.mask != 0 && shadow.overlaps(blocker, exact_bounds))
            .map(|shadow| shadow.offscreen)
    }
}

fn overlaps(blocker: &ExtractedLightOccluder2d, (min, max): Bounds) -> bool {
    blocker.min.cmple(max).all() && min.cmple(blocker.max).all()
}

// Project the swept viewport and blocker onto their edge normals. The far end
// expands by the penumbra radius. Without a view all receivers are eligible.
struct DirectionalSweep(Option<[(Vec2, f64, f64); 5]>);

impl DirectionalSweep {
    fn new(
        mapping: Option<ViewMapping2d>,
        light: ExtractedDirectionalLight2d,
        snap_radius: f32,
    ) -> Self {
        Self(mapping.map(|mapping| {
            let matrix = mapping.clip_to_world_matrix();
            let center = matrix.z_axis.truncate().as_dvec2();
            let x = matrix.x_axis.truncate();
            let y = matrix.y_axis.truncate();
            let direction = light.direction.as_dvec2();
            let distance = f64::from(light.shadow_distance);
            let radius = distance * f64::from(light.angular_radius.tan());
            [Vec2::X, Vec2::Y, x.perp(), y.perp(), light.direction.perp()].map(|basis| {
                let axis = basis.as_dvec2();
                let start = center.dot(axis);
                let half = x.as_dvec2().dot(axis).abs()
                    + y.as_dvec2().dot(axis).abs()
                    + f64::from(snap_radius) * axis.length();
                let end = start - direction.dot(axis) * distance;
                let padding = radius * axis.length();
                (
                    basis,
                    start.min(end - padding) - half,
                    start.max(end + padding) + half,
                )
            })
        }))
    }

    fn overlaps(&self, blocker: &ExtractedLightOccluder2d) -> bool {
        self.0.as_ref().is_none_or(|axes| {
            let center = (blocker.min.as_dvec2() + blocker.max.as_dvec2()) * 0.5;
            let half = (blocker.max.as_dvec2() - blocker.min.as_dvec2()) * 0.5;
            axes.iter().all(|&(basis, lo, hi)| {
                let axis = basis.as_dvec2();
                let mid = center.dot(axis);
                let span = half.dot(axis.abs());
                mid + span >= lo && mid - span <= hi
            })
        })
    }
}

fn light_rank(mapping: ViewMapping2d, light: ExtractedPointLight2d, snap_radius: f32) -> LocalRank {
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
                (relative - span * t).length_squared() <= (radius + f64::from(snap_radius)).powi(2)
            })
        };
    (
        !overlaps,
        offset.length() - radius,
        -light.radiance.max_element(),
    )
}
