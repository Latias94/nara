use super::*;
#[cfg(feature = "authoring")]
mod preview;
#[cfg(feature = "authoring")]
pub(in crate::graph) use preview::preview_tick;

pub(crate) fn advance_fixed(
    world: &mut World,
    query: &mut ActiveGraphs,
    scratch: Local<TickScratch>,
) {
    let deltas = ClockDeltas::fixed(world);
    advance(world, query, scratch, deltas);
}

pub(crate) fn advance_frame(
    world: &mut World,
    query: &mut ActiveGraphs,
    scratch: Local<TickScratch>,
) {
    let deltas = ClockDeltas::frame(world);
    advance(world, query, scratch, deltas);
}

fn advance(
    world: &mut World,
    query: &mut ActiveGraphs,
    mut scratch: Local<TickScratch>,
    deltas: ClockDeltas,
) {
    let scratch = &mut *scratch;
    scratch.entities.clear();
    scratch.entities.extend(query.iter(world));
    scratch
        .entities
        .sort_unstable_by_key(|&e| crate::animation_order(world, e));
    for index in 0..scratch.entities.len() {
        let entity = scratch.entities[index];
        let Some(player) = world.get::<AnimationGraphPlayer>(entity) else {
            continue;
        };
        let clock = player.clock;
        let Some(delta) = deltas.get(clock) else {
            continue;
        };

        scratch.despawned_targets.clear();
        scratch
            .despawned_targets
            .extend(player.bindings.despawned(world, entity));
        if !scratch.despawned_targets.is_empty() {
            let Some(mut cached) = world.get_mut::<AnimationGraphPlayer>(entity) else {
                continue;
            };
            let cached = cached.bypass_change_detection();
            cached
                .bindings
                .remove_despawned(&scratch.despawned_targets, &mut scratch.binding_remap);
            cached.remap_bindings(&scratch.binding_remap);
            cached
                .presentation
                .inertializer
                .remove_despawned(&scratch.despawned_targets);
        }

        let mut motion = RootMotionDelta::IDENTITY;
        if world
            .get::<AnimationGraphPlayer>(entity)
            .is_some_and(|player| player.playing)
        {
            match prepare_tick(world, entity, scratch, delta) {
                Ok(tick) => motion = commit(world, entity, tick, scratch),
                Err(EvalError::Pending) => {}
                Err(EvalError::Failed(error)) => {
                    if let Some(mut player) = world.get_mut::<AnimationGraphPlayer>(entity) {
                        player.error = Some(error);
                    }
                }
            }
            scratch.pending_bindings.clear();
        }
        if let Some(mut root) = world.get_mut::<RootMotion3d>(entity) {
            if clock == SimClock::Fixed {
                root.bypass_change_detection().stage_fixed(motion);
            } else if root.delta() != motion {
                root.set_delta(motion);
            }
        }
    }
}

impl AnimationGraphPlayer {
    fn remap_bindings(&mut self, remap: &[Option<usize>]) {
        self.held_fields.retain_mut(|index| {
            let Some(retained) = remap[*index] else {
                return false;
            };
            *index = retained;
            true
        });
        self.presentation.snapshot.remap(remap);
        if let Some(blend) = &mut self.presentation.dead_blend {
            blend.remap(remap);
        }
    }
}

