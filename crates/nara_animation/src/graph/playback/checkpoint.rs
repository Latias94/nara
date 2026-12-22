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
            && self.hot_reload_blend_duration == saved.hot_reload_blend_duration
            && self.parameters == saved.parameters
            && self.marker_overlays == saved.marker_overlays
            && self.bindings == saved.bindings
            && self.snapshot == saved.snapshot
            && self.dead_blend == saved.dead_blend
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
    fn fixed(&self) -> bool {
        self.clock == SimClock::Fixed
    }
    fn related(&self, w: &World, e: Entity, out: &mut Vec<Entity>) {
        crate::checkpoint::targets(w, e, out);
        out.extend(self.bindings.targets());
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
        out.duration(self.hot_reload_blend_duration);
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
        self.snapshot.encode(out);
        out.option(self.dead_blend.as_ref(), |out, d| d.encode(out));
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
