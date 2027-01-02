use super::*;

impl CharacterSweepCtx2d<'_> {
    pub(in crate::backend::baryx) fn target(
        self,
        world: &BaryxWorld2d,
        entity: Entity,
    ) -> Option<&BaryxBodyEntry> {
        let entry = self.filter.baryx_target(world, entity)?;
        (self.exclude_body != Some(entry.body_id)
            && self.only_body.is_none_or(|body| body == entry.body_id)
            && !(self.exclude_dynamic && entry.motion == RigidBodyMode::Dynamic))
            .then_some(entry)
    }

    pub(super) fn solid(self, world: &BaryxWorld2d, entity: Entity) -> bool {
        !world.is_one_way_entity(entity) && self.target(world, entity).is_some()
    }

    pub(super) fn solid_contacts(
        self,
        world: &BaryxWorld2d,
        pose: Transform2,
        margin: f32,
        contacts: &mut Vec<WorldShapeCastHit2d>,
        mut visit: impl FnMut(Entity, ShapeId, Vec2, f32),
    ) -> Result<(), PhysicsError2d> {
        for part in &self.shape.parts {
            let (base, _) = castable_shape_2d(part);
            contacts.clear();
            world
                .storage
                .world()
                .collide_shape(&base, pose, margin, self.qf, contacts)
                .map_err(|_| PhysicsError2d::InvalidDisplacement)?;
            for hit in contacts.iter() {
                if let Some(&entity) = world.state.body_entities.get(&hit.body)
                    && self.solid(world, entity)
                {
                    visit(
                        entity,
                        hit.shape,
                        from_bx_vec2(hit.contact_normal),
                        hit.separation,
                    );
                }
            }
            for (entity, sid, target, tf) in world.zero_mask_shapes(self.filter.query) {
                if !self.solid(world, entity) {
                    continue;
                }
                let manifold = collide_shapes_2d(&base, pose, &target, tf, margin);
                for point in manifold.points() {
                    visit(
                        entity,
                        sid,
                        -from_bx_vec2(manifold.normal),
                        point.separation,
                    );
                }
            }
        }
        Ok(())
    }
}
