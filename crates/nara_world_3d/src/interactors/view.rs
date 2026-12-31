use std::cmp::Ordering;

use bytemuck::Zeroable;
use nara_core::{Mat4, Vec2, Vec3};
use nara_ecs::Entity;
use nara_render_3d::RenderFeature3dPrepare;
use nara_render_core::ExtractedView;
use nara_render_data::RenderLayers;

use super::{GpuWorldInteractor3d, MAX_WORLD_INTERACTORS, WorldInteractorSample};

/// Rows prepared for one view and consumer, in shader iteration order.
pub struct WorldInteractorSelection {
    rows: [GpuWorldInteractor3d; MAX_WORLD_INTERACTORS],
    len: usize,
}

impl Default for WorldInteractorSelection {
    fn default() -> Self {
        Self {
            rows: [GpuWorldInteractor3d::zeroed(); MAX_WORLD_INTERACTORS],
            len: 0,
        }
    }
}

impl WorldInteractorSelection {
    #[must_use]
    pub fn rows(&self) -> &[GpuWorldInteractor3d] {
        &self.rows[..self.len]
    }

    pub(crate) fn relative_to(mut self, origin: Vec3) -> Self {
        let origin = origin.as_dvec3();
        for row in &mut self.rows[..self.len] {
            let center = (Vec3::from_slice(&row.position_radius).as_dvec3() - origin).as_vec3();
            row.position_radius[..3].copy_from_slice(&center.to_array());
        }
        self
    }

    fn extend(&mut self, rows: impl Iterator<Item = GpuWorldInteractor3d>) {
        for (slot, row) in self.rows[self.len..].iter_mut().zip(rows) {
            *slot = row;
            self.len += 1;
        }
    }
}

/// Selects eligible samples whose influence overlaps the view frustum planes. A shape and its
/// authored falloff have priority over candidates admitted by the extra consumer margin. Within
/// each group, ranks by distance to the focus (the eye by default), then to the eye, then by entity.
#[must_use]
pub fn select_view_interactors(
    view: &ExtractedView,
    samples: &[(Entity, GpuWorldInteractor3d)],
    focus: Option<Vec3>,
    influence_margin: f32,
    eligible: impl FnMut(&GpuWorldInteractor3d) -> bool,
) -> WorldInteractorSelection {
    let mut selection = WorldInteractorSelection::default();
    if let Some(view) = InteractorView::new(view, focus) {
        view.select(
            &mut selection,
            samples.iter().map(|(entity, row)| (*entity, row)),
            influence_margin,
            eligible,
        );
    }
    selection
}

/// Ranks eligible samples that match the view's layers and overlap its frustum.
/// Untagged samples match every view. Ranking otherwise follows [`select_view_interactors`].
#[must_use]
pub fn select_layered_interactors(
    view: &ExtractedView,
    view_mask: RenderLayers,
    samples: &[WorldInteractorSample],
    focus: Option<Vec3>,
    influence_margin: f32,
    eligible: impl FnMut(&GpuWorldInteractor3d) -> bool,
) -> WorldInteractorSelection {
    let mut selection = WorldInteractorSelection::default();
    if let Some(view) = InteractorView::new(view, focus) {
        view.select_layered(
            &mut selection,
            view_mask,
            samples,
            influence_margin,
            eligible,
        );
    }
    selection
}

pub(crate) struct InteractorView {
    planes: [[f64; 4]; 6],
    frustum_origin: Vec3,
    eye: Vec3,
    focus: Vec3,
}

impl InteractorView {
    pub(crate) fn new(view: &ExtractedView, focus: Option<Vec3>) -> Option<Self> {
        let mapping = view.mapping_3d()?;
        let (clip, frustum_origin) = mapping
            .relative_world_to_clip_matrix()
            .zip(mapping.camera_world_position())
            .unwrap_or_else(|| (mapping.world_to_clip_matrix(), Vec3::ZERO));
        let eye = mapping.camera_world_position().or_else(|| {
            let homogeneous = mapping.clip_to_world_matrix().z_axis;
            if homogeneous.w != 0.0 {
                Some(homogeneous.truncate() / homogeneous.w)
            } else {
                mapping.ray(Vec2::ZERO).map(|ray| ray.origin())
            }
        })?;
        Self::from_clip(clip, frustum_origin, eye, focus)
    }

    /// Culls with the shadow projection and ranks by distance to the view's eye.
    pub(crate) fn for_shadow(clip: Mat4, origin: Vec3) -> Option<Self> {
        Self::from_clip(clip, origin, origin, None)
    }

    fn from_clip(clip: Mat4, frustum_origin: Vec3, eye: Vec3, focus: Option<Vec3>) -> Option<Self> {
        if !clip.is_finite() || !eye.is_finite() {
            return None;
        }
        // Normalize after widening so highly scaled or distant projections keep their planes.
        // An infinite far plane has zero normal and imposes no distance constraint.
        let [x, y, z, w] = [0, 1, 2, 3].map(|index| clip.row(index).as_dvec4());
        let planes = [w + x, w - x, w + y, w - y, z, w - z].map(|plane| {
            let length = plane.truncate().length();
            if length > 0.0 {
                (plane / length).to_array()
            } else {
                plane.to_array()
            }
        });
        let focus = focus.filter(|point| point.is_finite()).unwrap_or(eye);
        Some(Self {
            planes,
            frustum_origin,
            eye,
            focus,
        })
    }