fn commit(
    world: &mut World,
    entity: Entity,
    tick: PreparedTick,
    scratch: &mut TickScratch,
) -> RootMotionDelta {
    let Some(mut player) = world.get_mut::<AnimationGraphPlayer>(entity) else {
        return RootMotionDelta::IDENTITY;
    };
    player.bypass_change_detection().sampling = true;
    let clock = player.clock;
    let active_materials = if tick.skipped_pose_eval && clock != SimClock::Fixed {
        None
    } else {
        // A component hook can restart, replace, or remove the player during a prepared write.
        let result = crate::MaterialAnimationSource::Graph(entity).during(world, clock, |world| {
            commit_properties(world, tick.writes, false, |world| {
                world
                    .get::<AnimationGraphPlayer>(entity)
                    .is_some_and(|player| {
                        player.sampling && player.clock == clock && player.playing
                    })
            })
        });
        if !matches!(result, Ok(true)) {
            if let Some(mut player) = world.get_mut::<AnimationGraphPlayer>(entity)
                && player.sampling
            {
                player.sampling = false;
                player.error = Some(match result {
                    Err(error) => error.into(),
                    _ => AnimationGraphError::PoseCommitInterrupted,
                });
            }
            return RootMotionDelta::IDENTITY;
        }
        #[cfg(feature = "skeletal-3d")]
        if let Some(skeletal) = &tick.skeletal_pose {
            commit_skeletal_pose(world, entity, &skeletal.locals, scratch);
        }
        let Some(player) = world.get::<AnimationGraphPlayer>(entity) else {
            return RootMotionDelta::IDENTITY;
        };
        let active: std::collections::BTreeSet<_> = scratch
            .held_fields
            .iter()
            .filter_map(|&index| {
                let field = player.bindings.field(&scratch.pending_bindings, index);
                (field.component.as_str() == crate::MATERIAL_ANIMATION_COMPONENT_ID)
                    .then(|| (field.target, crate::material::field_key(&field.path)))
            })
            .collect();
        let snapshot = if tick.skipped_pose_eval {
            None
        } else {
            Some(player.presentation.snapshot.capture(
                world,
                player.bindings.with_pending(&scratch.pending_bindings),
                &scratch.samples,
                clock == SimClock::Fixed,
                tick.effective_delta,
            ))
        };
        Some((active, snapshot))
    };
    let Some(mut player) = world.get_mut::<AnimationGraphPlayer>(entity) else {
        return RootMotionDelta::IDENTITY;
    };
    player.sampling = false;
    player.error = tick.reload_error;
    if tick.swapping {
        player
            .parameters
            .retain(|name, value| tick.asset.graph.0.parameter(name, *value).is_ok());
    }
    for (parameter, &consumed) in tick.asset.graph.0.parameters.iter().zip(&scratch.consumed) {
        if consumed {
            player.parameters.remove(&parameter.name);
        }
    }
    if !scratch.resolved_requests.is_empty() {
        for id in &scratch.resolved_requests {
            player.presentation.request_halflives.remove(id);
        }
        scratch.resolved_requests.sort_unstable();
        player.navigation.retain(|_, request| {
            scratch
                .resolved_requests
                .binary_search(&request.id)
                .is_err()
        });
    }
    player.presentation.uro_tick = player.presentation.uro_tick.wrapping_add(1);
    if tick.skipped_pose_eval {
        player.presentation.uro_skipped_pose_evals =
            player.presentation.uro_skipped_pose_evals.wrapping_add(1);
    }
    player.presentation.uro_accumulated_delta = tick.uro_accumulated_delta;
    player.presentation.pending_inertialize_cut = tick.pending_inertialize_cut;
    std::mem::swap(&mut player.sync_groups, &mut scratch.sync_groups);
    std::mem::swap(
        &mut player.active_notify_windows,
        &mut scratch.active_notify_windows,
    );
    player.presentation.inertializer = tick.inertializer;
    #[cfg(feature = "skeletal-3d")]
    if !tick.skipped_pose_eval || clock == SimClock::Fixed {
        if let Some(mut skeletal) = tick.skeletal_pose {
            std::mem::swap(&mut player.skeletal_scalars, &mut skeletal.scalars);
            scratch.poses.recycle_skeletal(skeletal);
        } else {
            player.skeletal_scalars.clear();
        }
    }
    if let Some((active, snapshot)) = active_materials {
        player.bindings.commit(&mut scratch.pending_bindings);
        std::mem::swap(&mut player.held_fields, &mut scratch.held_fields);
        if tick.installing {
            player.candidate = None;
        }
        if let Some(snapshot) = snapshot {
            player.presentation.snapshot = snapshot;
        }
        player.presentation.dead_blend = tick.blend;
        let runtime = player.runtime.get_or_insert_with(|| Playback {
            asset: tick.asset.clone(),
            nodes: Vec::new(),
        });
        runtime.asset = tick.asset;
        std::mem::swap(&mut runtime.nodes, &mut scratch.nodes);
        if player
            .bindings
            .release_inactive_materials(&active, &mut scratch.binding_remap)
        {
            player.remap_bindings(&scratch.binding_remap);
            crate::MaterialAnimationSource::Graph(entity).retain_fields(world, &active);
        }
    } else {
        if tick.installing {
            player.candidate = None;
        }
        let runtime = player.runtime.get_or_insert_with(|| Playback {
            asset: tick.asset.clone(),
            nodes: Vec::new(),
        });
        runtime.asset = tick.asset;
        std::mem::swap(&mut runtime.nodes, &mut scratch.nodes);
    }
    world.resource_mut::<AnimationIds>().graph[clock as usize] = scratch.last_play_id;
    while let Some(queued) = scratch.events.pop() {
        scratch.ordered_events.push(queued.event);
    }
    for event in scratch.ordered_events.drain(..).rev() {
        crate::events::emit(world, clock, event);
    }
    while let Some(queued) = scratch.state_events.pop() {
        scratch.ordered_state_events.push(queued.event);
    }
    for event in scratch.ordered_state_events.drain(..).rev() {
        crate::events::emit(world, clock, event);
    }
    while let Some(queued) = scratch.notify_state_events.pop() {
        scratch.ordered_notify_state_events.push(queued.event);
    }
    for event in scratch.ordered_notify_state_events.drain(..).rev() {
        crate::events::emit(world, clock, event);
    }
    tick.motion
}

