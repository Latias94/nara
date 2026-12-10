use std::{cmp::Ordering, collections::HashMap};

use bytemuck::Zeroable;
use nara_app::{App, CoreStage, PluginError, VirtualTime};
use nara_core::{Mat4, Vec2, Vec3};
use nara_ecs::{
    DetectChanges, Entity, IntoScheduleConfigs, IntoSystem, Local, Query, Res, ResMut, Resource,
    SystemSet, World, bevy_ecs::change_detection::Tick,
};
use nara_render_3d::RenderFeature3dPrepare;
use nara_render_core::ExtractedView;
use nara_render_data::RenderLayers;
use nara_scene::{
    WorldOriginOffset3d, WorldOriginRebaseSet,
    spatial::{GlobalTransform3d, SpatialSet},
};

pub use nara_render_data::world3d::{
    GpuWorldInteractor3d, InteractorShape3d, MAX_WORLD_INTERACTORS, WorldInteractor3d,
    WorldInteractorState3d,
};

/// World3d's authoritative interactor sampling and velocity reset consumption.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, SystemSet)]
pub struct WorldInteractorExtractSet;

/// One CPU sample with its captured render-layer membership.
#[derive(Clone, Copy, Debug)]
pub struct WorldInteractorSample {
    pub entity: Entity,
    pub row: GpuWorldInteractor3d,
    /// Untagged interactors affect every view.
    pub render_layers: Option<RenderLayers>,
}

/// Render-layer sidecar for the authoritative [`WorldInteractorState3d`] snapshot.
#[derive(Default, Resource)]
pub struct WorldInteractorLayerSnapshot {
    tagged: HashMap<Entity, RenderLayers>,
    state_tick: Option<Tick>,
}

pub(crate) fn world_interactor_samples(
    world: &World,
) -> impl Iterator<Item = WorldInteractorSample> + '_ {
    let state = world.get_resource_ref::<WorldInteractorState3d>();
    let layers = world
        .get_resource::<WorldInteractorLayerSnapshot>()
        .filter(|snapshot| {
            state
                .as_ref()
                .is_some_and(|state| snapshot.state_tick == Some(state.last_changed()))
        });
    state
        .into_iter()
        .flat_map(|state| state.into_inner().samples())
        .map(move |(entity, row)| WorldInteractorSample {
            entity,
            row,
            // A directly extracted state has no companion snapshot. Use the entity's layers.
            render_layers: layers.map_or_else(
                || world.get::<RenderLayers>(entity).copied(),
                |snapshot| snapshot.tagged.get(&entity).copied(),
            ),
        })
}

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
    pub(crate) fn for_shadow(clip: Mat4, eye: Vec3) -> Option<Self> {
        Self::from_clip(clip, Vec3::ZERO, eye, None)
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
                .render_layers
                .is_none_or(|layers| view_mask.intersects(layers))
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
) -> wgpu::Buffer {
    gpu.create_buffer(&wgpu::BufferDescriptor {
        label: Some(label),
        size: (MAX_WORLD_INTERACTORS * size_of::<GpuWorldInteractor3d>()) as u64,
        usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
        mapped_at_creation: false,
    })
}

pub(crate) fn install(app: &mut App) -> Result<(), PluginError> {
    app.init_resource::<WorldInteractorState3d>()?
        .init_resource::<WorldInteractorLayerSnapshot>()?
        .add_systems(
            CoreStage::PostUpdate,
            // Keep sampling and reset consumption in one scheduled system.
            extract_world_interactors
                .pipe(clear_velocity_resets)
                .in_set(WorldInteractorExtractSet)
                .after(SpatialSet::PostUpdate)
                .after(WorldOriginRebaseSet),
        )?;
    Ok(())
}

