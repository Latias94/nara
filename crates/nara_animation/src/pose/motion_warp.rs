use super::chain::{MAX_NODES, ResolvedChain, build_chain_skeleton};
use super::*;
use afterpose::{
    BoneId, CoordSystem, Radians, Transform as AfterTransform,
    warping::{
        OrientationWarpConfig, OrientationWarpInput, solve_orientation_warp, warp_root_transform,
    },
};

pub(super) struct ResolvedMotionWarp {
    pub(super) owner: Entity,
    chain: Option<ResolvedChain>,
    pub(super) forward_ws: Vec3,
    pub(super) velocity_ws: Vec3,
    pub(super) max_yaw_rad: f32,
    pub(super) orientation_alpha: f32,
    root_path: Vec<Entity>,
    pub(super) root_config: afterpose::warping::MotionWarpConfig,
    pub(super) current_time: f32,
}

impl ResolvedMotionWarp {
    pub(super) fn writes(&self) -> Vec<Entity> {
        let mut out = Vec::new();
        if !self.root_path.is_empty() {
            out.push(self.owner);
        }
        if let Some(chain) = &self.chain {
            out.extend(chain.indices.iter().map(|&i| chain.nodes[i]));
        }
        out
    }

    pub(super) fn prepare(
        world: &World,
        owner: Entity,
        warp: &MotionWarp3d,
    ) -> Result<(Self, usize, Vec<Entity>), PoseConstraintStatus> {
        use PoseConstraintStatus::*;
        if !warp.enabled || (!warp.warp_root && warp.orientation_alpha <= 0.0) {
            return Err(Disabled);
        }
        let chain = if warp.orientation_alpha > 0.0
            && let Some(pelvis) = warp.pelvis.resolve(world, owner)
        {
            if warp.spine.len() >= MAX_NODES {
                return Err(InvalidChain);
            }
            let mut joints = vec![pelvis];
            for j in &warp.spine {
                joints.push(j.resolve(world, owner).ok_or(MissingJoint)?);
            }
            Some(ResolvedChain::resolve(world, &joints, false)?)
        } else {
            None
        };
        if !warp.warp_root && chain.is_none() {
            return Err(Disabled);
        }
        let mut inputs = chain.as_ref().map(|c| c.path.clone()).unwrap_or_default();
        let mut depth = chain.as_ref().map_or(usize::MAX, ResolvedChain::depth);
        let mut root_path = Vec::new();
        if warp.warp_root {
            let previous = inputs.len();
            let join = chain::append_path(world, owner, &mut inputs)?;
            root_path.extend_from_slice(&inputs[previous..]);
            if let Some(i) = join {
                root_path.extend_from_slice(&inputs[i..previous]);
            }
            depth = depth.min(root_path.len());
        }
        Ok((
            Self {
                owner,
                chain,
                forward_ws: warp.forward_ws,
                velocity_ws: warp.velocity_ws,
                max_yaw_rad: warp.max_yaw_rad,
                orientation_alpha: warp.orientation_alpha,
                root_path,
                root_config: warp.to_afterpose_root_config(),
                current_time: warp.current_time,
            },
            depth,
            inputs,
        ))
    }
}

