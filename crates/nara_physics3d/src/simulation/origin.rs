use super::{HierarchyPosition, PreviousPhysicsPose3d, composed_pose};
use crate::{
    ContactEvent3d, ExternalForceAtPoint3d, ExternalImpulseAtPoint3d, ImpactEvent3d,
    VehicleWheelState3d, backend::WorldInner3d,
};
use nara_core::Vec3;
use nara_ecs::MessageCursor;
use nara_ecs::{Entity, EntityHashSet, Local, Messages, Query, Res, ResMut, SystemParam};
use nara_scene::{SpatialRoots, WorldOriginRebaseEvent, WorldOriginRebasePoses3d};

#[cfg(feature = "rapier")]
use super::events::RapierEvents;
use super::{PhysicsWorld3d, hierarchy::SpatialAncestors};

#[derive(SystemParam)]
pub(crate) struct RebaseInputs<'w, 's> {
    pub(crate) wheels: Query<'w, 's, (Entity, &'static mut VehicleWheelState3d)>,
    pub(crate) forces: Query<'w, 's, (Entity, &'static mut ExternalForceAtPoint3d)>,
    pub(crate) impulses: Query<'w, 's, (Entity, &'static mut ExternalImpulseAtPoint3d)>,
    pub(crate) ancestors: SpatialAncestors<'w, 's>,
    pub(crate) visited: Local<'s, EntityHashSet>,
}

#[derive(Default)]
pub(crate) struct RebaseLocals {
    #[cfg(feature = "rapier")]
    events: RapierEvents,
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn rebase_physics(
    event: Res<WorldOriginRebaseEvent>,
    rebased: Res<WorldOriginRebasePoses3d>,
    mut physics: ResMut<PhysicsWorld3d>,
    mut roots: SpatialRoots,
    mut inputs: RebaseInputs,
    #[allow(unused_variables, unused_mut)] mut locals: Local<RebaseLocals>,
    (mut contacts, mut impacts): (
        ResMut<Messages<ContactEvent3d>>,
        ResMut<Messages<ImpactEvent3d>>,
    ),
) -> Result<(), nara_ecs::BevyError> {
    match &mut physics.inner {
        #[cfg(feature = "rapier")]
        WorldInner3d::Rapier(world) => world.rebase_physics(
            &event,
            &rebased,
            &mut roots,
            &mut inputs,
            &mut locals.events,
        ),
        #[cfg(feature = "baryx")]
        WorldInner3d::Baryx(world) => {
            world
                .rebase_physics(&event, &rebased, &mut roots, &mut inputs)
                .map_err(nara_ecs::BevyError::error)?;
        }
    }
    let delta = -event.delta;
    let translate_point = |entity, point| rebased.translate_position(entity, point, delta);
    let translate_contact = |first, second, point| {
        let first = translate_point(first, point);
        let second = translate_point(second, point);
        if first == second {
            first
        } else {
            first * 0.5 + second * 0.5
        }
    };
    for contact in MessageCursor::default().read_mut(&mut contacts) {
        contact.point = translate_contact(contact.a, contact.b, contact.point);
    }
    for impact in MessageCursor::default().read_mut(&mut impacts) {
        impact.point = translate_contact(impact.a, impact.b, impact.point);
    }
    for (entity, mut wheel) in &mut inputs.wheels {
        if let Some(mut contact) = wheel.contact {
            let point = translate_point(contact.entity, contact.point);
            if point != translate_point(entity, contact.point)
                || translate_point(contact.entity, Vec3::ZERO)
                    != translate_point(entity, Vec3::ZERO)
            {
                wheel.contact = None;
                wheel.normal_load = 0.0;
            } else if point != contact.point {
                contact.point = point;
                wheel.contact = Some(contact);
            }
        }
    }
    for (entity, mut force) in &mut inputs.forces {
        let point = translate_point(entity, force.point);
        if point != force.point {
            force.point = point;
        }
    }
    for (entity, mut impulse) in &mut inputs.impulses {
        let point = translate_point(entity, impulse.point);
        if point != impulse.point {
            impulse.point = point;
        }
    }
    Ok(())
}

pub(crate) struct OriginShift<'a> {
    pub(crate) event: &'a WorldOriginRebaseEvent,
    pub(crate) rebased: &'a WorldOriginRebasePoses3d,
}
impl<'a> OriginShift<'a> {
    pub(crate) fn body(
        &self,
        entity: Entity,
        roots: &mut SpatialRoots,
        inputs: &mut RebaseInputs,
        pose: &mut PreviousPhysicsPose3d,
        residual: Option<&mut [f64; 3]>,
        parent: Option<&mut HierarchyPosition>,
    ) -> impl Fn(Vec3) -> Vec3 + use<'a> {
        let event = self.event;
        let rebased = self.rebased;
        let delta = -event.delta;
        let translate_point = move |entity, point| rebased.translate_position(entity, point, delta);
        if roots.contains(entity) {
            pose.translate(|p| translate_point(entity, p));
            if let Some(residual) = residual {
                let rounding = rebased.root_translation_rounding(entity, event.delta);
                for (axis, error) in residual.iter_mut().zip(rounding.to_array()) {
                    *axis -= f64::from(error);
                }
            }
        }
        let authored = parent.map(|position| {
            let previous = position.rounded();
            let recomposed = inputs
                .ancestors
                .get(entity)
                .ok()
                .and_then(|(local, parent, _)| {
                    composed_pose(
                        entity,
                        local?,
                        Some(parent?),
                        &inputs.ancestors,
                        &mut inputs.visited,
                    )
                    .ok()
                    .map(|(_, committed)| committed)
                });
            let shift = if let Some(root) = position.translation_root
                && let Some(committed) = recomposed
                && committed.translation_root == Some(root)
            {
                position.root_has_exact_override = committed.root_has_exact_override;
                if !roots.contains(root) {
                    Vec3::ZERO.as_dvec3()
                } else if committed.root_has_exact_override {
                    delta.as_dvec3()
                } else {
                    delta.as_dvec3()
                        + rebased
                            .root_translation_rounding(root, event.delta)
                            .as_dvec3()
                }
            } else {
                let global_shift =
                    translate_point(entity, previous).as_dvec3() - previous.as_dvec3();
                if global_shift == Vec3::ZERO.as_dvec3() {
                    global_shift
                } else if let Some(committed) = recomposed {
                    let exact_shift = [
                        committed.translation[0] - position.translation[0],
                        committed.translation[1] - position.translation[1],
                        committed.translation[2] - position.translation[2],
                    ];
                    let margin = f64::from(previous.abs().max_element().max(1.0)) * 1.0e-5;
                    if (exact_shift[0] - global_shift.x).abs() <= margin
                        && (exact_shift[1] - global_shift.y).abs() <= margin
                        && (exact_shift[2] - global_shift.z).abs() <= margin
                    {
                        Vec3::ZERO.as_dvec3()
                            + Vec3::X.as_dvec3() * exact_shift[0]
                            + Vec3::Y.as_dvec3() * exact_shift[1]
                            + Vec3::Z.as_dvec3() * exact_shift[2]
                    } else {
                        global_shift
                    }
                } else {
                    global_shift
                }
            };
            for (axis, delta) in position.translation.iter_mut().zip(shift.to_array()) {
                *axis += delta;
            }
            (previous.as_dvec3(), position.rounded().as_dvec3())
        });
        move |position: Vec3| {
            authored.map_or_else(
                || translate_point(entity, position),
                |(previous, current)| (position.as_dvec3() - previous + current).as_vec3(),
            )
        }
    }
    pub(crate) fn contacts(
        &self,
        active: &mut nara_physics::ContactLifecycle<Vec3>,
        pending: &mut [(nara_physics::ContactPair<Vec3>, bool)],
    ) {
        let event = self.event;
        let rebased = self.rebased;
        let delta = -event.delta;
        let translate_point = |entity, point| rebased.translate_position(entity, point, delta);
        let translate_contact = |first, second, point| {
            let first = translate_point(first, point);
            let second = translate_point(second, point);
            if first == second {
                first
            } else {
                first * 0.5 + second * 0.5
            }
        };
        for pair in active.values_mut() {
            pair.point = translate_contact(pair.a, pair.b, pair.point);
        }
        for (pair, _) in pending {
            pair.point = translate_contact(pair.a, pair.b, pair.point);
        }
    }
}

#[test]
fn rebase_visits_every_body_in_stable_identity_order() {
    use nara_app::FixedBytes;
    use nara_app::{App, FixedTime};
    use nara_scene::EntityIdentity;
    use nara_scene::spatial::{
        FloatingOrigin3d, FloatingOriginSettings3d, SpatialPlugin, Transform, WorldOriginOffset3d,
    };
    use std::time::Duration;

    let run = |reverse: bool| {
        let step = Duration::from_millis(16);
        let mut app = App::new();
        app.add_plugins((SpatialPlugin, crate::Physics3dPlugin))
            .unwrap();
        app.insert_resource(FixedTime::new(step).unwrap()).unwrap();
        let world = app.world_mut().unwrap();
        let mut entities = Vec::new();
        for index in 0..24 {
            let id = if reverse { 24 - index } else { index + 1 };
            let uuid = format!("00000000-0000-0000-0000-{id:012}").parse().unwrap();
            let entity = world
                .spawn((
                    EntityIdentity(uuid),
                    crate::RigidBody3d::Dynamic,
                    crate::Collider3d::sphere(0.5),
                    Transform::from_xyz(128. + id as f32 * 2., 0., 0.),
                ))
                .id();
            entities.push(entity);
        }
        // The authored UUID suffix is the ordinal, independent of the allocator.
        if reverse {
            entities.reverse();
        }
        let descending = entities.windows(2).all(|pair| pair[0] > pair[1]);
        assert!(descending || entities.is_sorted());
        app.step_fixed(step).unwrap();
        let world = app.world_mut().unwrap();
        {
            let mut physics = world.resource_mut::<PhysicsWorld3d>();
            assert_eq!(physics.rebase_order(), entities);
            physics.rehash_bodies_for_test();
            assert_eq!(physics.rebase_order(), entities);
        }
        let mut settings = world.resource_mut::<FloatingOriginSettings3d>();
        settings.rebase_threshold = 64.;
        settings.grid_snap = 1.;
        world.spawn((FloatingOrigin3d, Transform::from_xyz(128., 0., 0.)));
        app.update_with_delta(step / 4).unwrap();
        let world = app.world();
        assert_eq!(world.resource::<WorldOriginOffset3d>().last_delta.x, 128.);
        let physics = world.resource::<PhysicsWorld3d>();
        assert_eq!(physics.body_pose(entities[0]).unwrap().translation.x, 2.);
        let ordinal = |entity| entities.iter().position(|&e| e == entity).map(|i| i as u64);
        let mut bytes = FixedBytes::new(&ordinal);
        physics.encode_solver_state(&entities, &mut bytes);
        (descending, bytes.try_finish().unwrap())
    };
    let (order, forward) = run(false);
    let (opposite, backward) = run(true);
    assert_ne!(order, opposite);
    assert_eq!(forward, backward);
}
