use std::{collections::HashMap, time::Duration};

use nara_app::VirtualTime;
use nara_core::{Mat4, Vec3, Vec4};
use nara_ecs::{Entity, World, bevy_ecs::world::WorldId};
use nara_render_core::ExtractedView;
use nara_render_data::RenderLayers;
use nara_scene::{
    WorldOriginOffset3d,
    spatial::{OriginExempt, hierarchy_into},
};

use crate::interactors::{
    InteractorView, WorldInteractorSample, WorldInteractorSelection, world_interactor_samples,
};

const FOOTPRINT_LIFETIME: Duration = Duration::from_millis(2_200);

struct Footprint {
    sample: WorldInteractorSample,
    exempt_root: Option<Entity>,
    last_contact: Duration,
    order: u64,
    next_in_cell: Option<usize>,
}

/// Keeps contacts until they recover. A view applies its shader budget after spatial selection.
#[derive(Default)]
pub(super) struct FootprintTrail {
    footprints: Vec<Footprint>,
    cells: HashMap<[i64; 3], usize>,
    contacts: HashMap<(Entity, Option<RenderLayers>, Option<Entity>), usize>,
    samples: Vec<WorldInteractorSample>,
    active_count: usize,
    order: u64,
    last_sample: Option<(WorldId, Duration)>,
    origin: WorldOriginOffset3d,
    contact_ancestry: Vec<Entity>,
}

impl FootprintTrail {
    #[cfg(test)]
    fn select(
        &self,
        view: &ExtractedView,
        mask: RenderLayers,
        shadow_projection: Option<(Mat4, Vec3)>,
        margin: f32,
    ) -> WorldInteractorSelection {
        self.select_mode(view, mask, shadow_projection, margin, true, None)
    }

    #[cfg(test)]
    fn select_live_only(
        &self,
        view: &ExtractedView,
        mask: RenderLayers,
        shadow_projection: Option<(Mat4, Vec3)>,
        margin: f32,
    ) -> WorldInteractorSelection {
        self.select_mode(view, mask, shadow_projection, margin, false, None)
    }

    pub(super) fn select_mode(
        &self,
        view: &ExtractedView,
        mask: RenderLayers,
        shadow_projection: Option<(Mat4, Vec3)>,
        margin: f32,
        include_history: bool,
        bounds: Option<nara_core::Aabb3d>,
    ) -> WorldInteractorSelection {
        let mut selection = WorldInteractorSelection::default();
        let view = shadow_projection.map_or_else(
            || InteractorView::new(view, None),
            |(clip, origin)| InteractorView::for_shadow(clip, origin),
        );
        if let Some(view) = view {
            let (active, history) = self.samples.split_at(self.active_count);
            let touches = |row: &crate::GpuWorldInteractor3d| {
                bounds.is_none_or(|bounds| {
                    let center = Vec3::from_slice(&row.position_radius);
                    let axis = Vec3::from_slice(&row.axis_half_height) * row.axis_half_height[3];
                    let reach =
                        axis.abs() + Vec3::splat(row.position_radius[3] + row.params[0] + margin);
                    (center + reach).cmpge(bounds.min()).all()
                        && (center - reach).cmple(bounds.max()).all()
                })
            };
            view.select_layered(&mut selection, mask, active, margin, touches);
            if include_history {
                view.select_layered(&mut selection, mask, history, margin, touches);
            }
        }
        selection
    }