#[cfg(feature = "skeletal-3d")]
fn commit_skeletal_pose(
    world: &mut World,
    entity: Entity,
    locals: &[afterpose::Transform],
    scratch: &mut TickScratch,
) {
    if locals.is_empty() {
        return;
    }
    if let Some(mut buffer) = world.get_mut::<crate::SkinPoseBuffer3d>(entity) {
        let count = buffer.pose().len().min(locals.len());
        buffer
            .pose_mut()
            .mutate_locals_all(|dst| dst[..count].copy_from_slice(&locals[..count]));
    }
    // Stage only entity indices. A selective skin still has to publish the animated
    // ancestors that supply the next fixed root-motion basis.
    let buffer = world.get::<crate::SkinPoseBuffer3d>(entity);
    let skin = world.get::<crate::MeshSkin3d>(entity);
    let layout = buffer
        .map(crate::SkinPoseBuffer3d::layout)
        .or_else(|| skin.and_then(crate::MeshSkin3d::compiled_layout));
    let scene = buffer.and_then(crate::SkinPoseBuffer3d::scene_entities);
    let targets = &mut scratch.skeletal_targets;
    targets.clear();
    for i in 0..locals.len() {
        let bone = afterpose::BoneId(i as u16);
        let palette = layout.map_or(Some(i), |l| l.dfs_to_palette(bone));
        let Some(target) = scene
            .and_then(|s| s.get(i).copied().flatten())
            .or_else(|| skin?.joints().get(palette?).copied())
        else {
            continue;
        };
        if buffer
            .is_none_or(|b| b.is_full_ecs_sync() || b.ecs_sync_bones().binary_search(&bone).is_ok())
            || scratch.root_chain.contains(&target)
        {
            targets.push((i, target));
        }
    }
    for &(i, target) in targets.iter() {
        let sampled = crate::skeletal_clip::afterpose_to_nara_transform(locals[i]);
        if let Some(mut transform) = world.get_mut::<Transform>(target)
            && *transform != sampled
        {
            *transform = sampled;
        }
    }
}

