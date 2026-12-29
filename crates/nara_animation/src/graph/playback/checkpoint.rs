use super::*;

impl nara_app::FixedCheckpoint for AnimationGraphPlayer {
    const KEY: &'static str = "nara.graph.v1";
    fn same_fixed_state(&self, saved: &Self) -> bool {
        // Candidate links and request serials are local caches. Compare the active
        // asset revision, requests and sampled pose that drive subsequent ticks.
        self.clock == saved.clock
            && self.graph == saved.graph
            && self.playing == saved.playing
            && self.sampling == saved.sampling
            && (self.marker_threshold + 0.0).to_bits() == (saved.marker_threshold + 0.0).to_bits()
            && self.parameters == saved.parameters
            && self.marker_overlays == saved.marker_overlays
            && self.notify_config_rev == saved.notify_config_rev
            && self.notify_windows == saved.notify_windows
            && {
                #[cfg(feature = "skeletal-3d")]
                {
                    self.skeletal_notify_windows == saved.skeletal_notify_windows
                        && self.skeletal_scalars.len() == saved.skeletal_scalars.len()
                        && self
                            .skeletal_scalars
                            .iter()
                            .zip(&saved.skeletal_scalars)
                            .all(|(a, b)| (a + 0.0).to_bits() == (b + 0.0).to_bits())
                }
                #[cfg(not(feature = "skeletal-3d"))]
                {
                    true
                }
            }
            && self.active_notify_windows == saved.active_notify_windows
            && self.sync_group_bindings == saved.sync_group_bindings
            && self.sync_groups == saved.sync_groups
            && self.single_cut_transitions == saved.single_cut_transitions
            && self.bindings == saved.bindings
            && self.held_fields == saved.held_fields
            && self.error.as_ref().map(ToString::to_string)
                == saved.error.as_ref().map(ToString::to_string)
            && self
                .navigation
                .iter()
                .map(|(path, r)| (path, &r.state, r.duration))
                .eq(saved
                    .navigation
                    .iter()
                    .map(|(path, r)| (path, &r.state, r.duration)))
            && match (&self.runtime, &saved.runtime) {
                (None, None) => true,
                (Some(a), Some(b)) => {
                    a.asset.handle == b.asset.handle
                        && a.asset.revision == b.asset.revision
                        && a.asset.clips == b.asset.clips
                        && a.nodes == b.nodes
                }
                _ => false,
            }
    }
    fn capture_components(world: &World, owners: &[Entity]) -> nara_app::FixedComponentRestore {
        let rows: BTreeMap<_, _> = owners
            .iter()
            .filter_map(|&e| Some((e, world.get::<Self>(e)?.fixed_projection())))
            .collect();
        let related = Self::capture_related_restore(world, owners);
        Box::new(move |world, phase, extra| {
            use nara_app::FixedRestorePhase;
            match phase {
                FixedRestorePhase::Write => {
                    for (&e, saved) in &rows {
                        if let Some(mut live) = world.get_mut::<Self>(e) {
                            if live.same_fixed_state(saved) {
                                live.bypass_change_detection().reset_presentation();
                            } else {
                                live.restore(saved);
                            }
                        } else if let Ok(mut row) = world.get_entity_mut(e) {
                            row.insert(saved.fixed_projection());
                        }
                    }
                }
                FixedRestorePhase::Prune => {
                    for &e in extra {
                        if world.get::<Self>(e).is_some_and(Self::fixed) {
                            world.entity_mut(e).remove::<Self>();
                        }
                    }
                }
                FixedRestorePhase::Finalize => {
                    for &entity in rows.keys() {
                        if world.entities().contains_spawned(entity)
                            && !world.get::<Self>(entity).is_some_and(Self::fixed)
                        {
                            return Err(nara_app::FixedCheckpointError::ComponentRestoreMismatch {
                                entity,
                                component: std::any::type_name::<Self>(),
                            });
                        }
                    }
                }
            }
            related(world, phase, extra)
        })
    }
    fn restore(&mut self, saved: &Self) {
        let halflife = self.presentation.transition_halflife;
        let cadence = self.presentation.update_cadence;
        let duration = self.presentation.hot_reload_blend_duration;
        *self = saved.fixed_projection();
        self.presentation.transition_halflife = halflife;
        self.presentation.update_cadence = cadence;
        self.presentation.hot_reload_blend_duration = duration;
    }
    fn restore_missing(&self) -> Option<Self> {
        Some(self.fixed_projection())
    }
    fn fixed(&self) -> bool {
        self.clock == SimClock::Fixed
    }
    fn related(&self, w: &World, e: Entity, out: &mut Vec<Entity>) {
        crate::checkpoint::targets(w, e, out);
        out.extend(self.bindings.targets());
        #[cfg(feature = "skeletal-3d")]
        if let Some(skin) = w.get::<crate::MeshSkin3d>(e) {
            out.extend(skin.joints().iter().copied());
        }
        #[cfg(feature = "skeletal-3d")]
        if let Some(buffer) = w.get::<crate::SkinPoseBuffer3d>(e)
            && let Some(entities) = buffer.scene_entities()
        {
            out.extend(entities.iter().flatten().copied());
        }
        if let Some(graph) = w.resource::<Assets<AnimationGraph>>().get(self.graph) {
            for entry in &graph.0.nodes {
                if let Node::Clip(clip) = &entry.kind
                    && let super::super::loader::ClipLink::Direct(handle) = clip.clip
                {
                    crate::checkpoint::clip_targets(w, e, handle, out);
                }
            }
        }
        if let Some(runtime) = &self.runtime {
            for &handle in runtime.asset.clips.iter() {
                crate::checkpoint::clip_targets(w, e, handle, out);
            }
        }
    }
    fn capture_related_restore(w: &World, owners: &[Entity]) -> nara_app::FixedComponentRestore {
        let targets =
            crate::checkpoint::save_components::<crate::AnimationTargetEntities>(w, owners);
        let roots = crate::checkpoint::save_components::<RootMotion3d>(w, owners);
        #[cfg(feature = "skeletal-3d")]
        let skin_buffers = crate::checkpoint::save_components::<crate::SkinPoseBuffer3d>(w, owners);
        // The optional lens field can cross the perspective/orthographic boundary in a tick.
        let mut bound = owners.to_vec();
        for &owner in owners {
            if let Some(player) = w.get::<AnimationGraphPlayer>(owner) {
                player.related(w, owner, &mut bound);
            }
        }
        bound.sort_unstable();
        bound.dedup();
        let heights: Vec<_> = bound
            .into_iter()
            .filter_map(|e| {
                Some((
                    e,
                    w.get::<nara_scene::components::CameraSource>(e)?
                        .orthographic_height,
                ))
            })
            .collect();
        let id = w.resource::<AnimationIds>().graph[SimClock::Fixed as usize];
        Box::new(move |world, phase, _| {
            targets(world, phase);
            roots(world, phase);
            #[cfg(feature = "skeletal-3d")]
            skin_buffers(world, phase);
            if phase == nara_app::FixedRestorePhase::Write {
                for &(entity, height) in &heights {
                    if let Some(mut camera) =
                        world.get_mut::<nara_scene::components::CameraSource>(entity)
                        && camera.orthographic_height != height
                    {
                        camera.orthographic_height = height;
                    }
                }
            }
            if phase == nara_app::FixedRestorePhase::Write {
                world.resource_mut::<AnimationIds>().graph[SimClock::Fixed as usize] = id;
            }
            Ok(())
        })
    }
    fn encode_shared(w: &World, out: &mut nara_app::FixedBytes<'_>) {
        out.u64(w.resource::<AnimationIds>().graph[SimClock::Fixed as usize]);
    }
    fn encode(&self, w: &World, e: Entity, out: &mut nara_app::FixedBytes<'_>) {
        crate::checkpoint::encode_targets(w, e, out);
        #[cfg(feature = "skeletal-3d")]
        out.option(w.get::<crate::SkinPoseBuffer3d>(e), |out, buffer| {
            buffer.encode_fixed(out);
        });
        out.option(w.get::<RootMotion3d>(e), |out, r| {
            out.tag(r.mode() as u8);
            out.option(r.root(), |out, id| out.bytes(id.as_uuid().as_bytes()));
            for x in r
                .delta()
                .translation
                .to_array()
                .into_iter()
                .chain(r.delta().rotation.to_array())
            {
                out.f32(x);
            }
        });
        crate::checkpoint::asset(w, self.graph, out);
        out.option(
            w.resource::<Assets<AnimationGraph>>().get(self.graph),
            |out, g| super::super::cooked::encode_runtime(self.graph, g, w, out),
        );
        out.flag(self.playing);
        out.flag(self.sampling);
        out.f32(self.marker_threshold);
        out.option(self.error.as_ref(), |out, error| match error {
            AnimationGraphError::FailedClip(handle) => {
                out.tag(0);
                crate::checkpoint::clip(w, *handle, out);
            }
            e => {
                out.tag(1);
                out.text(&e.to_string());
            }
        });
        out.len_prefix(self.parameters.len());
        for (name, p) in &self.parameters {
            out.text(name);
            match p {
                AnimParam::Bool(v) => {
                    out.tag(0);
                    out.flag(*v);
                }
                AnimParam::Int(v) => {
                    out.tag(1);
                    out.u64(*v as u64);
                }
                AnimParam::Float(v) => {
                    out.tag(2);
                    out.f32(*v);
                }
                AnimParam::Trigger => out.tag(3),
            }
        }
        out.len_prefix(self.navigation.len());
        for (machine, request) in &self.navigation {
            out.len_prefix(machine.len());
            for segment in machine {
                out.text(segment);
            }
            out.text(&request.state);
            out.duration(request.duration);
        }
        out.len_prefix(self.sync_group_bindings.len());
        for (path, binding) in &self.sync_group_bindings {
            out.len_prefix(path.len());
            for segment in path {
                out.text(segment);
            }
            out.text(&binding.group);
            out.tag(binding.role as u8);
        }
        out.len_prefix(self.sync_groups.len());
        for (group, state) in &self.sync_groups {
            out.text(group);
            out.f64(state.phase);
            out.f64(state.cycles);
            out.duration(state.leader_period);
        }
        out.u64(self.notify_config_rev);
        out.flag(self.single_cut_transitions);
        #[cfg(feature = "skeletal-3d")]
        {
            out.len_prefix(self.skeletal_scalars.len());
            for &scalar in &self.skeletal_scalars {
                out.f32(scalar);
            }
        }
        let mut notify_prop: Vec<_> = self
            .notify_windows
            .iter()
            .map(|(h, (rev, windows))| {
                out.entry_bytes(|entry| {
                    crate::checkpoint::clip(w, *h, entry);
                    entry.u64(*rev);
                    entry.len_prefix(windows.len());
                    for win in windows {
                        entry.text(&win.name);
                        entry.duration(win.start);
                        entry.duration(win.end);
                    }
                })
            })
            .collect();
        notify_prop.sort_unstable();
        out.len_prefix(notify_prop.len());
        for entry in notify_prop {
            out.bytes(&entry);
        }
        #[cfg(feature = "skeletal-3d")]
        {
            let mut notify_skel: Vec<_> = self
                .skeletal_notify_windows
                .iter()
                .map(|(h, (rev, windows))| {
                    out.entry_bytes(|entry| {
                        crate::checkpoint::skeletal_clip(w, *h, entry);
                        entry.u64(*rev);
                        entry.len_prefix(windows.len());
                        for win in windows {
                            entry.text(&win.name);
                            entry.duration(win.start);
                            entry.duration(win.end);
                        }
                    })
                })
                .collect();
            notify_skel.sort_unstable();
            out.len_prefix(notify_skel.len());
            for entry in notify_skel {
                out.bytes(&entry);
            }
        }
        out.len_prefix(self.active_notify_windows.len());
        for (key, active) in &self.active_notify_windows {
            out.len_prefix(key.slot);
            out.tag(key.play_id_clock);
            out.u64(key.play_id_seq);
            out.u64(key.config_rev);
            out.len_prefix(key.window_index);
            out.text(&active.name);
            out.duration(active.start);
            out.duration(active.end);
            out.duration(active.last_clip_time);
        }
        let mut overlays: Vec<_> = self
            .marker_overlays
            .iter()
            .map(|(h, markers)| {
                out.entry_bytes(|entry| {
                    crate::checkpoint::clip(w, *h, entry);
                    for m in markers {
                        entry.duration(m.time);
                        entry.text(&m.name);
                    }
                })
            })
            .collect();
        overlays.sort_unstable();
        out.len_prefix(overlays.len());
        for entry in overlays {
            out.bytes(&entry);
        }
        self.bindings.encode(out);
        out.len_prefix(self.held_fields.len());
        for &i in &self.held_fields {
            out.len_prefix(i);
        }
        out.option(self.runtime.as_ref(), |out, r| {
            out.len_prefix(r.nodes.len());
            for node in &r.nodes {
                match node {
                    NodeState::New => out.tag(0),
                    NodeState::Clip {
                        handle,
                        play_id,
                        elapsed,
                        ..
                    } => {
                        out.tag(1);
                        crate::checkpoint::clip(w, *handle, out);
                        out.tag(play_id.0 as u8);
                        out.u64(play_id.1);
                        out.duration(*elapsed);
                    }
                    #[cfg(feature = "skeletal-3d")]
                    NodeState::SkeletalClip {
                        handle,
                        play_id,
                        elapsed,
                        ..
                    } => {
                        out.tag(5);
                        crate::checkpoint::skeletal_clip(w, *handle, out);
                        out.tag(play_id.0 as u8);
                        out.u64(play_id.1);
                        out.duration(*elapsed);
                    }
                    NodeState::Blend { cycles } => {
                        out.tag(2);
                        out.f64(*cycles);
                    }
                    NodeState::Blend2D {
                        cycles,
                        face,
                        hull_edge,
                    } => {
                        out.tag(3);
                        out.f64(*cycles);
                        out.option(*face, |o, x| o.len_prefix(x));
                        out.option(*hull_edge, |o, x| o.len_prefix(x));
                    }
                    NodeState::Machine(m) => {
                        out.tag(4);
                        out.len_prefix(m.current);
                        out.duration(m.age);
                        out.f64(m.cycles);
                        out.duration(m.fade.duration);
                        out.duration(m.fade.elapsed);
                        out.len_prefix(m.fade.sources.len());
                        for &(i, v) in &m.fade.sources {
                            out.len_prefix(i);
                            out.f64(v);
                        }
                    }
                }
            }
        });
    }
}

