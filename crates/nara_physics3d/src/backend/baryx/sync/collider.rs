use super::*;

impl BaryxWorld3d {
    // A static thin box may be mounted as a mesh. Rebuild it when switching
    // to a dynamic body even if no collider component changed.
    pub(super) fn collider_replacement(
        &self,
        input: &BodyInputItem<'_, '_>,
        target: BodyTarget,
        prior_collider: Option<&BaryxBodyCollider>,
    ) -> Result<Option<ColliderReplacement3d>, BodySyncError> {
        let entity = input.entity;
        let BodyTarget {
            body_type, pose_tf, ..
        } = target;
        let force_dynamic_rebuild = body_type == BodyType::Dynamic
            && self
                .state
                .bodies
                .get(&entity)
                .is_some_and(|e| e.motion != RigidBodyMode::Dynamic)
            && prior_collider.is_some_and(|c| {
                c.shapes.iter().any(|&id| {
                    self.storage
                        .world()
                        .shape(id)
                        .is_some_and(|d| d.shape.is_concave())
                })
            });
        let replacement = if let Some(spec) = input.collider.as_ref() {
            let unchanged = !self.state.reconcile_ecs
                && !self.state.errors.contains_key(&entity)
                && !spec.is_changed()
                && !force_dynamic_rebuild;
            if !force_dynamic_rebuild
                && prior_collider.is_some_and(|c| {
                    c.mesh_residual.is_none()
                        && matches!(&c.spec, ColliderSpec::Primitive(prev) if unchanged || prev == &**spec)
                })
            {
                None
            } else {
                let bx = if body_type == BodyType::Dynamic {
                    BaryxShape3d::from_collider(spec)?
                } else {
                    BaryxShape3d::from_collider_for_static(spec)?
                };
                Some(ColliderReplacement3d {
                    spec: ColliderSpec::Primitive((**spec).clone()),
                    parts: vec![(bx.local_offset, bx.shape)],
                    base_offset: Transform3::IDENTITY,
                    mesh_residual: None,
                    mesh_source: None,
                })
            }
        } else if let Some(spec) = input.compound.as_ref() {
            let unchanged = !self.state.reconcile_ecs
                && !self.state.errors.contains_key(&entity)
                && !spec.is_changed()
                && !force_dynamic_rebuild;
            if !force_dynamic_rebuild
                && prior_collider.is_some_and(
                    |c| matches!(&c.spec, ColliderSpec::Compound(prev) if unchanged || prev == &**spec),
                )
            {
                None
            } else {
                let bx = spec.inner.baryx_compound(spec.parts())?;
                Some(ColliderReplacement3d {
                    spec: ColliderSpec::Compound((**spec).clone()),
                    parts: bx.parts.clone(),
                    base_offset: Transform3::IDENTITY,
                    mesh_residual: None,
                    mesh_source: None,
                })
            }
        } else if let Some(mesh) = input.mesh_collider.as_ref() {
            let pose_rotation = from_bx_quat(pose_tf.q);
            let residual = Mat3::from_quat(pose_rotation.conjugate())
                * Mat3::from(input.global.affine().matrix3);
            let unchanged = !self.state.errors.contains_key(&entity)
                && prior_collider.is_some_and(|c| {
                    c.mesh_residual
                        .is_some_and(|prev| prev.abs_diff_eq(residual, 1.0e-6))
                        && c.mesh_source.as_ref().is_some_and(|prev| {
                            prev.mode == mesh.mode && Arc::ptr_eq(&prev.mesh, &mesh.mesh)
                        })
                });
            if unchanged {
                None
            } else {
                let (spec, base_pose) = collider_from_mesh_pose(mesh, residual)?;
                let base_offset = to_bx_tf3(base_pose)?;
                let bx = if mesh.mode == MeshColliderMode::Bounds {
                    BaryxShape3d::from_mesh_bounds_collider(&spec)?
                } else {
                    BaryxShape3d::from_collider(&spec)?
                };
                Some(ColliderReplacement3d {
                    spec: ColliderSpec::Primitive(spec),
                    parts: vec![(bx.local_offset, bx.shape)],
                    base_offset,
                    mesh_residual: Some(residual),
                    mesh_source: Some((**mesh).clone()),
                })
            }
        } else {
            None
        };

        Ok(replacement)
    }
}
