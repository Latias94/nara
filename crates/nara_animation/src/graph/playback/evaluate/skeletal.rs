use super::*;

impl Evaluation<'_, '_> {
    pub(super) fn resolve_skeletal_mask(
        &mut self,
        mask: &BoneMask,
        joint_count: usize,
    ) -> Result<f32, EvalError> {
        self.scratch.skeletal_mask_weights.clear();
        self.scratch.skeletal_mask_weights.resize(joint_count, 0.0);
        let scalar_weight = mask.weight(None).clamp(0.0, 1.0);
        if mask.joints.is_empty() {
            return Ok(scalar_weight);
        }
        if self.scratch.skeletal_mask_entity != Some(self.entity) {
            let buf = self.world.get::<crate::SkinPoseBuffer3d>(self.entity);
            let skin = self.world.get::<crate::MeshSkin3d>(self.entity);
            let scene_entities = buf.and_then(crate::SkinPoseBuffer3d::scene_entities);
            if skin.is_none() && scene_entities.is_none() {
                return Err(AnimationGraphError::SkeletalSample(
                    "skeletal layer BoneMask requires MeshSkin3d or SkinPoseBuffer3d scene bindings on the player entity".into(),
                )
                .into());
            }
            let layout = buf
                .map(crate::SkinPoseBuffer3d::layout)
                .or_else(|| skin.and_then(crate::MeshSkin3d::compiled_layout));
            let joints = skin.map_or(&[][..], crate::MeshSkin3d::joints);
            self.scratch.skeletal_mask_lookup.clear();
            if let Some(entities) = scene_entities {
                for (dfs_idx, slot) in entities.iter().enumerate() {
                    if let Some(entity) = *slot {
                        self.scratch
                            .skeletal_mask_lookup
                            .entry(entity)
                            .or_insert(dfs_idx);
                    }
                }
            }
            for (palette_idx, &entity) in joints.iter().enumerate() {
                let dfs_idx = layout
                    .and_then(|l| l.palette_bones().get(palette_idx).map(|b| b.index()))
                    .unwrap_or(palette_idx);
                self.scratch
                    .skeletal_mask_lookup
                    .entry(entity)
                    .or_insert(dfs_idx);
            }
            self.scratch.skeletal_mask_entity = Some(self.entity);
        }
        for (&authored_uuid, &raw_weight) in &mask.joints {
            let Ok((_, target_entity)) = scene_target(self.world, self.entity, authored_uuid)
            else {
                continue;
            };
            if let Some(&dfs_idx) = self.scratch.skeletal_mask_lookup.get(&target_entity)
                && let Some(slot_w) = self.scratch.skeletal_mask_weights.get_mut(dfs_idx)
            {
                *slot_w = slot_w.max(raw_weight.clamp(0.0, 1.0));
            }
        }
        Ok(scalar_weight)
    }