impl AnimationGraphPlayer {
    fn reset_presentation(&mut self) {
        self.presentation = GraphPresentation {
            transition_halflife: self.presentation.transition_halflife,
            update_cadence: self.presentation.update_cadence,
            hot_reload_blend_duration: self.presentation.hot_reload_blend_duration,
            ..Default::default()
        };
    }
    fn fixed_projection(&self) -> Self {
        Self {
            presentation: GraphPresentation::default(),
            candidate: None,
            graph: self.graph,
            clock: self.clock,
            parameters: self.parameters.clone(),
            navigation: self.navigation.clone(),
            next_request: self.next_request,
            marker_threshold: self.marker_threshold,
            marker_overlays: self.marker_overlays.clone(),
            notify_config_rev: self.notify_config_rev,
            notify_windows: self.notify_windows.clone(),
            active_notify_windows: self.active_notify_windows.clone(),
            #[cfg(feature = "skeletal-3d")]
            skeletal_notify_windows: self.skeletal_notify_windows.clone(),
            sync_group_bindings: self.sync_group_bindings.clone(),
            sync_groups: self.sync_groups.clone(),
            single_cut_transitions: self.single_cut_transitions,
            #[cfg(feature = "skeletal-3d")]
            skeletal_scalars: self.skeletal_scalars.clone(),
            playing: self.playing,
            sampling: self.sampling,
            runtime: self.runtime.clone(),
            bindings: self.bindings.clone(),
            held_fields: self.held_fields.clone(),
            error: self.error.clone(),
        }
    }
}
