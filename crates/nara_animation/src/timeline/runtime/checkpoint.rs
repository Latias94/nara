use super::*;

impl nara_app::FixedCheckpoint for TimelinePlayer {
    const KEY: &'static str = "nara.timeline.v1";
    fn same_fixed_state(&self, saved: &Self) -> bool {
        let seek = |seek: Seek| ((seek.time + 0.0).to_bits(), seek.fire_events);
        self.clock == saved.clock
            && self.timeline == saved.timeline
            && self.state == saved.state
            && (self.time_secs + 0.0).to_bits() == (saved.time_secs + 0.0).to_bits()
            && (self.speed + 0.0).to_bits() == (saved.speed + 0.0).to_bits()
            && self.loop_mode == saved.loop_mode
            && self.sampling == saved.sampling
            && self.revision == saved.revision
            && self.fixed == saved.fixed
            && self.rate == saved.rate
            && self.incarnation == saved.incarnation
            && self.ordinals == saved.ordinals
            && self.cursor == saved.cursor
            && self.seek.map(seek) == saved.seek.map(seek)
            && self.error.as_ref().map(ToString::to_string)
                == saved.error.as_ref().map(ToString::to_string)
    }
    fn fixed(&self) -> bool {
        self.clock == SimClock::Fixed
    }
    fn related(&self, w: &World, e: Entity, out: &mut Vec<Entity>) {
        if let Some(b) = w.get::<TimelineBindings>(e) {
            out.extend(b.entities.values().chain(b.named.values()).copied());
        }
        if let Some(asset) = assets(w).get(self.timeline) {
            for track in asset.tracks() {
                if let TimelineTrack::Activation { target, .. }
                | TimelineTrack::Property { target, .. } = track
                    && let Some(target) = resolve_target(w, e, target)
                {
                    out.push(target);
                }
            }
        }
    }
    fn encode(&self, w: &World, e: Entity, out: &mut nara_app::FixedBytes<'_>) {
        crate::checkpoint::asset(w, self.timeline, out);
        out.option(assets(w).get(self.timeline), |o, a| {
            o.cached_asset_bytes(crate::checkpoint::key(w, self.timeline), |o| {
                o.encoded_bytes(a.encode_cooked());
            })
        });
        out.u64(self.incarnation.into());
        out.option(self.fixed, |o, c| c.encode(o));
        out.option(self.rate, |o, (n, d)| {
            o.u64(n as u64);
            o.u64(d.into());
        });
        out.len_prefix(self.ordinals.len());
        for (&(track, marker), &next) in &self.ordinals {
            out.u64(track.into());
            out.u64(marker.into());
            out.u64(next);
        }
        out.tag(self.state as u8);
        out.f32(self.time_secs);
        out.f32(self.speed);
        out.tag(self.loop_mode as u8);
        out.flag(self.sampling);
        out.option(self.revision, |out, (handle, revision)| {
            out.flag(handle == self.timeline && assets(w).slot_revision(handle) == revision);
        });
        out.option(self.cursor, |o, c| {
            o.f64(c.time);
            o.flag(c.ping_forward);
            o.f64(c.correction);
        });
        out.option(self.seek, |o, s| {
            o.f64(s.time);
            o.flag(s.fire_events);
        });
        out.option(self.error.as_ref(), |o, e| o.text(&e.to_string()));
        out.option(w.get::<TimelineBindings>(e), |o, b| {
            o.len_prefix(b.entities.len());
            for (id, &target) in &b.entities {
                o.bytes(id.as_uuid().as_bytes());
                o.entity(target);
            }
            o.len_prefix(b.named.len());
            for (name, &target) in &b.named {
                o.text(name);
                o.entity(target);
            }
        });
        w.resource::<TimelineRuntime>()
            .activations
            .encode(w, e, out);
    }
    fn encode_shared(w: &World, out: &mut nara_app::FixedBytes<'_>) {
        out.option(w.get_resource::<TimelineOutputs>(), |o, v| v.encode(o));
    }
    fn capture_related_restore(w: &World, owners: &[Entity]) -> nara_app::FixedComponentRestore {
        use nara_app::FixedRestorePhase;

        let outputs = w.get_resource::<TimelineOutputs>().cloned();
        let bindings = crate::checkpoint::save_components::<TimelineBindings>(w, owners);
        let runtime = w.resource::<TimelineRuntime>();
        let mut fixed: BTreeSet<_> = owners.iter().copied().collect();
        fixed.extend(
            runtime
                .players
                .iter()
                .filter(|(_, p)| p.clock == SimClock::Fixed)
                .map(|(&e, _)| e),
        );
        let activations = runtime.activations.snapshot(w, &fixed);
        let discarded = w
            .resource::<DiscardedPlayers>()
            .0
            .intersection(&fixed)
            .copied()
            .collect::<Vec<_>>();
        let players: Vec<_> = runtime
            .players
            .iter()
            .filter(|(e, _)| fixed.contains(e))
            .map(|(&e, p)| (e, p.timeline, p.activations.clone()))
            .collect();
        Box::new(move |world, phase, extra| {
            bindings(world, phase);
            if phase == FixedRestorePhase::Finalize {
                world.resource_mut::<DiscardedPlayers>().0.retain(|entity| {
                    extra.binary_search(entity).is_err() || discarded.binary_search(entity).is_ok()
                });
            }
            if phase != FixedRestorePhase::Write {
                return Ok(());
            }
            if let Some(outputs) = &outputs {
                output::reset(world);
                world.insert_resource(outputs.clone());
            }
            world.resource_scope(|world, mut runtime: Mut<TimelineRuntime>| {
                // Pose bindings are transient. Only rebuild fixed players.
                let mut replaced = fixed.clone();
                runtime.players.retain(|&e, p| {
                    if p.clock != SimClock::Fixed && !fixed.contains(&e) {
                        return true;
                    }
                    replaced.insert(e);
                    p.pose = None;
                    false
                });
                for (e, timeline, claims) in &players {
                    runtime.players.insert(
                        *e,
                        RuntimePlayer {
                            clock: SimClock::Fixed,
                            timeline: *timeline,
                            pose: None,
                            activations: claims.clone(),
                        },
                    );
                }
                runtime.activations.restore(world, &replaced, &activations);
                runtime.fixed_messages = MessageBudget::default();
                runtime
                    .pending
                    .retain(|p| p.controls.clock != SimClock::Fixed);
                let mut pending = world.resource_mut::<DiscardedPlayers>();
                pending.0.retain(|e| !replaced.contains(e));
                pending.0.extend(discarded.iter().copied());
            });
            Ok(())
        })
    }
}