struct PreparedTick {
    asset: ResolvedGraph,
    motion: RootMotionDelta,
    writes: Vec<CommitProperty>,
    #[cfg(feature = "skeletal-3d")]
    skeletal_pose: Option<crate::graph::pose::SkeletalPoseOutput>,
    effective_delta: Duration,
    uro_accumulated_delta: Duration,
    pending_inertialize_cut: Option<f32>,
    installing: bool,
    swapping: bool,
    skipped_pose_eval: bool,
    blend: Option<DeadBlend>,
    inertializer: GraphInertializer,
    reload_error: Option<AnimationGraphError>,
}

fn prepare_tick(
    world: &mut World,
    entity: Entity,
    scratch: &mut TickScratch,
    delta: Duration,
) -> Result<PreparedTick, EvalError> {
    let candidate = resolve_graph(world, entity);
    let player = world
        .get::<AnimationGraphPlayer>(entity)
        .ok_or(EvalError::Pending)?;
    let failure = match candidate {
        Ok(Some(asset)) => match prepare(world, entity, player, &asset, scratch, delta, true) {
            Ok(tick) => return Ok(tick),
            Err(error) => error,
        },
        Ok(None) => return prepare_current(world, entity, scratch, delta),
        Err(error) => error,
    };
    if player.runtime.is_none()
        || world
            .resource::<Assets<AnimationGraph>>()
            .get(player.graph)
            .is_none()
    {
        return Err(failure);
    }
    let diagnostic = match failure {
        EvalError::Pending => AnimationGraphError::ReloadPending,
        EvalError::Failed(error) => error,
    };
    match prepare_current(world, entity, scratch, delta) {
        Ok(mut tick) => {
            tick.reload_error = Some(diagnostic);
            Ok(tick)
        }
        Err(_) => Err(diagnostic.into()),
    }
}

fn prepare_current(
    world: &mut World,
    entity: Entity,
    scratch: &mut TickScratch,
    delta: Duration,
) -> Result<PreparedTick, EvalError> {
    let mut asset = world
        .get::<AnimationGraphPlayer>(entity)
        .and_then(|player| player.runtime.as_ref())
        .ok_or(EvalError::Pending)?
        .asset
        .clone();
    let stamp = assets::clip_stamp(world);
    let preload = if stamp.is_some() && asset.resident_clips == stamp {
        Ok(())
    } else {
        let result = request_clips(world, &asset);
        asset.resident_clips = if result.is_ok() && assets::all_resident(world, &asset.clips) {
            stamp
        } else {
            None
        };
        result
    };
    let player = world
        .get::<AnimationGraphPlayer>(entity)
        .ok_or(EvalError::Pending)?;
    match prepare(world, entity, player, &asset, scratch, delta, false) {
        Ok(mut tick) => {
            if let Err(EvalError::Failed(error)) = preload {
                tick.reload_error = Some(error);
            }
            Ok(tick)
        }
        Err(EvalError::Pending) => Err(preload.err().unwrap_or(EvalError::Pending)),
        Err(error) => Err(error),
    }
}

fn prepare(
    world: &World,
    entity: Entity,
    player: &AnimationGraphPlayer,
    asset: &ResolvedGraph,
    scratch: &mut TickScratch,
    delta: Duration,
    installing: bool,
) -> Result<PreparedTick, EvalError> {
    prepare_inner(
        world, entity, player, asset, scratch, delta, installing, false,
    )
}