    pub(super) fn sample_skeletal_clip(
        &mut self,
        clip: &crate::SkeletalClipAsset,
        sample: ClipSample,
    ) -> Result<Pose, EvalError> {
        let ClipSample {
            mode,
            phase,
            mirror,
            traversal,
        } = sample;
        let ClipTraversal { before, after, .. } = traversal;
        let mut pose = self.scratch.poses.take();
        // Parse the validated PCLIP view once for root motion, pose, time-zero ref, and scalars.
        let view = clip.view();

        // Root motion ALWAYS advances deterministically, even on URO skipped ticks.
        let mut planar_residual: Option<(nara_core::Vec3, nara_core::Quat)> = None;
        if let Some(root) = self.root
            && clip.has_root_motion()
        {
            let authored_root = self
                .world
                .get::<crate::graph::RootMotion3d>(self.entity)
                .and_then(crate::graph::RootMotion3d::root);
            let mask_weights =
                self.scratch.masks.iter().map(|&mask_slot| {
                    f64::from(bone_mask(self.data, mask_slot).weight(authored_root))
                });
            let (delta, residual) = root
                .sample_skeletal(clip, &view, mode, before, after, mirror)
                .ok_or(AnimationGraphError::NonFiniteSample)?;
            planar_residual = residual;
            pose.motion = Some(self.scratch.motions.sample(delta, mask_weights));
        }

        if !self.skip_pose_eval {
            let joint_count = clip.joint_count();
            let buffer = self.world.get::<crate::SkinPoseBuffer3d>(self.entity);
            let skin = self.world.get::<crate::MeshSkin3d>(self.entity);
            let layout = buffer
                .map(crate::SkinPoseBuffer3d::layout)
                .or_else(|| skin.and_then(crate::MeshSkin3d::compiled_layout));
            let (rest_locals, rest_pose, binding) = if let Some(layout) = layout {
                let expected = layout.bone_count();
                let binding = if joint_count == 0 {
                    prepose::ClipBindingRef::Identity { joint_count: 0 }
                } else {
                    layout.resolve_clip_binding(joint_count).ok_or_else(|| {
                            AnimationGraphError::SkeletalSample(format!(
                                "skeletal clip joint count {joint_count} does not match compiled DFS layout {expected}"
                            ))
                        })?
                };
                let scene = layout.scene_skeleton();
                (scene.graph_rest.clone(), scene.rest_local_pose(), binding)
            } else {
                if let Some(skin) = skin {
                    let expected = skin.joints().len();
                    if joint_count > 0 && joint_count != expected {
                        return Err(AnimationGraphError::SkeletalSample(format!(
                            "skeletal clip joint count {joint_count} does not match MeshSkin3d joint count {expected}"
                        ))
                        .into());
                    }
                }
                let cache = &mut self.scratch.identity_rest;
                if cache
                    .as_ref()
                    .is_some_and(|(rest, _)| rest.len() != joint_count)
                {
                    *cache = None;
                }
                let (rest, pose) = cache.get_or_insert_with(|| {
                    (
                        vec![afterpose::Transform::IDENTITY; joint_count].into(),
                        prepose::LocalPose::identity(joint_count, true),
                    )
                });
                (
                    rest.clone(),
                    &*pose,
                    prepose::ClipBindingRef::Identity { joint_count },
                )
            };
            let mut output = self.scratch.poses.take_skeletal(rest_locals);
            let additive = clip.header().additive_mode != prepose::AdditiveMode::None;
            let error =
                |e: prepose::SampleError| AnimationGraphError::SkeletalSample(e.to_string());
            let time = if joint_count > 0 || clip.scalar_count() > 0 {
                clip.phase_time(phase).map_err(error)?
            } else {
                prepose::SampleTime::ZERO
            };
            for (reference, locals, scalars) in [
                (false, &mut output.locals, &mut output.scalars),
                (true, &mut output.ref_locals, &mut output.ref_scalars),
            ] {
                locals.clear();
                scalars.clear();
                if reference && self.additive_depth == 0 {
                    continue;
                }
                scalars.resize(clip.scalar_count(), 0.);
                if reference && additive {
                    locals.resize(output.rest_locals.len(), afterpose::Transform::IDENTITY);
                    continue;
                }
                locals.extend_from_slice(&output.rest_locals);
                let time = if reference {
                    prepose::SampleTime::ZERO
                } else {
                    time
                };
                if joint_count > 0 {
                    crate::SkeletalClipAsset::sample_view_into_afterpose(
                        &view,
                        time,
                        binding,
                        Some(rest_pose.as_ref()),
                        locals,
                    )
                    .map_err(error)?;
                }
                if !scalars.is_empty() {
                    view.sample_scalars(time, scalars).map_err(error)?;
                }
                if mirror {
                    for tr in locals {
                        tr.translation.x = -tr.translation.x;
                        tr.rotation =
                            crate::graph::root_motion::mirror_rotation(tr.rotation).normalize();
                    }
                }
            }
            let locals = &mut output.locals;
            if let (Some((vertical_delta, tilt_delta)), Some(root)) = (planar_residual, self.root) {
                let target = root.root();
                let mut candidates = (0..locals.len())
                    .filter(|&i| crate::skin3d::bone_entity(buffer, skin, i) == Some(target));
                let index = if let Some(index) = candidates.next() {
                    candidates.next().is_none().then_some(index)
                } else if target == self.entity
                    && self
                        .world
                        .get::<crate::graph::RootMotion3d>(self.entity)
                        .is_some_and(|m| m.root().is_none())
                {
                    // A model host lives outside its DFS scene node table.
                    let mut roots = (0..locals.len())
                        .filter(|&i| layout.map_or(i == 0, |l| l.parents_u16()[i] == u16::MAX));
                    roots.next().filter(|_| roots.next().is_none())
                } else {
                    None
                }
                .ok_or(AnimationGraphError::InvalidRootMotionBasis)?;
                let root_local = &mut locals[index];
                root_local.translation += vertical_delta;
                root_local.rotation = (root_local.rotation * tilt_delta).normalize();
            }
            pose.skeletal = Some(output);
        }
        Ok(pose)
    }
}
