use super::chain::{CachedChainPose, MAX_NODES, ResolvedChain};
use super::*;
use afterpose::{
    BoneId, CoordSystem, Radians, Transform as AfterTransform,
    warping::{
        OrientationWarpConfig, OrientationWarpInput, solve_orientation_warp, warp_root_transform,
    },
};

#[derive(Default)]
struct OrientationWarpCache {
    chain_pose: Option<Box<CachedChainPose>>,
    spine_bones: Vec<BoneId>,
    base_rots: Vec<Quat>,
}

pub(super) struct ResolvedMotionWarp {
    pub(super) owner: Entity,
    chain: Option<ResolvedChain>,
    root_path: Vec<Entity>,
    cache: Option<Box<OrientationWarpCache>>,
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
                root_path,
                cache: None,
            },
            depth,
            inputs,
        ))
    }
}

pub(super) fn solve(
    world: &mut World,
    state: &mut PoseState,
    warp: &mut ResolvedMotionWarp,
) -> Result<(), BevyError> {
    let (root_config, current_time, forward_ws, velocity_ws, max_yaw_rad, orientation_alpha) = {
        let Some(live) = world.get::<MotionWarp3d>(warp.owner) else {
            return Ok(());
        };
        (
            live.to_afterpose_root_config(),
            live.current_time,
            live.forward_ws,
            live.velocity_ws,
            live.max_yaw_rad,
            live.orientation_alpha,
        )
    };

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
                &root_config,
                current_time,
                authored_ws,
            )
        {
            // Match the solver's smoothstep, retaining the world correction in f64
            // through the inverse parent transform and local addition.
            let config = &root_config;
            let window = config.window;
            let t = ((f64::from(current_time) - f64::from(window.start))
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
        let Some(parent) = parent_affine_in_slice(world, chain.parents()) else {
            return Ok(());
        };
        let cache = warp
            .cache
            .get_or_insert_with(|| Box::new(OrientationWarpCache::default()));
        let was_built = cache.chain_pose.is_some();
        let Some(cached) =
            CachedChainPose::sync_from_world(&mut cache.chain_pose, world, chain_entities, parent)
        else {
            return Ok(());
        };
        let skeleton = &cached.skeleton;
        let pose = &mut cached.pose;
        let ids = &cached.ids;
        pose.refresh_all(skeleton);

        if !was_built || cache.spine_bones.len() != spine_indices.len() {
            cache.spine_bones.clear();
            cache
                .spine_bones
                .extend(spine_indices.iter().map(|&i| ids[i]));
        }
        cache.base_rots.clear();
        cache
            .base_rots
            .extend(ids.iter().map(|&b| pose.local(b).rotation));
        let cfg = OrientationWarpConfig {
            pelvis: ids[0],
            spine: &cache.spine_bones,
            max_yaw: Radians::from_radians(max_yaw_rad),
        };
        let input = OrientationWarpInput {
            forward_ws,
            velocity_ws,
            alpha: orientation_alpha,
        };
        let applied = solve_orientation_warp(skeleton, pose, &cfg, &input);
        if applied.get().abs() > 0.0 {
            let mut changed = false;
            for idx in std::iter::once(0).chain(spine_indices.iter().copied()) {
                let entity = chain_entities[idx];
                let base = cache.base_rots[idx];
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
