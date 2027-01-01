use super::*;

impl BaryxWorld3d {
    pub(in crate::backend::baryx) fn flush_contact_retirements(&mut self) {
        let retiring = &mut self.scratch.contacts.retiring;
        self.state.active_contacts.retire_entities(
            retiring,
            &mut self.state.active_shape_pairs,
            &mut self.state.pending_rebase_contacts,
        );
        retiring.clear();
        let edits = &mut self.scratch.contacts.old_motion;
        self.state.active_contacts.retire_changed_sources(
            edits,
            |entity| {
                let body = self.state.bodies.get(&entity)?;
                Some((body.motion, body.collider.as_ref()?.sensor))
            },
            &mut self.state.active_shape_pairs,
            &mut self.state.pending_rebase_contacts,
        );
        edits.clear();
    }
}
