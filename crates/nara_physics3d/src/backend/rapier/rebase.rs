use super::*;

impl RapierWorld3d {
    pub(crate) fn rebase_order(&self) -> Vec<Entity> {
        let mut entities: Vec<_> = self.bodies.keys().copied().collect();
        entities.sort_unstable_by_key(|&entity| (self.entity_order(entity), entity));
        entities
    }

    pub(crate) fn rebase_physics(
        &mut self,
        event: &WorldOriginRebaseEvent,
        rebased: &WorldOriginRebasePoses3d,
        roots: &mut SpatialRoots,
        inputs: &mut RebaseInputs,
        events: &mut RapierEvents,
    ) {
        let shift = crate::simulation::OriginShift { event, rebased };
        for entity in self.rebase_order() {
            let Some(entry) = self.bodies.get_mut(&entity) else {
                continue;
            };
            let body = &mut self.native.bodies[entry.handle];
            let translate_point = shift.body(
                entity,
                roots,
                inputs,
                &mut entry.pose,
                self.posture_residuals.get_mut(&entity),
                entry.parented_position.as_mut(),
            );
            let translate = |p| native_vector(translate_point(scene_vector(p)));
            let mut pose = *body.position();
            let mut next = *body.next_position();
            pose.translation = translate(pose.translation);
            next.translation = translate(next.translation);
            if pose != *body.position() || next != *body.next_position() {
                body.set_position(pose, false);
                if body.is_kinematic() && next != pose {
                    let activation = *body.activation();
                    body.set_next_kinematic_position(next);
                    *body.activation_mut() = activation;
                }
            }
        }
        shift.contacts(&mut self.active_contacts, &mut self.pending_rebase_contacts);
        for (handle, collider) in self.native.colliders.iter_mut() {
            if collider.parent().is_none() {
                let mut pose = *collider.position();
                let Some(&entity) = self.collider_entities.get(&handle) else {
                    continue;
                };
                pose.translation = native_vector(rebased.translate_position(
                    entity,
                    scene_vector(pose.translation),
                    -event.delta,
                ));
                collider.set_position(pose);
            }
        }
        refresh_rebased_contacts(&mut self.native, events.handler());
        events.queue_rebase_contacts(self);
    }
}

fn refresh_rebased_contacts(native: &mut PhysicsWorld, events: &dyn EventHandler) {
    if native.impulse_joints.is_empty() {
        native.detect_collisions(&(), events);
        return;
    }
    let flags: Vec<_> = native
        .colliders
        .iter_mut()
        .map(|(id, collider)| {
            let flags = collider.active_hooks();
            collider.set_active_hooks(flags | ActiveHooks::FILTER_CONTACT_PAIRS);
            (id, flags)
        })
        .collect();
    native.collision_pipeline.step(
        native.integration_parameters.prediction_distance(),
        &mut native.islands,
        &mut native.broad_phase,
        &mut native.narrow_phase,
        &mut native.bodies,
        &mut native.colliders,
        &JointContactFilter(&native.impulse_joints),
        events,
    );
    for (id, flags) in flags {
        native.colliders[id].set_active_hooks(flags);
    }
    let joint = native.impulse_joints.iter().next().map(|(id, _)| id);
    if let Some(joint) = joint {
        native.impulse_joints.get_mut(joint, false);
    }
}

struct JointContactFilter<'a>(&'a ImpulseJointSet);

impl PhysicsHooks for JointContactFilter<'_> {
    fn filter_contact_pair(&self, pair: &PairFilterContext<'_>) -> Option<SolverFlags> {
        let blocked = pair
            .rigid_body1
            .zip(pair.rigid_body2)
            .is_some_and(|(a, b)| {
                self.0
                    .joints_between(a, b)
                    .any(|(_, joint)| !joint.data.contacts_enabled)
            });
        (!blocked).then(SolverFlags::default)
    }
}