#[allow(clippy::too_many_arguments)]
fn prepare_inner(
    world: &World,
    entity: Entity,
    player: &AnimationGraphPlayer,
    asset: &ResolvedGraph,
    scratch: &mut TickScratch,
    delta: Duration,
    installing: bool,
    force_pose_eval: bool,
) -> Result<PreparedTick, EvalError> {
    let data = &asset.graph.0;
    let swapping = installing && player.runtime.is_some();
    scratch.clock = player.clock;
    scratch.last_play_id = world.resource::<AnimationIds>().graph[player.clock as usize];
    scratch.pending_bindings.clear();
    scratch.state_events.clear();
    scratch.state_event_order = 0;
    scratch.notify_state_events.clear();
    scratch.ordered_notify_state_events.clear();
    scratch.notify_event_order = 0;
    scratch.notify_scans = 0;
    if !installing && let Some(runtime) = &player.runtime {
        scratch.nodes.clone_from(&runtime.nodes);
    } else {
        scratch.nodes.clear();
        scratch.nodes.resize(data.nodes.len(), NodeState::New);
        if let Some(previous) = &player.runtime {
            reload::migrate_states(previous, data, entity, scratch);
        }
    }

    scratch.parameters.clear();
    scratch.parameters.resize(data.parameters.len(), None);
    scratch.consumed.clear();
    scratch.consumed.resize(data.parameters.len(), false);
    scratch.machine_triggers.clear();
    scratch.visited_machines.clear();
    scratch.visited_machines.resize(data.nodes.len(), false);
    scratch.navigation.clear();
    scratch.resolved_requests.clear();
    scratch.slot_sync_groups.clear();
    for (path, binding) in &player.sync_group_bindings {
        if path.is_empty() {
            scratch
                .slot_sync_groups
                .insert(data.base_slot_public(data.root()), binding.clone());
        } else if let Some((state_name, machine_segments)) = path.split_last()
            && let Ok(slot) = data.state_clock_slot(
                machine_segments.iter().map(String::as_str),
                state_name.as_str(),
            )
        {
            scratch.slot_sync_groups.insert(slot, binding.clone());
        }
    }
    scratch.sync_groups.clone_from(&player.sync_groups);
    scratch.sync_group_plans.clear();
    scratch
        .active_notify_windows
        .clone_from(&player.active_notify_windows);
    scratch.visited_notify_keys.clear();
    scratch.inertialize_cut = None;
    let mut navigation_error = None;
    for (name, request) in &player.navigation {
        match data.navigation_target(name, &request.state) {
            Ok((slot, state)) => {
                scratch.navigation.insert(
                    slot,
                    (
                        request.id,
                        state,
                        request.duration,
                        player
                            .presentation
                            .request_halflives
                            .get(&request.id)
                            .copied(),
                    ),
                );
            }
            Err(error) => {
                navigation_error.get_or_insert(error);
                scratch.resolved_requests.push(request.id);
            }
        }
    }
    scratch.motions.clear();
    scratch.masks.clear();
    scratch.influences.clear();
    scratch.events.clear();
    for (name, &value) in &player.parameters {
        match data.parameter(name, value) {
            Ok(index) => scratch.parameters[index] = Some(value),
            Err(_) if swapping => {}
            Err(error) => return Err(error.into()),
        }
    }
    let root = if let Some(motion) = world.get::<RootMotion3d>(entity) {
        let target = match motion.root() {
            Some(root) => scene_target(world, entity, root)?.1,
            None => entity,
        };
        Some(
            RootMotionContext::new(world, entity, target, motion.mode())
                .ok_or(AnimationGraphError::InvalidRootMotionBasis)?,
        )
    } else {
        None
    };

    #[cfg(feature = "skeletal-3d")]
    {
        scratch.root_chain.clear();
        if let Some(root) = root
            && player.clock == SimClock::Fixed
        {
            let mut cursor = root.root();
            while cursor != entity && scratch.root_chain.insert(cursor) {
                let Some(parent) = world.get::<nara_scene::spatial::ChildOf>(cursor) else {
                    break;
                };
                cursor = parent.parent();
            }
        }
    }
    let interval = u64::from(player.presentation.update_cadence.eval_interval.max(1));
    let fixed = player.clock == SimClock::Fixed;
    let skip_display = !force_pose_eval
        && !swapping
        && (player.presentation.update_cadence.offscreen
            || player
                .presentation
                .uro_tick
                .wrapping_add(u64::from(player.presentation.update_cadence.phase_offset))
                % interval
                != 0);

    // Always sample the full fixed pose, including animated root ancestors.
    let skip_pose_eval = skip_display && !fixed;
    let mut pose = Evaluation::new(world, entity, player, asset, root, skip_pose_eval, scratch)
        .evaluate(delta)?;
    let cut_halflife = scratch
        .inertialize_cut
        .or(player.presentation.pending_inertialize_cut);
    // Never swallow a single-cut inertialization on an onscreen URO skipped tick: force an
    // idempotent re-evaluation with pose sampling enabled so the spring offset initializes cleanly
    // regardless of URO cadence phase. Offscreen characters defer the cut until returning onscreen.
    if skip_pose_eval && cut_halflife.is_some() && !player.presentation.update_cadence.offscreen {
        scratch.poses.recycle(pose);
        return prepare_inner(
            world, entity, player, asset, scratch, delta, installing, true,
        );
    }

    let motion = pose
        .motion
        .map_or_else(RootMotionDelta::default, Motion::delta);
    let mut inertializer = player.presentation.inertializer.clone();
    if skip_pose_eval {
        inertializer.fast_forward_uro(delta.as_secs_f32());
        scratch.poses.recycle(pose);
        return Ok(PreparedTick {
            asset: asset.clone(),
            motion,
            writes: Vec::new(),
            #[cfg(feature = "skeletal-3d")]
            skeletal_pose: None,
            effective_delta: delta,
            uro_accumulated_delta: player
                .presentation
                .uro_accumulated_delta
                .saturating_add(delta),
            pending_inertialize_cut: cut_halflife,
            installing,
            swapping,
            skipped_pose_eval: true,
            blend: player.presentation.dead_blend.clone(),
            inertializer,
            reload_error: navigation_error,
        });
    }
    let effective_delta = player
        .presentation
        .uro_accumulated_delta
        .saturating_add(delta);
    let fields = player.bindings.with_pending(&scratch.pending_bindings);
    scratch.unavailable_restores.clear();
    for &index in &player.held_fields {
        let field = fields.field(index);
        if pose.covers(index, fields)
            || root.is_some_and(|root| {
                root.extracts_full_pose(field.target, &field.component, &field.path)
            })
        {
            continue;
        }
        // A perspective lens has no scalar height. The outgoing value only tags a native
        // release, and must never become a numeric rest for interpolation.
        if matches!(
            field.native_rest,
            Some(crate::player::staging::NativeRest::CameraHeight(None))
        ) {
            match world.get::<nara_scene::components::CameraSource>(field.target) {
                Some(camera) => {
                    if let Some(height) = camera.orthographic_height {
                        pose.fields
                            .insert(index, Sample::release(crate::KeyframeValue::F32(height)));
                    }
                }
                None => scratch.unavailable_restores.push(index),
            }
            continue;
        }
        if fixed && swapping {
            field.rest()?;
        }
        if let Ok(rest) = field.rest() {
            if read_rest_property(world, field.target, &field.component, &field.path, rest).is_ok()
            {
                if fixed
                    || !(swapping && player.presentation.snapshot.contains(index)
                        || !swapping
                            && player
                                .presentation
                                .dead_blend
                                .as_ref()
                                .is_some_and(|blend| blend.owns(index)))
                {
                    pose.fields.insert(index, Sample::release(rest.clone()));
                }
            } else {
                scratch.unavailable_restores.push(index);
            }
        }
    }
    let planar_owner = root
        .filter(|root| root.keeps_owner_plane())
        .and_then(|_| world.get::<Transform>(entity));
    preserve_planar_pose(&mut pose, fields, entity, planar_owner);
    let prepared = (|| {
        #[cfg(feature = "skeletal-3d")]
        if let Some(skeletal) = &pose.skeletal {
            skeletal.validate()?;
        }
        if fixed {
            // Seal the simulation transaction first. The remaining display operations
            // may change samples but never writes, held fields, clocks or errors.
            let writes = stage_pose(world, player, scratch, &pose)?;
            #[cfg(feature = "skeletal-3d")]
            let skeletal_pose = pose.skeletal.take();
            let skipped = skip_display
                && (player.presentation.update_cadence.offscreen || cut_halflife.is_none());
            let blend = if skipped {
                inertializer.fast_forward_uro(delta.as_secs_f32());
                player.presentation.dead_blend.clone()
            } else {
                let fields = player.bindings.with_pending(&scratch.pending_bindings);
                // Release writes belong to the fixed pose. The display blend supplies
                // its own outgoing channels until their offsets have settled.
                pose.fields.retain(|_, s| !s.restore_native);
                let blend = if swapping {
                    DeadBlend::start(
                        world,
                        &mut pose,
                        fields,
                        &player.presentation.snapshot,
                        player.presentation.hot_reload_blend_duration,
                        root,
                    )
                    .ok()
                    .flatten()
                } else if let Some(blend) = player.presentation.dead_blend.clone() {
                    blend
                        .step(world, &mut pose, fields, effective_delta, root)
                        .ok()
                        .flatten()
                } else {
                    None
                };
                inertializer.apply_property_pose(
                    world,
                    &mut pose,
                    fields,
                    &player.presentation.snapshot,
                    delta.as_secs_f32(),
                    matches!(
                        player.transition_blend_mode(),
                        TransitionBlendMode::Inertialize { .. }
                    ),
                    cut_halflife,
                );
                preserve_planar_pose(&mut pose, fields, entity, planar_owner);
                scratch.samples.clear();
                scratch.samples.extend(
                    pose.fields
                        .drain()
                        .filter(|(_, s)| !s.restore_native)
                        .map(|(i, s)| (i, s.value)),
                );
                #[cfg(feature = "skeletal-3d")]
                if let Some(sample) = &skeletal_pose {
                    scratch.display_locals.clone_from(&sample.locals);
                    inertializer.apply_skeletal(
                        &mut scratch.display_locals,
                        delta.as_secs_f32(),
                        cut_halflife,
                    );
                } else {
                    inertializer.clear_skeletal();
                }
                blend
            };
            return Ok(PreparedTick {
                asset: asset.clone(),
                motion,
                writes,
                #[cfg(feature = "skeletal-3d")]
                skeletal_pose,
                effective_delta,
                uro_accumulated_delta: if skipped {
                    effective_delta
                } else {
                    Duration::ZERO
                },
                pending_inertialize_cut: if skipped { cut_halflife } else { None },
                installing,
                swapping,
                skipped_pose_eval: skipped,
                blend,
                inertializer,
                reload_error: navigation_error,
            });
        }
        let blend = if swapping {
            // Validate the destination before the outgoing pose can hide a rejected write.
            stage_pose(world, player, scratch, &pose)?;
            let fields = player.bindings.with_pending(&scratch.pending_bindings);
            DeadBlend::start(
                world,
                &mut pose,
                fields,
                &player.presentation.snapshot,
                player.presentation.hot_reload_blend_duration,
                root,
            )?
        } else if let Some(blend) = player.presentation.dead_blend.clone() {
            blend.step(
                world,
                &mut pose,
                player.bindings.with_pending(&scratch.pending_bindings),
                delta,
                root,
            )?
        } else {
            None
        };
        if swapping || player.presentation.dead_blend.is_some() {
            preserve_planar_pose(
                &mut pose,
                player.bindings.with_pending(&scratch.pending_bindings),
                entity,
                planar_owner,
            );
        }
        let keep_tracking = matches!(
            player.transition_blend_mode(),
            TransitionBlendMode::Inertialize { .. }
        );
        inertializer.apply_property_pose(
            world,
            &mut pose,
            player.bindings.with_pending(&scratch.pending_bindings),
            &player.presentation.snapshot,
            delta.as_secs_f32(),
            keep_tracking,
            cut_halflife,
        );
        if inertializer.is_active() || cut_halflife.is_some() {
            preserve_planar_pose(
                &mut pose,
                player.bindings.with_pending(&scratch.pending_bindings),
                entity,
                planar_owner,
            );
        }
        #[cfg(feature = "skeletal-3d")]
        let mut skeletal_pose = pose.skeletal.take();
        #[cfg(feature = "skeletal-3d")]
        if let Some(skeletal) = &mut skeletal_pose {
            inertializer.apply_skeletal(&mut skeletal.locals, delta.as_secs_f32(), cut_halflife);
            skeletal.validate()?;
        } else {
            inertializer.clear_skeletal();
        }
        let writes = stage_pose(world, player, scratch, &pose)?;
        Ok(PreparedTick {
            asset: asset.clone(),
            motion,
            writes,
            #[cfg(feature = "skeletal-3d")]
            skeletal_pose,
            effective_delta,
            uro_accumulated_delta: Duration::ZERO,
            pending_inertialize_cut: None,
            installing,
            swapping,
            skipped_pose_eval: false,
            blend,
            inertializer,
            reload_error: navigation_error,
        })
    })();
    scratch.poses.recycle(pose);
    prepared
}

