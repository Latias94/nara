use super::*;

impl BaryxWorld3d {
    pub(in crate::backend::baryx) fn publish_events(
        &mut self,
        dt: f32,
        messages: &mut PhysicsMessages3d<'_>,
    ) {
        let mut scratch = std::mem::take(&mut self.scratch.contacts);
        self.collect_manifold_telemetry(&mut scratch);
        let world = self.storage.world();
        self.state
            .process_native_contact_events(world, &mut scratch);
        self.state
            .reconcile_kinematic_solid_contacts(&self.scratch.kin_contacts, &mut scratch);
        self.state.process_native_sensor_events(world);
        self.emit_ordered_contact_and_force_events(dt, messages, &mut scratch);
        self.scratch.contacts = scratch;
    }

    fn emit_ordered_contact_and_force_events(
        &mut self,
        dt: f32,
        messages: &mut PhysicsMessages3d<'_>,
        scratch: &mut ContactScratch,
    ) {
        let mut transitions = std::mem::take(&mut self.state.pending_rebase_contacts);
        let ordered_transitions =
            nara_physics::drain_contact_transitions(&mut transitions, |entity| {
                self.entity_order(entity)
            });
        messages.write_contacts(ordered_transitions);

        self.state.pending_rebase_contacts = transitions;
        if dt > 0. {
            let force_pairs = &mut scratch.active_forces;
            force_pairs.clear();
            force_pairs.extend(scratch.telemetry.drain().map(|((a, b), mut sample)| {
                if self.entity_order(a) > self.entity_order(b) {
                    sample.best_normal = -sample.best_normal;
                    sample.vec_n = -sample.vec_n;
                    ((b, a), sample)
                } else {
                    ((a, b), sample)
                }
            }));
            force_pairs.sort_by_key(|&((a, b), _)| (self.entity_order(a), self.entity_order(b)));
            for ((a, b), t) in force_pairs.drain(..) {
                let (total_n, max_n, total_impulse_vec) = (t.total_n, t.max_n, t.vec_n);
                if max_n > 0.0 {
                    messages.impacts.write(ImpactEvent3d {
                        a,
                        b,
                        point: t.best_point,
                        normal: t.best_normal,
                        total_normal_impulse: total_n,
                        max_normal_impulse: max_n,
                        total_tangent_impulse: t.total_t,
                        // Baryx 3D retains grouped final-substep friction only; do not report
                        // it as per-substep accumulated scalar tangent impulse.
                        tangent_impulse_is_accumulated: false,
                    });
                }
                if total_n > 0.0 {
                    messages.forces.write(ContactForceEvent3d {
                        a,
                        b,
                        total_force: total_impulse_vec / dt,
                        total_force_magnitude: total_n / dt,
                        max_force_direction: t.best_normal,
                        max_force_magnitude: max_n / dt,
                    });
                }
            }
        }
    }
}
