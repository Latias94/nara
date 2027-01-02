use super::*;

#[derive(Default)]
pub(super) struct UpdatePlan {
    diff: ModelReimportDiff,
    patch: bool,
    pub(super) sockets: Vec<(Entity, EntityUuid)>,
}

pub(super) fn plan_update(
    world: &World,
    root: Entity,
    model: &PreparedModel,
    request: &ModelScene3d,
    assets: &AssetSnapshot,
) -> Result<UpdatePlan, ModelSceneError> {
    let Some(live) = world.get::<OwnedModelHierarchy>(root) else {
        return Ok(UpdatePlan::default());
    };
    let diff = live.diff(world, model, assets);
    let same = live.request.model == request.model;
    if same
        && let Some(conflict) = diff.conflicts.iter().find(|c| {
            matches!(c, ReimportConflict::PrimitiveOrder { .. })
                || !diff.topology_changes.is_empty()
        })
    {
        return Err(ModelSceneError::ReimportConflict(conflict.clone()));
    }
    let a = &live.request.overrides;
    let b = &request.overrides;
    let patch = same
        && diff.topology_changes.is_empty()
        && a.enable_cameras == b.enable_cameras
        && a.enable_shadows == b.enable_shadows
        && a.collider == b.collider
        && a.animation_root == b.animation_root
        && world
            .get::<ModelInstance3d>(root)
            .is_some_and(|i| i.nodes() == live.nodes);
    let sockets = if patch {
        Vec::new()
    } else {
        live.sockets(world, &model.source)?
    };
    Ok(UpdatePlan {
        diff,
        patch,
        sockets,
    })
}

fn sync_owned_pose_buffer(
    world: &mut World,
    animation_root: Option<Entity>,
    nodes: &[Entity],
    prev_owned: Option<(Entity, Arc<nara_animation::CompiledSkinLayout>)>,
    next_layout: Option<Arc<nara_animation::CompiledSkinLayout>>,
) -> Option<(Entity, Arc<nara_animation::CompiledSkinLayout>)> {
    let prev_owned = prev_owned.filter(|(entity, prev_layout)| {
        world
            .get::<nara_animation::SkinPoseBuffer3d>(*entity)
            .is_some_and(|buf| Arc::ptr_eq(buf.layout_arc(), prev_layout))
    });
    match next_layout {
        Some(layout) => {
            let target = animation_root?;
            if let Some((prev_entity, prev_layout)) = prev_owned {
                if prev_entity == target {
                    // Topology is unchanged during patch; keep the live pose buffer intact.
                    return Some((prev_entity, prev_layout));
                }
                world
                    .entity_mut(prev_entity)
                    .remove::<nara_animation::SkinPoseBuffer3d>();
            }
            if world
                .get::<nara_animation::SkinPoseBuffer3d>(target)
                .is_none()
            {
                let buffer = nara_animation::SkinPoseBuffer3d::from_layout(Arc::clone(&layout))
                    .with_scene_entities(nodes);
                world.entity_mut(target).insert(buffer);
                Some((target, layout))
            } else {
                None
            }
        }
        None => {
            if let Some((prev_entity, _)) = prev_owned {
                world
                    .entity_mut(prev_entity)
                    .remove::<nara_animation::SkinPoseBuffer3d>();
            }
            None
        }
    }
}

// Retain the exact snapshot on failure to prevent repeated spawn/rollback cycles.
pub(super) fn publish_deferred(
    world: &mut World,
    root: Entity,
    model: PreparedModel,
    plan: UpdatePlan,
    mut attempt: Attempt,
) {
    if let Err(error) = publish(world, root, model, plan, attempt.clone())
        && let Ok(mut entity) = world.get_entity_mut(root)
    {
        attempt.failure = Some(FailureStage::Publish);
        entity
            .insert((attempt, ModelSceneFailure(error)))
            .remove::<WaitingForProducts>();
    }
}