    pub(super) fn extract_live(&mut self, world: &World) {
        self.samples.clear();
        self.samples
            .extend(world_interactor_samples(world).filter(|s| s.row.velocity_strength[3] > 0.0));
        self.active_count = self.samples.len();
        // Keep the last CPU timestamp and origin until fallback resumes.
    }
    pub(super) fn extract(&mut self, world: &World, time: VirtualTime) {
        let elapsed = time.elapsed;
        let previous = self
            .last_sample
            .filter(|&(id, last)| id == world.id() && elapsed >= last);
        let origin = world
            .get_resource::<WorldOriginOffset3d>()
            .copied()
            .unwrap_or_default();
        if previous.is_none() {
            self.footprints.clear();
        } else if self.origin.accumulated_offset != origin.accumulated_offset {
            let shift: [f64; 3] = std::array::from_fn(|i| {
                self.origin.accumulated_offset[i] - origin.accumulated_offset[i]
            });
            for footprint in self
                .footprints
                .iter_mut()
                .filter(|footprint| footprint.exempt_root.is_none())
            {
                let position = &mut footprint.sample.row.position_radius[..3];
                for (axis, delta) in position.iter_mut().zip(shift) {
                    *axis = (f64::from(*axis) + delta) as f32;
                }
            }
        }
        self.origin = origin;
        // Repeated extraction and paused movement only replace the active samples.
        let stamp_contacts =
            !time.delta.is_zero() && previous.is_none_or(|(_, last)| elapsed > last);
        self.last_sample = Some((world.id(), elapsed));
        self.footprints
            .retain(|footprint| elapsed - footprint.last_contact < FOOTPRINT_LIFETIME);

        self.cells.clear();
        self.contacts.clear();
        if stamp_contacts {
            for (index, footprint) in self.footprints.iter_mut().enumerate() {
                let center = Vec3::from_slice(&footprint.sample.row.position_radius);
                footprint.next_in_cell = self.cells.insert(cell(center), index);
                let key = (
                    footprint.sample.entity,
                    footprint.sample.render_layers,
                    footprint.exempt_root,
                );
                self.contacts.insert(key, index);
            }
        }

        self.samples.clear();
        for sample in
            world_interactor_samples(world).filter(|sample| sample.row.velocity_strength[3] > 0.0)
        {
            if stamp_contacts && self.samples.len() < MAX_HISTORY {
                let exempt_root =
                    if hierarchy_into(world, sample.entity, &mut self.contact_ancestry) {
                        self.contact_ancestry
                            .iter()
                            .rev()
                            .copied()
                            .find(|&entity| world.get::<OriginExempt>(entity).is_some())
                    } else {
                        None
                    };
                self.stamp(sample, exempt_root, elapsed);
            }
            self.samples.push(sample);
        }
        self.active_count = self.samples.len();
        let end = (-2.2 * FOOTPRINT_LIFETIME.as_secs_f32()).exp();
        self.samples.extend(
            self.footprints
                .iter()
                .filter(|footprint| footprint.last_contact < elapsed)
                .map(|footprint| {
                    let age = (elapsed - footprint.last_contact).as_secs_f32();
                    let mut sample = footprint.sample;
                    sample.row.velocity_strength[3] *= ((-2.2 * age).exp() - end) / (1.0 - end);
                    sample
                }),
        );
    }

    fn stamp(
        &mut self,
        mut sample: WorldInteractorSample,
        exempt_root: Option<Entity>,
        time: Duration,
    ) {
        let row = sample.row;
        let center = Vec3::from_slice(&row.position_radius);
        let axis = Vec4::from_array(row.axis_half_height);
        let spacing = (0.45 * (row.position_radius[3] + row.params[0])).clamp(0.12, 1.0);
        let [x, y, z] = cell(center);
        let key = (sample.entity, sample.render_layers, exempt_root);
        let matches = |previous: &Footprint| {
            let old_center = Vec3::from_slice(&previous.sample.row.position_radius);
            let old_axis = Vec4::from_array(previous.sample.row.axis_half_height);
            exempt_root == previous.exempt_root
                && sample.render_layers == previous.sample.render_layers
                && center.distance_squared(old_center) <= spacing * spacing
                && (axis.w - old_axis.w).abs() <= spacing
                && (axis.w + old_axis.w < spacing
                    || axis.truncate().dot(old_axis.truncate()).abs() > 0.85)
        };
        let mut nearby = self
            .contacts
            .get(&key)
            .copied()
            .filter(|&idx| matches(&self.footprints[idx]));
        if nearby.is_none() {
            for x in x.saturating_sub(1)..=x.saturating_add(1) {
                for y in y.saturating_sub(1)..=y.saturating_add(1) {
                    for z in z.saturating_sub(1)..=z.saturating_add(1) {
                        let mut next = self.cells.get(&[x, y, z]).copied();
                        let mut visited = 0;
                        while let Some(index) = next {
                            if visited == MAX_CELL_VISITS {
                                break;
                            }
                            visited += 1;
                            let previous = &self.footprints[index];
                            next = previous.next_in_cell;
                            if matches(previous)
                                && nearby.is_none_or(|other| {
                                    self.footprints[other].order < previous.order
                                })
                            {
                                nearby = Some(index);
                            }
                        }
                    }
                }
            }
        }
        self.order = self.order.saturating_add(1);
        if let Some(index) = nearby {
            self.contacts.insert(key, index);
            let footprint = &mut self.footprints[index];
            let anchor = footprint.sample.row.position_radius;
            sample.row.position_radius[..3].copy_from_slice(&anchor[..3]);
            footprint.sample = sample;
            footprint.last_contact = time;
            footprint.order = self.order;
        } else {
            if self.footprints.len() >= MAX_HISTORY {
                return;
            }
            self.contacts.insert(key, self.footprints.len());
            let head = self.cells.insert([x, y, z], self.footprints.len());
            self.footprints.push(Footprint {
                sample,
                exempt_root,
                last_contact: time,
                order: self.order,
                next_in_cell: head,
            });
        }
    }
}

