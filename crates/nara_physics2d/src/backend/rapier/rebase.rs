use super::*;

impl RapierWorld2d {
    pub(crate) fn rebase_order(&self) -> Vec<Entity> {
        let mut entities: Vec<_> = self.bodies.keys().copied().collect();
        entities.sort_unstable_by_key(|&entity| (self.body_order_key(entity), entity));
        entities
    }

    pub(crate) fn rebase_physics(
        &mut self,
        context: &RebaseContext,
        roots: &mut SpatialRoots,
        inputs: &mut RebaseInputs,
        events: &mut RapierEvents,
        contacts: &mut Messages<ContactEvent2d>,
        impacts: &mut Messages<ImpactEvent2d>,
    ) {
        self.one_way
            .sweep_pairs
            .retain(|&entity, _| inputs.entities.contains_spawned(entity));
        for entity in self.rebase_order() {
            let Some(entry) = self.bodies.get_mut(&entity) else {
                continue;
            };
            context.translate_body_entry(
                entity,
                entry,
                roots,
                inputs,
                self.posture_residuals.get_mut(&entity),
            );
            let body = &mut self.native.bodies[entry.handle];
            let mut current = *body.position();
            let mut next = *body.next_position();
            current.translation =
                native_vector(context.translate(entity, scene_vector(current.translation)));
            next.translation =
                native_vector(context.translate(entity, scene_vector(next.translation)));
            if current != *body.position() || next != *body.next_position() {
                body.set_position(current, false);
                if body.is_kinematic() && next != current {
                    let activation = *body.activation();
                    body.set_next_kinematic_position(next);
                    *body.activation_mut() = activation;
                }
            }
        }
        for pair in self.active_contacts.values_mut() {
            pair.point = context.translate_contact(pair.a, pair.b, pair.point);
        }
        for (pair, _) in &mut self.pending_rebase_contacts {
            pair.point = context.translate_contact(pair.a, pair.b, pair.point);
        }
        context.translate_outputs(inputs, contacts, impacts);
        self.one_way
            .translate_origin(&self.native.colliders, context.poses, -context.event.delta);
        refresh_collisions(&mut self.native, &self.one_way, &inputs.passes, events);
        events.queue_rebase_contacts(self);
    }
}
fn refresh_collisions(
    native: &mut PhysicsWorld,
    one_way: &OneWayState,
    passes: &Query<&OneWayPassThrough2d>,
    events: &RapierEvents,
) {
    let scratch = one_way.clone();
    let hooks = OneWayPhysicsHooks {
        state: &scratch,
        passes: &|entity| passes.get(entity).ok(),
        dt: native.integration_parameters.dt,
    };
    if native.impulse_joints.is_empty() {
        native.detect_collisions(&hooks, events.handler());
        return;
    }
    let flags: Vec<_> = native
        .colliders
        .iter_mut()
        .map(|(handle, collider)| {
            let flags = collider.active_hooks();
            collider.set_active_hooks(flags | ActiveHooks::FILTER_CONTACT_PAIRS);
            (handle, flags)
        })
        .collect();
    native.collision_pipeline.step(
        native.integration_parameters.prediction_distance(),
        &mut native.islands,
        &mut native.broad_phase,
        &mut native.narrow_phase,
        &mut native.bodies,
        &mut native.colliders,
        &RebaseContactFilter {
            joints: &native.impulse_joints,
            hooks,
        },
        events.handler(),
    );
    for (handle, flags) in flags {
        native.colliders[handle].set_active_hooks(flags);
    }
    let joint = native.impulse_joints.iter().next().map(|(id, _)| id);
    if let Some(joint) = joint {
        native.impulse_joints.get_mut(joint, false);
    }
}

struct RebaseContactFilter<'a> {
    joints: &'a ImpulseJointSet,
    hooks: OneWayPhysicsHooks<'a>,
}

impl PhysicsHooks for RebaseContactFilter<'_> {
    fn filter_contact_pair(&self, pair: &PairFilterContext<'_>) -> Option<SolverFlags> {
        let blocked = pair
            .rigid_body1
            .zip(pair.rigid_body2)
            .is_some_and(|(a, b)| {
                self.joints
                    .joints_between(a, b)
                    .any(|(_, joint)| !joint.data.contacts_enabled())
            });
        if blocked {
            None
        } else {
            self.hooks.filter_contact_pair(pair)
        }
    }

    fn modify_solver_contacts(&self, context: &mut ContactModificationContext<'_>) {
        self.hooks.modify_solver_contacts(context);
    }
}