pub(super) fn publish(
    world: &mut World,
    root: Entity,
    model: PreparedModel,
    plan: UpdatePlan,
    attempt: Attempt,
) -> Result<(), ModelSceneError> {
    let source = Arc::clone(&model.source);
    let explicit_springs = model.explicit_springs;
    let request = attempt.request.clone();
    let assets = Arc::clone(&attempt.assets);
    if plan.patch {
        let next_pose_layout = model.patch(world, root);
        let animation_root = world
            .get::<ModelInstance3d>(root)
            .map(ModelInstance3d::animation_root);
        let (nodes, prev_owned) = {
            let live = world
                .get::<OwnedModelHierarchy>(root)
                .ok_or(ModelSceneError::MissingRoot(root))?;
            (live.nodes.clone(), live.owned_pose_buffer.clone())
        };
        let next_owned =
            sync_owned_pose_buffer(world, animation_root, &nodes, prev_owned, next_pose_layout);
        let mut live = world
            .get_mut::<OwnedModelHierarchy>(root)
            .ok_or(ModelSceneError::MissingRoot(root))?;
        live.source = source;
        live.request = request;
        live.assets = assets;
        live.owned_pose_buffer = next_owned;
        live.explicit_springs = explicit_springs;
        world
            .entity_mut(root)
            .insert((attempt, plan.diff))
            .remove::<(ModelSceneFailure, WaitingForProducts)>();
        auto_spring::bind(world, root);
        return Ok(());
    }
    let spawned = model.spawn(world, root)?;
    let mut socket_targets = Vec::with_capacity(plan.sockets.len());
    for &(child, id) in &plan.sockets {
        let Some(target) = spawned.instance.node(id) else {
            for &node in spawned.instance.nodes() {
                if node != root && world.get_entity(node).is_ok() {
                    world.despawn(node);
                }
            }
            return Err(ModelSceneError::ReimportConflict(
                ReimportConflict::MissingSocket(id),
            ));
        };
        socket_targets.push((child, target));
    }
    for &(child, _) in &socket_targets {
        world
            .entity_mut(child)
            .remove::<nara_scene::spatial::ChildOf>();
    }
    retire(world, root);
    let SpawnedModel {
        instance,
        animations,
        character_rig,
        skeletal_clips,
        scene_pose_layout,
        root_properties,
        propagated,
    } = spawned;
    for (child, target) in socket_targets {
        world
            .entity_mut(child)
            .insert(nara_scene::spatial::ChildOf(target));
    }
    let animation_root = instance.animation_root();
    let owned_pose_buffer = sync_owned_pose_buffer(
        world,
        Some(animation_root),
        instance.nodes(),
        None,
        scene_pose_layout,
    );
    if animation_root != root {
        // The selected node's local pose is already part of the full-scene DFS.
        world
            .entity_mut(animation_root)
            .insert(crate::skinning::ModelPoseRoot(root));
    }
    let ownership = OwnedModelHierarchy {
        source,
        request,
        assets,
        nodes: instance.nodes().to_vec(),
        roots: instance.roots().to_vec(),
        owns_root_animation_binding: animation_root == root,
        owned_pose_buffer,
        explicit_springs,
        auto_spring_entities: Vec::new(),
        root_properties,
        propagated,
    };
    let binding = AnimationTargetEntities::new(instance.bindings().clone());
    world.entity_mut(animation_root).insert(binding);
    let mut root_entity = world.entity_mut(root);
    root_entity
        .insert((instance, animations, ownership, attempt, plan.diff))
        .remove::<(ModelSceneFailure, WaitingForProducts)>();
    if let Some(character_rig) = character_rig {
        root_entity.insert(character_rig);
    } else {
        root_entity.remove::<ModelCharacterRig3d>();
    }
    if let Some(skeletal_clips) = skeletal_clips {
        root_entity.insert(skeletal_clips);
    } else {
        root_entity.remove::<ModelSkeletalClips3d>();
    }
    auto_spring::bind(world, root);
    Ok(())
}
