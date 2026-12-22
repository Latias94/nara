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
    cells: HashMap<[i64; 2], usize>,
    samples: Vec<WorldInteractorSample>,
    active_count: usize,
    order: u64,
    last_sample: Option<(WorldId, Duration)>,
    origin: WorldOriginOffset3d,
    contact_ancestry: Vec<Entity>,
}

impl FootprintTrail {
    pub(super) fn select(
        &self,
        view: &ExtractedView,
        mask: RenderLayers,
        shadow_projection: Option<(Mat4, Vec3)>,
        margin: f32,
    ) -> WorldInteractorSelection {
        let mut selection = WorldInteractorSelection::default();
        let view = shadow_projection.map_or_else(
            || InteractorView::new(view, None),
            |(clip, origin)| InteractorView::for_shadow(clip, origin),
        );
        if let Some(view) = view {
            let (active, history) = self.samples.split_at(self.active_count);
            view.select_layered(&mut selection, mask, active, margin, |_| true);
            view.select_layered(&mut selection, mask, history, margin, |_| true);
        }
        selection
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

        if stamp_contacts {
            self.cells.clear();
            for (index, footprint) in self.footprints.iter_mut().enumerate() {
                let center = Vec3::from_slice(&footprint.sample.row.position_radius);
                footprint.next_in_cell = self.cells.insert(cell(center), index);
            }
        }

        self.samples.clear();
        for sample in
            world_interactor_samples(world).filter(|sample| sample.row.velocity_strength[3] > 0.0)
        {
            if stamp_contacts {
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
        let [x, z] = cell(center);
        let mut nearby: Option<usize> = None;
        for x in x.saturating_sub(1)..=x.saturating_add(1) {
            for z in z.saturating_sub(1)..=z.saturating_add(1) {
                let mut next = self.cells.get(&[x, z]).copied();
                while let Some(index) = next {
                    let previous = &self.footprints[index];
                    next = previous.next_in_cell;
                    let old_center = Vec3::from_slice(&previous.sample.row.position_radius);
                    let old_axis = Vec4::from_array(previous.sample.row.axis_half_height);
                    if exempt_root == previous.exempt_root
                        && sample.render_layers == previous.sample.render_layers
                        && nearby.is_none_or(|other| self.footprints[other].order < previous.order)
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
            let anchor = footprint.sample.row.position_radius;
            sample.row.position_radius[..3].copy_from_slice(&anchor[..3]);
            footprint.sample = sample;
            footprint.last_contact = time;
            footprint.order = self.order;
        } else {
            let head = self.cells.insert([x, z], self.footprints.len());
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

fn cell(center: Vec3) -> [i64; 2] {
    [center.x.floor() as i64, center.z.floor() as i64]
}

#[cfg(test)]
mod tests {
    use nara_ecs::{Entity, Mut};
    use nara_render_core::{RenderTarget, RenderViewId, ViewLoadOp, ViewMapping3d, ViewportRect};
    use nara_scene::spatial::{GlobalTransform, Transform};

    use super::*;
    use crate::{MAX_WORLD_INTERACTORS, WorldInteractor3d, WorldInteractorState3d};

    fn view(clip: Mat4) -> ExtractedView {
        ExtractedView {
            view_layers: nara_render_core::RenderLayerMask::DEFAULT,
            id: RenderViewId::try_acquire().unwrap(),
            camera_entity: Entity::PLACEHOLDER,
            target: RenderTarget::PrimaryWindow,
            order: 0,
            viewport: ViewportRect::new(0, 0, 100, 100).unwrap(),
            mapping: ViewMapping3d::new(clip).unwrap().into(),
            load: ViewLoadOp::Load,
        }
    }

    fn spawn_contact(world: &mut World, position: Vec3, layers: RenderLayers) -> Entity {
        world
            .spawn((
                WorldInteractor3d::default(),
                GlobalTransform::from_transform(Transform::from_translation(position)),
                layers,
            ))
            .id()
    }

    fn sample(world: &mut World, trail: &mut FootprintTrail, elapsed_ms: u64, delta_ms: u64) {
        world.init_resource::<WorldInteractorState3d>();
        let time = VirtualTime {
            elapsed: Duration::from_millis(elapsed_ms),
            delta: Duration::from_millis(delta_ms),
            ..Default::default()
        };
        world.resource_scope(|world, mut state: Mut<WorldInteractorState3d>| {
            let mut query = world.query::<(Entity, &WorldInteractor3d, &GlobalTransform)>();
            state.extract(time.delta_seconds(), Default::default(), query.iter(world));
        });
        trail.extract(world, time);
    }

    #[test]
    fn live_contact_outranks_a_full_budget_of_closer_footprints() {
        let mut world = World::new();
        let mut trail = FootprintTrail::default();
        let layers = RenderLayers::DEFAULT;
        let history: Vec<_> = (0..MAX_WORLD_INTERACTORS)
            .map(|i| {
                let position = Vec3::new((i % 8) as f32 * 0.5, 0.0, 2.0 + (i / 8) as f32 * 0.5);
                spawn_contact(&mut world, position, layers)
            })
            .collect();
        sample(&mut world, &mut trail, 100, 100);
        for entity in history {
            assert!(world.despawn(entity));
        }
        let contact = Vec3::new(8.0, 0.0, 2.0);
        spawn_contact(&mut world, contact, layers);
        sample(&mut world, &mut trail, 150, 50);
        assert_eq!(trail.samples.len(), MAX_WORLD_INTERACTORS + 1);

        let view = view(Mat4::from_scale(Vec3::new(0.1, 1.0, 0.1)));
        let selection = trail.select(&view, layers, None, 0.0);
        assert_eq!(selection.rows().len(), MAX_WORLD_INTERACTORS);
        assert_eq!(
            &selection.rows()[0].position_radius[..3],
            &contact.to_array()
        );
    }

    #[test]
    fn shadow_projection_selects_off_camera_contacts_on_the_view_mask() {
        let mut world = World::new();
        let mut trail = FootprintTrail::default();
        let mask = RenderLayers::DEFAULT;
        let origin = Vec3::X * 2_097_152.0;
        let contact = origin + Vec3::new(4.0, 0.0, 0.5);
        spawn_contact(&mut world, contact, mask);
        spawn_contact(&mut world, contact, RenderLayers::layer(1));
        spawn_contact(&mut world, origin - Vec3::X * 4.0, mask);
        sample(&mut world, &mut trail, 100, 100);

        let camera = view(Mat4::IDENTITY);
        assert!(trail.select(&camera, mask, None, 0.0).rows().is_empty());
        let cascade = Mat4::from_translation(Vec3::new(-4.0, 0.0, 0.0));
        let selection = trail.select(&camera, mask, Some((cascade, origin)), 0.0);
        assert_eq!(selection.rows().len(), 1);
        assert_eq!(
            &selection.rows()[0].position_radius[..3],
            &contact.to_array()
        );
    }

    #[test]
    fn paused_updates_move_only_the_current_contact() {
        let mut world = World::new();
        let mut trail = FootprintTrail::default();
        let entity = spawn_contact(&mut world, Vec3::ZERO, RenderLayers::DEFAULT);
        sample(&mut world, &mut trail, 100, 100);

        for x in 1..=100 {
            world
                .entity_mut(entity)
                .insert(GlobalTransform::from_transform(Transform::from_xyz(
                    x as f32, 0.0, 0.0,
                )));
            sample(&mut world, &mut trail, 100, 0);
            assert_eq!(trail.footprints.len(), 1);
            assert_eq!(trail.samples.len(), 1);
            assert_eq!(trail.samples[0].row.position_radius[0], x as f32);
        }

        sample(&mut world, &mut trail, 150, 50);
        assert_eq!(trail.footprints.len(), 2);
        assert_eq!(trail.footprints[0].sample.row.position_radius[0], 0.0);
        assert_eq!(trail.footprints[1].sample.row.position_radius[0], 100.0);
    }

    #[test]
    fn coincident_contacts_keep_separate_layer_footprints() {
        let mut world = World::new();
        let mut trail = FootprintTrail::default();
        let masks = [RenderLayers::DEFAULT, RenderLayers::layer(1)];
        let position = Vec3::new(0.0, 0.0, 0.5);
        let entities = masks.map(|mask| spawn_contact(&mut world, position, mask));
        sample(&mut world, &mut trail, 100, 100);
        for entity in entities {
            assert!(world.despawn(entity));
        }
        sample(&mut world, &mut trail, 150, 50);

        let view = view(Mat4::IDENTITY);
        for mask in masks {
            let selection = trail.select(&view, mask, None, 0.0);
            assert_eq!(selection.rows().len(), 1);
            let strength = selection.rows()[0].velocity_strength[3];
            assert!(strength > 0.0 && strength < 1.0);
        }
    }

    #[test]
    fn movable_footprints_keep_small_residuals_at_large_origin_offsets() {
        let mut world = World::new();
        let mut trail = FootprintTrail::default();
        let initial_offset = 1.0e20;
        world.insert_resource(WorldOriginOffset3d {
            accumulated_offset: [initial_offset, 0.0, 0.0],
            ..Default::default()
        });
        let entity = spawn_contact(&mut world, Vec3::new(0.25, 0.0, 0.5), RenderLayers::DEFAULT);
        sample(&mut world, &mut trail, 100, 100);
        assert!(world.despawn(entity));
        world
            .resource_mut::<WorldOriginOffset3d>()
            .accumulated_offset[0] += 65_536.0;
        sample(&mut world, &mut trail, 150, 0);
        assert_eq!(trail.active_count, 0);
        assert_eq!(trail.samples.len(), 1);
        assert_eq!(trail.samples[0].row.position_radius[0], -65_535.75);
    }

    #[test]
    fn coincident_contacts_in_one_domain_still_merge() {
        let mut world = World::new();
        let mut trail = FootprintTrail::default();
        for _ in 0..2 {
            spawn_contact(&mut world, Vec3::ZERO, RenderLayers::DEFAULT);
        }
        sample(&mut world, &mut trail, 100, 100);
        assert_eq!(trail.active_count, 2);
        assert_eq!(trail.footprints.len(), 1);
    }

    #[test]
    fn retained_footprints_follow_their_contact_domains_through_paused_rebases() {
        use nara_app::{App, RuntimeTimeSettings};
        use nara_ecs::{ChildOf, Disabled};
        use nara_scene::{FloatingOrigin3d, FloatingOriginSettings3d, spatial::SpatialPlugin};

        let mut app = App::new();
        app.add_plugins((
            nara_asset::AssetPlugin,
            SpatialPlugin,
            crate::World3dSimulationPlugin,
        ))
        .unwrap();
        let world = app.world_mut().unwrap();
        world
            .resource_mut::<FloatingOriginSettings3d>()
            .rebase_threshold = 8.0;
        let anchor = world.spawn(FloatingOrigin3d).id();
        let position = Transform::from_xyz(0.0, 0.0, 0.5);
        let layers = RenderLayers::DEFAULT;
        let movable = world
            .spawn((WorldInteractor3d::default(), position, layers))
            .id();
        let [left, right] = [(); 2].map(|()| {
            let root = world.spawn((OriginExempt, Disabled)).id();
            let relay = world.spawn(ChildOf(root)).id();
            world
                .spawn((
                    WorldInteractor3d::default(),
                    position,
                    layers,
                    ChildOf(relay),
                ))
                .id()
        });

        let mut trail = FootprintTrail::default();
        let extract = |trail: &mut FootprintTrail, app: &App| {
            let world = app.world();
            trail.extract(world, *world.resource::<VirtualTime>());
        };
        app.update_with_delta(Duration::from_millis(100)).unwrap();
        extract(&mut trail, &app);
        assert_eq!(trail.active_count, 3);
        assert_eq!(
            trail.footprints.len(),
            3,
            "coincident domains must stay distinct"
        );

        let world = app.world_mut().unwrap();
        assert!(world.despawn(movable));
        assert!(world.despawn(right));
        world.get_mut::<Transform>(left).unwrap().translation.x = 4.0;
        let step = Duration::from_millis(50);
        app.update_with_delta(step).unwrap();
        extract(&mut trail, &app);
        assert_eq!(trail.active_count, 1);
        assert_eq!(trail.footprints.len(), 4);

        let world = app.world_mut().unwrap();
        world
            .resource_mut::<RuntimeTimeSettings>()
            .set_time_scale(0.0)
            .unwrap();
        world.get_mut::<Transform>(left).unwrap().translation.x = 6.0;
        let camera = view(Mat4::IDENTITY);
        let strength_before_pause = trail.samples[trail.active_count].row.velocity_strength[3];
        for (generation, delta, offset) in [(1, 64.0, 64.0), (2, -24.0, 40.0)] {
            app.world_mut()
                .unwrap()
                .get_mut::<Transform>(anchor)
                .unwrap()
                .translation
                .x = delta;
            app.update_with_delta(step).unwrap();
            let origin = app.world().resource::<WorldOriginOffset3d>();
            assert_eq!(origin.generation, generation);
            assert_eq!(origin.accumulated_offset, [offset, 0.0, 0.0]);

            for _ in 0..2 {
                extract(&mut trail, &app);
                assert_eq!(trail.active_count, 1);
                assert_eq!(trail.samples[0].row.position_radius[0], 6.0);
                assert_eq!(trail.footprints.len(), 4);
                let x = |entity| {
                    trail.samples[trail.active_count..]
                        .iter()
                        .find(|sample| sample.entity == entity)
                        .unwrap()
                        .row
                        .position_radius[0]
                };
                assert_eq!(x(movable), -offset as f32);
                assert_eq!(x(left), 0.0);
                assert_eq!(x(right), 0.0);
                let selection = trail.select(&camera, layers, None, 0.0);
                assert_eq!(selection.rows().len(), 2);
                assert!(selection.rows().iter().all(|row| {
                    row.position_radius[0] == 0.0
                        && row.velocity_strength[3] == strength_before_pause
                }));
            }
        }

        app.world_mut()
            .unwrap()
            .resource_mut::<RuntimeTimeSettings>()
            .set_time_scale(1.0)
            .unwrap();
        app.update_with_delta(step).unwrap();
        extract(&mut trail, &app);
        assert_eq!(trail.footprints.len(), 5);
        let selection = trail.select(&camera, layers, None, 0.0);
        assert_eq!(selection.rows().len(), 2);
        assert!(selection.rows().iter().all(|row| {
            let strength = row.velocity_strength[3];
            strength > 0.0 && strength < strength_before_pause
        }));
    }
}
