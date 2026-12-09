use std::collections::HashMap;

use nara_core::{Vec3, Vec4};
use nara_ecs::{Entity, World, bevy_ecs::world::WorldId};

use crate::{GpuWorldInteractor3d, WorldInteractorState3d};

const FOOTPRINT_LIFETIME: f64 = 2.2;

struct Footprint {
    entity: Entity,
    row: GpuWorldInteractor3d,
    last_contact: f64,
    order: u64,
    next_in_cell: Option<usize>,
}

/// Keeps contacts until they recover. A view applies its shader budget after spatial selection.
#[derive(Default)]
pub(super) struct FootprintTrail {
    footprints: Vec<Footprint>,
    cells: HashMap<[i64; 2], usize>,
    samples: Vec<(Entity, GpuWorldInteractor3d)>,
    order: u64,
    last_sample: Option<(WorldId, f64)>,
}

impl FootprintTrail {
    pub(super) fn samples(&self) -> &[(Entity, GpuWorldInteractor3d)] {
        &self.samples
    }

    pub(super) fn extract(&mut self, world: &World, time: f64) {
        if self
            .last_sample
            .is_some_and(|(id, last)| id != world.id() || time < last)
        {
            self.footprints.clear();
        }
        self.last_sample = Some((world.id(), time));
        self.footprints
            .retain(|footprint| time - footprint.last_contact < FOOTPRINT_LIFETIME);

        self.cells.clear();
        for (index, footprint) in self.footprints.iter_mut().enumerate() {
            let center = Vec3::from_slice(&footprint.row.position_radius);
            footprint.next_in_cell = self.cells.insert(cell(center), index);
        }

        self.samples.clear();
        let active = world
            .get_resource::<WorldInteractorState3d>()
            .into_iter()
            .flat_map(WorldInteractorState3d::samples);
        for (entity, row) in active.filter(|(_, row)| row.velocity_strength[3] > 0.0) {
            self.stamp(entity, row, time);
            self.samples.push((entity, row));
        }
        let end = (-2.2 * FOOTPRINT_LIFETIME as f32).exp();
        self.samples.extend(
            self.footprints
                .iter()
                .filter(|footprint| footprint.last_contact < time)
                .map(|footprint| {
                    let age = (time - footprint.last_contact) as f32;
                    let mut row = footprint.row;
                    row.velocity_strength[3] *= ((-2.2 * age).exp() - end) / (1.0 - end);
                    (footprint.entity, row)
                }),
        );
    }

    fn stamp(&mut self, entity: Entity, row: GpuWorldInteractor3d, time: f64) {
        let center = Vec3::from_slice(&row.position_radius);
        let axis = Vec4::from_array(row.axis_half_height);
        let spacing = (0.45 * (row.position_radius[3] + row.params[0])).clamp(0.12, 1.0);
        let [x, z] = cell(center);
        let mut nearby: Option<usize> = None;
        for x in x.saturating_sub(1)..=x.saturating_add(1) {
            for z in z.saturating_sub(1)..=z.saturating_add(1) {
                let mut next = self.cells.get(&[x, z]).copied();
                while let Some(index) = next {
                    let previous = &self.footprints[index];
                    next = previous.next_in_cell;
                    let old_center = Vec3::from_slice(&previous.row.position_radius);
                    let old_axis = Vec4::from_array(previous.row.axis_half_height);
                    if nearby.is_none_or(|other| self.footprints[other].order < previous.order)
                        && center.distance_squared(old_center) <= spacing * spacing
                        && (axis.w - old_axis.w).abs() <= spacing
                        && (axis.w + old_axis.w < spacing
                            || axis.truncate().dot(old_axis.truncate()).abs() > 0.85)
                    {
                        nearby = Some(index);
                    }
                }
            }
        }
        self.order = self.order.saturating_add(1);
        if let Some(index) = nearby {
            let footprint = &mut self.footprints[index];
            let anchor = footprint.row.position_radius;
            footprint.row = row;
            footprint.row.position_radius[..3].copy_from_slice(&anchor[..3]);
            footprint.entity = entity;
            footprint.last_contact = time;
            footprint.order = self.order;
        } else {
            let head = self.cells.insert([x, z], self.footprints.len());
            self.footprints.push(Footprint {
                entity,
                row,
                last_contact: time,
                order: self.order,
                next_in_cell: head,
            });
        }
    }
}

fn cell(center: Vec3) -> [i64; 2] {
    [center.x.floor() as i64, center.z.floor() as i64]
}