const MAX_HISTORY: usize = 8192;
const MAX_CELL_VISITS: usize = 16;
fn cell(center: Vec3) -> [i64; 3] {
    center.floor().to_array().map(|v| v as i64)
}

#[cfg(test)]
#[test]
fn select_live_only_excludes_decayed_cpu_footprint_history() {
    use nara_ecs::Mut;
    use nara_render_core::{RenderTarget, RenderViewId, ViewLoadOp, ViewMapping3d, ViewportRect};
    use nara_scene::spatial::{GlobalTransform, Transform};

    use crate::{WorldInteractor3d, WorldInteractorState3d};

    let mut world = World::new();
    world.init_resource::<WorldInteractorState3d>();
    let layers = RenderLayers::DEFAULT;
    let first = world
        .spawn((
            WorldInteractor3d::default(),
            GlobalTransform::from_transform(Transform::from_xyz(0.0, 0.0, 2.0)),
            layers,
        ))
        .id();
    let mut trail = FootprintTrail::default();
    let sample = |w: &mut World, t: &mut FootprintTrail, elapsed_ms: u64, delta_ms: u64| {
        let time = VirtualTime {
            elapsed: Duration::from_millis(elapsed_ms),
            delta: Duration::from_millis(delta_ms),
            ..Default::default()
        };
        w.resource_scope(|w, mut state: Mut<WorldInteractorState3d>| {
            let mut query = w.query::<(Entity, &WorldInteractor3d, &GlobalTransform)>();
            state.extract(time.delta_seconds(), Default::default(), query.iter(w));
        });
        t.extract(w, time);
    };

    sample(&mut world, &mut trail, 100, 100);
    assert!(world.despawn(first));
    let live_pos = Vec3::new(3.0, 0.0, 2.0);
    world.spawn((
        WorldInteractor3d::default(),
        GlobalTransform::from_transform(Transform::from_translation(live_pos)),
        layers,
    ));
    sample(&mut world, &mut trail, 150, 50);

    let view = ExtractedView {
        view_layers: nara_render_core::RenderLayerMask::DEFAULT,
        id: RenderViewId::try_acquire().unwrap(),
        camera_entity: Entity::PLACEHOLDER,
        target: RenderTarget::PrimaryWindow,
        order: 0,
        viewport: ViewportRect::new(0, 0, 100, 100).unwrap(),
        mapping: ViewMapping3d::new(Mat4::from_scale(Vec3::new(0.1, 1.0, 0.1)))
            .unwrap()
            .into(),
        load: ViewLoadOp::Load,
    };
    assert_eq!(trail.select(&view, layers, None, 0.0).rows().len(), 2);
    let live_only = trail.select_live_only(&view, layers, None, 0.0);
    assert_eq!(live_only.rows().len(), 1);
    assert_eq!(
        &live_only.rows()[0].position_radius[..3],
        &live_pos.to_array()
    );
}

#[cfg(test)]
#[path = "../../../tests/unit/foliage_interactions.rs"]
mod tests;