pub(super) fn solve(
    world: &mut World,
    state: &mut PoseState,
    warp: &ResolvedMotionWarp,
) -> Result<(), BevyError> {
    // 1. Traversal root warp (operates in world space, pulls back through parent inverse,
    //    and records both base translation & rotation in PoseState so paused / URO /
    //    post-window frames never double-accumulate).
    if !warp.root_path.is_empty()
        && let Some((local, _)) = joint(world, warp.owner)
    {
        // Sampling the identity yields the additive world correction alone. Never
        // round-trip the authored local through an absolute f32 world transform.
        let parent = socket::affine_in_path(world, &warp.root_path[1..]);
        let authored_ws = AfterTransform::from_translation(Vec3::ZERO);
        if parent.is_finite()
            && parent.matrix3.determinant() != 0.0
            && let Some(warped_ws) = warp_root_transform(
                CoordSystem::RH_Y_UP,
                &warp.root_config,
                warp.current_time,
                authored_ws,
            )
        {
            // Match the solver's smoothstep, retaining the world correction in f64
            // through the inverse parent transform and local addition.
            let config = &warp.root_config;
            let window = config.window;
            let t = ((f64::from(warp.current_time) - f64::from(window.start))
                / (f64::from(window.end) - f64::from(window.start)))
            .clamp(0.0, 1.0);
            let phase = t * t * (3.0 - 2.0 * t);
            let goal = config.target.position_ws.as_dvec3();
            let end = config.authored_end.translation.as_dvec3();
            let sample = local.translation.as_dvec3();
            let warped_local_t = if phase == 1.0 && parent.transform_point3(sample) == end {
                parent.inverse().transform_point3(goal)
            } else {
                sample + parent.inverse().transform_vector3((goal - end) * phase)
            }
            .as_vec3();
            let parent_rot =
                socket::extract_rotation(parent.as_affine3a()).unwrap_or(Quat::IDENTITY);
            let warped_local_r = if warped_ws.rotation == Quat::IDENTITY {
                local.rotation
            } else {
                (parent_rot.conjugate() * warped_ws.rotation * parent_rot * local.orientation())
                    .normalize()
            };
            if warped_local_t.is_finite() && warped_local_r.is_finite() {
                let mut changed = false;
                if let Some(mut tf) = world.get_mut::<Transform>(warp.owner) {
                    if tf.translation != warped_local_t {
                        state.remember_translation(warp.owner, local.translation, warped_local_t);
                        tf.translation = warped_local_t;
                        changed = true;
                    }
                    if tf.rotation != warped_local_r {
                        state.remember_rotation(warp.owner, local.rotation, warped_local_r);
                        tf.rotation = warped_local_r;
                        changed = true;
                    }
                }
                if changed {
                    propagate_pose(world, state, warp.owner)?;
                }
            }
        }
    }

    // 2. Orientation warp (turns pelvis toward travel velocity, counter-rotates spine).
    if let Some(chain) = &warp.chain {
        let chain_entities = &chain.nodes;
        let pelvis = chain_entities[0];
        let spine_indices = &chain.indices[1..];
        let Some(parent) = parent_affine(world, pelvis) else {
            return Ok(());
        };
        let Some((skeleton, mut pose, ids)) = build_chain_skeleton(world, chain_entities) else {
            return Ok(());
        };
        pose.set_root(parent);
        pose.refresh_all(&skeleton);

        let spine_bones: Vec<BoneId> = spine_indices.iter().map(|&i| ids[i]).collect();
        let base_rots: Vec<Quat> = ids.iter().map(|&b| pose.local(b).rotation).collect();
        let cfg = OrientationWarpConfig {
            pelvis: ids[0],
            spine: &spine_bones,
            max_yaw: Radians::from_radians(warp.max_yaw_rad),
        };
        let input = OrientationWarpInput {
            forward_ws: warp.forward_ws,
            velocity_ws: warp.velocity_ws,
            alpha: warp.orientation_alpha,
        };
        let applied = solve_orientation_warp(&skeleton, &mut pose, &cfg, &input);
        if applied.get().abs() > 0.0 {
            let mut changed = false;
            for idx in std::iter::once(0).chain(spine_indices.iter().copied()) {
                let entity = chain_entities[idx];
                let base = base_rots[idx];
                let rot = pose.local(ids[idx]).rotation.normalize();
                if rot.is_finite() {
                    state.remember_rotation(entity, base, rot);
                    if base != rot {
                        set_rotation(world, entity, rot);
                        changed = true;
                    }
                }
            }
            if changed {
                propagate_pose(world, state, pelvis)?;
            }
        }
    }
    Ok(())
}