/// Samples shared interactor components. Order consumers of the authoritative state after
/// [`WorldInteractorExtractSet`].
pub fn extract_world_interactors(
    time: Res<VirtualTime>,
    origin: Option<Res<WorldOriginOffset3d>>,
    mut previous_origin: Local<WorldOriginOffset3d>,
    interactors: Query<(
        Entity,
        &WorldInteractor3d,
        &GlobalTransform3d,
        Option<&RenderLayers>,
    )>,
    mut state: ResMut<WorldInteractorState3d>,
    mut layers: Option<ResMut<WorldInteractorLayerSnapshot>>,
) {
    let mut tagged = layers.as_deref_mut().map(|layers| {
        layers.tagged.clear();
        &mut layers.tagged
    });
    let origin = origin.as_deref().copied().unwrap_or_default();
    let previous_origin = std::mem::replace(&mut *previous_origin, origin);
    let dt = time.delta_seconds();
    let samples = interactors
        .iter()
        .map(|(entity, interactor, transform, mask)| {
            if let Some((&mask, tagged)) = mask.zip(tagged.as_deref_mut()) {
                tagged.insert(entity, mask);
            }
            (entity, interactor, transform)
        });
    if dt > 0.0 && origin.accumulated_offset != previous_origin.accumulated_offset {
        let previous: HashMap<_, _> = state
            .samples()
            .map(|(entity, row)| {
                let world =
                    previous_origin.local_to_world_f64(Vec3::from_slice(&row.position_radius));
                (entity, origin.world_f64_to_local(world))
            })
            .collect();
        let corrected: Vec<_> = samples
            .map(|(entity, &interactor, transform)| {
                let mut interactor = interactor;
                if !interactor.reset_velocity && interactor.velocity_override.is_none() {
                    interactor.velocity_override = previous
                        .get(&entity)
                        .map(|&last| (transform.translation() - last) / dt);
                }
                (entity, interactor, transform)
            })
            .collect();
        state.extract(
            dt,
            corrected
                .iter()
                .map(|(entity, interactor, transform)| (*entity, interactor, *transform)),
        );
    } else {
        state.extract(dt, samples);
    }
    if let Some(mut layers) = layers {
        layers.state_tick = Some(state.last_changed());
    }
}

fn clear_velocity_resets(mut interactors: Query<(&mut WorldInteractor3d, &GlobalTransform3d)>) {
    // Clear every sampled candidate, including those culled from the GPU rows.
    for (mut interactor, transform) in &mut interactors {
        if interactor.reset_velocity && interactor.enabled && transform.affine().is_finite() {
            interactor.reset_velocity = false;
        }
    }
}

#[cfg(test)]
mod tests {
    use nara_ecs::{Mut, Schedule};

    use super::*;

    #[test]
    fn authoritative_layer_snapshot_follows_the_sampled_state() {
        let mut world = World::new();
        world.init_resource::<VirtualTime>();
        world.init_resource::<WorldInteractorState3d>();
        world.init_resource::<WorldInteractorLayerSnapshot>();
        let original_layers = RenderLayers::layer(2);
        let entity = world
            .spawn((
                WorldInteractor3d::default(),
                GlobalTransform3d::default(),
                original_layers,
            ))
            .id();
        let mut schedule = Schedule::default();
        schedule.add_systems(extract_world_interactors.pipe(clear_velocity_resets));
        schedule.run(&mut world);

        world.entity_mut(entity).remove::<RenderLayers>();
        let original = world_interactor_samples(&world).next().unwrap();
        assert_eq!(original.entity, entity);
        assert_eq!(original.render_layers, Some(original_layers));

        let new_layers = RenderLayers::layer(3);
        world.entity_mut(entity).insert(new_layers);
        world.resource_scope(|world, mut state: Mut<WorldInteractorState3d>| {
            let mut query = world.query::<(Entity, &WorldInteractor3d, &GlobalTransform3d)>();
            state.extract(0.0, query.iter(world));
        });
        let manual = world_interactor_samples(&world).next().unwrap();
        assert_eq!(manual.render_layers, Some(new_layers));

        world.entity_mut(entity).remove::<RenderLayers>();
        schedule.run(&mut world);
        world.entity_mut(entity).insert(new_layers);
        let untagged = world_interactor_samples(&world).next().unwrap();
        assert_eq!(untagged.render_layers, None);

        assert!(world.despawn(entity));
        schedule.run(&mut world);
        assert!(world_interactor_samples(&world).next().is_none());
    }
}