    fn overlap(&self, row: &GpuWorldInteractor3d, influence_margin: f32) -> Option<Overlap> {
        let center =
            Vec3::from_slice(&row.position_radius).as_dvec3() - self.frustum_origin.as_dvec3();
        let segment =
            Vec3::from_slice(&row.axis_half_height).as_dvec3() * f64::from(row.axis_half_height[3]);
        let radius = f64::from(row.position_radius[3]) + f64::from(row.params[0]);
        if !center.is_finite() || !segment.is_finite() || !radius.is_finite() {
            return None;
        }
        let margin = f64::from(influence_margin.max(0.0));
        let mut overlap = Overlap::Base;
        for [x, y, z, offset] in self.planes {
            let signed_distance = x * center.x + y * center.y + z * center.z + offset;
            // A capsule adds the projection of its axial segment to the spherical support.
            let support = radius + (x * segment.x + y * segment.y + z * segment.z).abs();
            let separation = -signed_distance - support;
            if separation > margin {
                return None;
            }
            if separation > 0.0 {
                overlap = Overlap::Margin;
            }
        }
        Some(overlap)
    }

    pub(crate) fn select_layered(
        &self,
        selection: &mut WorldInteractorSelection,
        view_mask: RenderLayers,
        samples: &[WorldInteractorSample],
        influence_margin: f32,
        eligible: impl FnMut(&GpuWorldInteractor3d) -> bool,
    ) {
        let samples = samples.iter().filter_map(|sample| {
            sample
                .eligible(view_mask)
                .then_some((sample.entity, &sample.row))
        });
        self.select(selection, samples, influence_margin, eligible);
    }

    fn select<'a>(
        &self,
        selection: &mut WorldInteractorSelection,
        samples: impl Iterator<Item = (Entity, &'a GpuWorldInteractor3d)>,
        influence_margin: f32,
        mut eligible: impl FnMut(&GpuWorldInteractor3d) -> bool,
    ) {
        let capacity = MAX_WORLD_INTERACTORS - selection.len;
        if capacity == 0 {
            return;
        }
        let empty = GpuWorldInteractor3d::zeroed();
        let mut ranked = [RankedSample {
            overlap: Overlap::Base,
            focus_distance: 0.0,
            eye_distance: 0.0,
            entity: Entity::PLACEHOLDER,
            row: &empty,
        }; MAX_WORLD_INTERACTORS];
        let mut len = 0;
        let focus = self.focus.as_dvec3();
        let eye = self.eye.as_dvec3();
        for (entity, row) in samples {
            if !eligible(row) {
                continue;
            }
            let Some(overlap) = self.overlap(row, influence_margin) else {
                continue;
            };
            let center = Vec3::from_slice(&row.position_radius).as_dvec3();
            let entry = RankedSample {
                overlap,
                focus_distance: center.distance_squared(focus),
                eye_distance: center.distance_squared(eye),
                entity,
                row,
            };
            let slot = ranked[..len].partition_point(|other| other.cmp(&entry).is_le());
            if slot < capacity {
                len = (len + 1).min(capacity);
                ranked.copy_within(slot..len - 1, slot + 1);
                ranked[slot] = entry;
            }
        }
        selection.extend(ranked[..len].iter().map(|rank| *rank.row));
    }
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Overlap {
    Base,
    Margin,
}

#[derive(Clone, Copy)]
struct RankedSample<'a> {
    overlap: Overlap,
    focus_distance: f64,
    eye_distance: f64,
    entity: Entity,
    row: &'a GpuWorldInteractor3d,
}

impl RankedSample<'_> {
    fn cmp(&self, other: &Self) -> Ordering {
        self.overlap
            .cmp(&other.overlap)
            .then_with(|| self.focus_distance.total_cmp(&other.focus_distance))
            .then_with(|| self.eye_distance.total_cmp(&other.eye_distance))
            .then_with(|| self.entity.cmp(&other.entity))
    }
}

pub(crate) fn interactor_buffer(
    gpu: &mut RenderFeature3dPrepare<'_, '_>,
    label: &str,
    budget: &nara_render_core::gpu::GpuByteBudget,
) -> Result<
    nara_render_core::gpu::MeteredAllocation<wgpu::Buffer>,
    nara_render_core::gpu::WgpuRenderError,
> {
    gpu.uploads().create_buffer(
        &wgpu::BufferDescriptor {
            label: Some(label),
            size: (MAX_WORLD_INTERACTORS * size_of::<GpuWorldInteractor3d>()) as u64,
            usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        },
        Some(budget),
    )
}