fn preserve_planar_pose(
    pose: &mut Pose,
    fields: super::super::pose::BindingFields<'_>,
    entity: Entity,
    owner: Option<&Transform>,
) {
    if let Some(owner) = owner {
        for (&index, sample) in &mut pose.fields {
            let field = fields.field(index);
            if field.target == entity && field.component.as_str() == Transform::COMPONENT_ID {
                preserve_owner_plane(owner, &field.path, &mut sample.value);
            }
        }
    }
}

fn stage_pose(
    world: &World,
    player: &AnimationGraphPlayer,
    scratch: &mut TickScratch,
    pose: &Pose,
) -> Result<Vec<CommitProperty>, EvalError> {
    let fields = player.bindings.with_pending(&scratch.pending_bindings);
    scratch.held_fields.clear();
    scratch.deferred_restores.clear();
    scratch.field_order.clear();
    scratch.field_order.extend(pose.fields.keys().copied());
    scratch.field_order.sort_unstable_by(|&a, &b| {
        let fa = fields.field(a);
        let fb = fields.field(b);
        crate::animation_order(world, fa.target)
            .cmp(&crate::animation_order(world, fb.target))
            .then_with(|| fa.key().cmp(&fb.key()))
    });
    let field_order = &scratch.field_order;
    let samples = |restoring: bool| {
        field_order.iter().copied().filter_map(move |index| {
            let sample = &pose.fields[&index];
            let field = fields.field(index);
            (sample.restore_native == restoring && (!restoring || field.native_rest.is_none()))
                .then_some(PropertySample {
                    target: index,
                    component: &field.component,
                    path: &field.path,
                    value: Cow::Borrowed(&sample.value),
                })
        })
    };
    let mut restores = stage_properties(
        world,
        samples(true),
        |_, index| Ok(Some(fields.field(index).target)),
        |index| {
            scratch.deferred_restores.push(index);
            true
        },
    )?
    .ok_or(EvalError::Pending)?;
    let writes = stage_properties(
        world,
        samples(false),
        |_, index| Ok(Some(fields.field(index).target)),
        |_| false,
    )?
    .ok_or(EvalError::Pending)?;
    for &index in &scratch.field_order {
        let field = fields.field(index);
        if pose.fields[&index].restore_native
            && let Some(rest) = field.native_rest
        {
            if let Some(write) = rest.stage(world, field.target) {
                restores.push(write);
            } else {
                scratch.deferred_restores.push(index);
            }
        }
    }
    // Only release samples can be deferred. A live sample never needs a membership lookup.
    debug_assert!(
        scratch
            .deferred_restores
            .iter()
            .all(|index| pose.fields[index].restore_native)
    );
    scratch.samples.clear();
    for &index in &scratch.field_order {
        let field = fields.field(index);
        let sample = &pose.fields[&index];
        if !sample.restore_native
            && !nara_scene::cooked::skipped_component(world, field.target, &field.component)
        {
            scratch.held_fields.push(index);
            // Fixed display samples are moved out of the pose after visual blending.
            if player.clock != SimClock::Fixed {
                scratch.samples.push((index, sample.value.clone()));
            }
        }
    }
    scratch
        .held_fields
        .extend(scratch.deferred_restores.iter().copied());
    scratch
        .held_fields
        .extend(scratch.unavailable_restores.iter().copied());
    restores.extend(writes);
    Ok(restores)
}
