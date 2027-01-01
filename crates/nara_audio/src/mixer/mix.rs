use super::{plan::*, *};
use crate::{AudioBusDef, AudioGraphError, AudioMixAsset, AudioMixSnapshot};
use std::sync::atomic::AtomicU32;

pub(super) struct PendingGraph {
    graph: AudioMixGraph,
    plan: RenderPlan,
    format: DspFormat,
    requested: usize,
    ack: Arc<AtomicU32>,
    runtime_bus: Option<AudioBusId>,
}

impl PendingGraph {
    pub(super) fn removes(&self, id: &AudioBusId) -> bool {
        !self
            .graph
            .source
            .buses
            .iter()
            .any(|b| b.name == id.as_str())
    }
}

impl AudioMixer {
    /// Runtime topology edits start with the latest control targets. A dry mixer
    /// enters the same compiled schedule when it receives its first sidechain.
    pub(super) fn live_source(&self) -> crate::AudioMixSource {
        let mut source = self
            .graph
            .as_ref()
            .map(|g| g.graph.source.clone())
            .unwrap_or_default();
        let effects = |m: &BusMix| {
            m.effects
                .controls
                .iter()
                .map(|c| c.config())
                .collect::<Vec<_>>()
        };
        source.master.volume = self.master.settings.volume;
        source.master.profile = Some(self.profile);
        source.master.effects = effects(&self.master);
        source.reverb_sends = self.sends.definitions();
        // Snapshot validation belongs to the asset passed to the snapshot API.
        source.snapshots.clear();
        for (id, bus) in &self.buses {
            let def = if let Some(def) = source.buses.iter_mut().find(|b| b.name == id.as_str()) {
                def
            } else {
                source.buses.push(AudioBusDef {
                    name: id.to_string(),
                    parent: bus.parent.to_string(),
                    ..Default::default()
                });
                source.buses.last_mut().unwrap()
            };
            def.effects = effects(&bus.mix);
            def.volume = bus.settings().volume;
            def.send_levels.clear();
            if let Some(routes) = &bus.send_routes {
                for send in &source.reverb_sends {
                    if let Some((index, _)) = self.sends.route_named(&send.name)
                        && routes.levels[index] != 0.
                    {
                        def.send_levels
                            .insert(send.name.clone(), routes.levels[index]);
                    }
                }
            }
        }
        if let Some(g) = &self.graph {
            for aux in &mut source.auxes {
                let mix = &g.auxes[aux.name.as_str()];
                aux.effects = effects(mix);
                aux.volume = mix.settings.volume;
            }
        }
        source
    }

    /// Validate the complete replacement before publishing any controls. A structural
    /// revision owns independent processors and delay lines through retirement.
    /// Under memory pressure success accepts the replacement for publication by
    /// subsequent sync_dsp calls. Check graph_change_pending before editing again.
    pub fn apply_mix(&mut self, mix: &AudioMixAsset) -> Result<(), AudioError> {
        let mut source = mix.source().clone();
        for (id, bus) in &self.buses {
            if source.buses.iter().any(|b| b.name == id.as_str()) {
                continue;
            }
            if DEFAULT_BUSES.contains(id) {
                source.buses.push(AudioBusDef {
                    name: id.to_string(),
                    ..Default::default()
                });
                continue;
            }
            if bus.authored {
                if self.admission()?.has_voice(bus.index) {
                    return Err(
                        AudioGraphError::InvalidParameter("removed bus has live voices").into(),
                    );
                }
                continue;
            }
            source.buses.push(AudioBusDef {
                name: id.to_string(),
                parent: bus.parent.to_string(),
                volume: bus.settings().volume,
                effects: bus
                    .mix
                    .effects
                    .controls
                    .iter()
                    .map(|c| c.config())
                    .collect(),
                ..Default::default()
            });
        }
        if source.buses.len() > MAX_AUDIO_BUSES {
            return Err(AudioError::BusCapacity);
        }
        let graph = AudioMixGraph::compile(&source)?;
        self.install_graph(graph)
    }
    pub(super) fn install_graph(&mut self, graph: AudioMixGraph) -> Result<(), AudioError> {
        self.install_topology(graph, None)
    }
    pub(super) fn install_topology(
        &mut self,
        graph: AudioMixGraph,
        runtime_bus: Option<AudioBusId>,
    ) -> Result<(), AudioError> {
        drop(self.render_control()?);
        drop(self.admission()?);
        self.reap_dsp();
        let budget = self.master.effects.budget().clone();
        let format = budget.format();
        let source = &graph.source;
        // Refuse unsupported layouts before even requesting a muted release.
        if source.reverb_sends.len() > self.sends.capacity() {
            return Err(AudioError::SendTrackCapacity);
        }
        let release = self
            .graph
            .as_ref()
            .map_or(&self.dry.exchange, |g| &g.exchange)
            .load(Ordering::Acquire);
        if self.pending_graph.is_some() || matches!(release, RELEASE | RELEASING) {
            return Err(AudioError::GraphReleaseTimeout);
        }
        let same = release != RELEASED
            && self
                .graph
                .as_ref()
                .is_some_and(|g| g.format == format && g.graph.matches_layout(&graph));
        // Reserve publication before any topology, budget or control changes.
        let space = if same {
            self.graph.as_mut().unwrap().updates.has_space()
        } else {
            self.graph_sender.has_space()
        };
        if !space {
            return Err(AudioGraphError::Capacity {
                collection: "pending graph changes",
                limit: crate::handoff::CAPACITY,
            }
            .into());
        }
        let plan = graph.prepare(format.sample_rate()).map_err(|e| match e {
            AudioGraphError::DspBudgetExceeded {
                required,
                available,
            } => AudioError::DspMemoryBudgetExceeded {
                requested_bytes: required,
                limit_bytes: available,
            },
            e => e.into(),
        })?;
        let mut requested = if same { 0 } else { plan.dsp_bytes };
        for send in &source.reverb_sends {
            requested = requested.saturating_add(self.sends.replacement_bytes(
                &send.name,
                send.config,
                format,
            ));
        }
        let muted =
            release == RELEASED && self.graph.as_ref().is_none_or(|old| old.format == format);
        if let Err(error) = budget.check(requested) {
            let (ack, bytes) = if let Some(old) = &self.graph {
                if same || old.format != format {
                    return Err(error);
                }
                (old.exchange.clone(), old.bytes)
            } else {
                let cost = |mix: &BusMix| {
                    chain_memory_bytes(mix.effects.controls.iter().map(|c| c.config()), format)
                };
                (
                    self.dry.exchange.clone(),
                    cost(&self.master) + self.buses.values().map(|b| cost(&b.mix)).sum::<usize>(),
                )
            };
            if budget.check(requested.saturating_sub(bytes)).is_err() {
                return Err(error);
            }
            if ack
                .compare_exchange(RUNNING, RELEASE, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
            {
                #[cfg(test)]
                let defer = self.graph.is_some() && self.dry.delay_receipt.load(Ordering::Acquire);
                #[cfg(not(test))]
                let defer = false;
                if !defer {
                    self.backend.graph_boundary(format.sample_rate());
                }
            }
            self.pending_graph = Some(PendingGraph {
                graph,
                plan,
                format,
                requested,
                ack,
                runtime_bus,
            });
            self.reap_dsp();
            return self.poll_graph_release();
        }
        self.publish_graph(graph, plan, format, same, muted, runtime_bus)
    }

    /// An accepted mix can span several callback boundaries under memory pressure.
    pub fn graph_change_pending(&self) -> bool {
        self.pending_graph.is_some()
    }

    fn poll_graph_release(&mut self) -> Result<(), AudioError> {
        let Some(pending) = &self.pending_graph else {
            return Ok(());
        };
        if pending.ack.load(Ordering::Acquire) != RELEASED {
            return Ok(());
        }
        self.reap_dsp();
        let PendingGraph {
            graph,
            plan,
            format,
            requested,
            runtime_bus,
            ..
        } = self.pending_graph.take().unwrap();
        let budget = self.master.effects.budget();
        if format != budget.format() {
            return self.install_topology(graph, runtime_bus);
        }
        budget.check(requested)?;
        drop(self.render_control()?);
        drop(self.admission()?);
        self.publish_graph(graph, plan, format, false, true, runtime_bus)
    }

    fn publish_graph(
        &mut self,
        graph: AudioMixGraph,
        plan: RenderPlan,
        format: DspFormat,
        same: bool,
        muted: bool,
        runtime_bus: Option<AudioBusId>,
    ) -> Result<(), AudioError> {
        let source = &graph.source;
        let budget = self.master.effects.budget().clone();
        let exchange = Arc::new(AtomicU32::new(RUNNING));
        let params = graph.parameters(format.sample_rate());
        let mut prepared = None;
        let mut controls = BTreeMap::new();
        let mut reductions = BTreeMap::new();
        let mut detectors = Vec::new();
        // Only the dry bus indices cross the voice/plan boundary. Keep live
        // slots stable and recycle holes without growing the render arena.
        let mut slots = BTreeMap::new();
        let mut used = [false; MAX_AUDIO_BUSES];
        for b in &source.buses {
            if let Some(bus) = self.buses.get(b.name.as_str()) {
                slots.insert(b.name.clone(), bus.index);
                used[bus.index] = true;
            }
        }
        {
            let pool = self.admission()?;
            if self
                .buses
                .values()
                .any(|bus| !used[bus.index] && pool.has_voice(bus.index))
            {
                return Err(
                    AudioGraphError::InvalidParameter("removed bus has live voices").into(),
                );
            }
        }
        let mut vacant = used
            .iter()
            .enumerate()
            .filter_map(|(i, &taken)| (!taken).then_some(i));
        for b in &source.buses {
            slots
                .entry(b.name.clone())
                .or_insert_with(|| vacant.next().expect("validated bus count"));
        }
        for &index in slots.values() {
            used[index] = true;
        }
        let count = slots.values().max().copied().unwrap_or_default() + 1;
        if !same {
            detectors.resize_with(graph.source.sidechains.len(), Arc::default);
            let mut nodes = Vec::with_capacity(graph.names.len());
            for (i, name) in graph.names.iter().enumerate() {
                let (mut mix, inserts, fader) = BusMix::build(ChainKind::Bus, &budget);
                if name == "master" {
                    mix.meter = self.master.meter.clone();
                }
                let slot = slots.get(name).copied();
                if let Some(settings) = self.bus_settings(&AudioBusId::new(name.clone())) {
                    mix.settings = settings;
                }
                mix.effects.configure(graph.effects(name), format, || None);
                let reduction = Arc::new(AtomicU32::new(1f32.to_bits()));
                reductions.insert(name.clone(), reduction.clone());
                nodes.push(PlanNode {
                    slot,
                    // Only surviving buses share a binding. Once removed, an old
                    // node can drain its DSP tail but cannot read a reused slot.
                    binding: self
                        .buses
                        .get(name.as_str())
                        .map(|bus| bus.binding.clone())
                        .unwrap_or_else(|| Arc::new(AtomicBool::new(true))),
                    inserts,
                    fader,
                    meter: (name != "master").then(|| mix.meter.clone()),
                    direct: Delay::new(plan.inputs[i]),
                    incoming: plan.routes(&graph, i, &params, &detectors),
                    pre: [Frame::ZERO; BLOCK_FRAMES],
                    post: [Frame::ZERO; BLOCK_FRAMES],
                    reduction,
                });
                controls.insert(AudioBusId::new(name.clone()), mix);
            }
            let (tx, updates) = crate::handoff::handoff();
            let active = ActiveGraph {
                exchange: exchange.clone(),
                fade_in: if muted {
                    (format.sample_rate() / 200).max(1) as usize
                } else {
                    0
                },
                format,
                budget: budget.clone(),
                nodes,
                order: graph.order.clone(),
                updates,
                targets: None,
                ramp: 0,
                latency: plan.latency_frames,
                align: vec![Frame::ZERO; MAX_LATENCY],
                elapsed: 0,
                _memory: budget.reserve(plan.scratch),
            };
            prepared = Some((tx, Box::new(active)));
        }
        let sends = self.sends.plan(&source.reverb_sends)?;
        let profile = source.master.profile.unwrap_or(self.base_profile);
        if let Some(settings) = profile.settings() {
            settings.validate()?;
        }
        for name in &graph.names {
            let id = AudioBusId::new(name.clone());
            if same {
                self.mix(&id)?;
            } else if !controls.contains_key(&id) {
                return Err(AudioError::UnknownBus(id));
            }
        }
        for bus in &source.buses {
            for &level in bus.send_levels.values() {
                crate::dsp::finite_range("send level", level, 0.0..=2.0)?;
            }
            if same
                && !source.reverb_sends.is_empty()
                && self
                    .buses
                    .get(bus.name.as_str())
                    .is_none_or(|b| b.send_routes.is_none())
            {
                return Err(AudioError::UnknownBus(AudioBusId::new(bus.name.clone())));
            }
        }
        // Hold both control guards through publication in voice admission order.
        let output = self.render.0.clone();
        let render = output.control()?;
        let pool = self.pool.clone();
        let mut admission = output.lock(&pool)?;
        if budget.format() != format {
            return Err(AudioGraphError::InvalidParameter("stale render format").into());
        }

        // All fallible checks are complete. Apply targets to the prepared controls
        // before moving them into their final bus, master or auxiliary slots.
        let apply = |name: &str, m: &mut BusMix| {
            if same {
                m.effects.configure(graph.effects(name), format, || None);
            }
            m.settings.volume = source.node_defaults(name).0;
            m.apply_gain(Some(if same {
                Duration::from_millis(10)
            } else {
                Duration::ZERO
            }));
        };
        if same {
            apply("master", &mut self.master);
            for (id, bus) in &mut self.buses {
                apply(id.as_str(), &mut bus.mix);
            }
            if let Some(g) = &mut self.graph {
                for (id, aux) in &mut g.auxes {
                    apply(id.as_str(), aux);
                }
            }
        } else {
            for (id, mix) in &mut controls {
                apply(id.as_str(), mix);
            }
        }
        if let Some((_, active)) = &mut prepared {
            self.buses.retain(|id, bus| {
                let keep = slots.contains_key(id.as_str());
                if !keep {
                    bus.binding.store(false, Ordering::Release);
                }
                keep
            });
            for (name, node) in graph.names.iter().zip(&mut active.nodes) {
                let Some(index) = node.slot else { continue };
                let def = source.buses.iter().find(|b| &b.name == name).unwrap();
                let parent_index = slots.get(&def.parent).copied();
                let parent = AudioBusId::new(def.parent.clone());
                let (tap, send_routes) = self.sends.bus_routes(index, parent_index).unzip();
                let mix = controls.remove(name.as_str()).unwrap();
                if let Some(bus) = self.buses.get_mut(name.as_str()) {
                    bus.parent = parent;
                    bus.mix = mix;
                    bus.send_routes = send_routes;
                } else {
                    let pause = PauseGate::new(self.paused.clone(), self.clock.clone(), None);
                    let voices = VoiceSlots::new(
                        self.render.0.clone(),
                        self.pool.clone(),
                        index,
                        pause,
                        true,
                        tap.as_ref().map(|t| t.voice_bus(&budget)),
                    );
                    self.buses.insert(
                        AudioBusId::new(name.clone()),
                        AudioBus {
                            binding: node.binding.clone(),
                            authored: runtime_bus.as_ref().is_none_or(|id| id.as_str() != name),
                            mix,
                            parent,
                            voices,
                            index,
                            send_routes,
                        },
                    );
                }
                node.fader.send_tap = tap;
            }
            self.sends.set_active_buses(count, &used);
            self.active.store(count, Ordering::Release);
            self.master = controls.remove("master").unwrap();
            self.refresh_routes_with_pool(&mut admission);
        }
        self.sends.commit(sends, source, &mut self.buses, format);
        self.master_limiter.set_settings(profile.settings());
        self.profile = profile;
        self.configure_admission(source, &mut admission);
        if let Some((updates, active)) = prepared {
            let generation = self.graph.as_ref().map_or(1, |g| g.generation + 1);
            self.graph = Some(GraphControls {
                latency_frames: plan.latency_frames,
                exchange,
                bytes: plan.dsp_bytes,
                graph,
                format,
                updates,
                reductions,
                detectors,
                auxes: controls,
                generation,
            });
            self.graph_sender.publish(active);
            let _ = self.dry.exchange.compare_exchange(
                RUNNING,
                RELEASE,
                Ordering::AcqRel,
                Ordering::Acquire,
            );
            render.publish_plan();
        } else {
            let g = self.graph.as_mut().unwrap();
            g.graph = graph;
            g.updates.publish(Box::new(RouteUpdate(params)));
        }
        Ok(())
    }
    pub fn graph_generation(&self) -> u64 {
        self.graph.as_ref().map_or(0, |g| g.generation)
    }
    /// Lookup key for the current graph's explicit sidechain. A new graph invalidates it.
    pub fn sidechain_target_id(&self, detector: &str, target: &str) -> Option<u64> {
        let controls = self.graph.as_ref()?;
        let index = controls
            .graph
            .source
            .sidechains
            .iter()
            .position(|s| s.detector == detector && s.target == target)?;
        // Reserve the upper half of the ID space for graph telemetry.
        Some((1_u64 << 63) | (controls.generation << 16) | index as u64)
    }
    pub(crate) fn sidechain_why(&self, event_id: u64) -> Option<crate::AudioWhyDecision> {
        let controls = self.graph.as_ref()?;
        let index = (event_id & 0xffff) as usize;
        let def = controls.graph.source.sidechains.get(index)?;
        if self.sidechain_target_id(&def.detector, &def.target)? != event_id {
            return None;
        }
        let sample = controls.detectors[index].load(Ordering::Acquire);
        let gain = f32::from_bits(sample as u32);
        if sample == 0 || gain >= 1. {
            return None;
        }
        let db = |v: f32| 20. * v.max(1e-8).log10();
        let frames = |ms: f32| (ms * controls.format.sample_rate() as f32 / 1000.).round() as u32;
        let key = |name: &str| {
            self.buses
                .get(name)
                .map(|b| crate::AudioBusKey(b.index as u16))
        };
        Some(crate::AudioWhyDecision::SidechainActive {
            event_id,
            bus_id: key(&def.target)?,
            sidechain_bus_id: key(&def.detector)?,
            threshold_db: def.threshold_db,
            detector_db: db(f32::from_bits((sample >> 32) as u32)),
            gain_reduction_db: -db(gain),
            attack_frames: frames(def.attack_ms),
            release_frames: frames(def.release_ms),
        })
    }
    pub fn sidechain_gain(&self, name: &str) -> Option<f32> {
        Some(f32::from_bits(
            self.graph
                .as_ref()?
                .reductions
                .get(name)?
                .load(Ordering::Relaxed),
        ))
    }
    pub(super) fn sync_graph(&mut self) -> Result<(), AudioError> {
        if self.pending_graph.is_some() {
            self.reap_dsp();
            return self.poll_graph_release();
        }
        // A claimed dry release cannot be cancelled. If its receipt arrived
        // after timeout, rebuild the last committed controls just like a retired DAG.
        let rebuild = match &self.graph {
            Some(g) => {
                g.format != self.master.effects.budget().format()
                    || g.exchange.load(Ordering::Acquire) == RELEASED
            }
            None => self.dry.exchange.load(Ordering::Acquire) == RELEASED,
        };
        if rebuild {
            self.install_graph(AudioMixGraph::compile(&self.live_source())?)?;
        }
        Ok(())
    }
    /// Tweens the named snapshot's sparse overrides on the render clock. Checks that every
    /// referenced control exists and each targeted insert matches the mix before sending updates.
    pub fn transition_to_snapshot(
        &mut self,
        mix: &AudioMixAsset,
        snapshot_name: &str,
        duration: Duration,
    ) -> Result<(), AudioError> {
        let snapshot = mix
            .snapshot(snapshot_name)
            .ok_or_else(|| AudioError::UnknownSnapshot(snapshot_name.to_owned()))?;
        self.apply_snapshot(mix, snapshot, duration)
    }
    pub(super) fn apply_snapshot(
        &mut self,
        mix: &AudioMixAsset,
        snapshot: &AudioMixSnapshot,
        duration: Duration,
    ) -> Result<(), AudioError> {
        self.check_snapshot_targets(mix, snapshot)?;
        let transition = tween(duration);

        for (name, target) in &snapshot.buses {
            let id = AudioBusId::new(name.clone());
            let bus = self.mix_mut(&id)?;
            if let Some(volume) = target.volume {
                bus.settings.volume = volume;
            }
            if let Some(muted) = target.muted {
                bus.settings.muted = muted;
            }
            if target.volume.is_some() || target.muted.is_some() {
                bus.apply_gain(Some(duration));
            }
            for (&index, effect) in &target.effects {
                if let Some(hz) = effect.cutoff_hz {
                    self.set_filter_cutoff(&id, index as usize, hz, duration)?;
                }
                self.effect_control(&id, usize::from(index))?.set_mix(
                    effect.mix,
                    effect.bypassed,
                    transition,
                );
            }
            for (send, &level) in &target.send_levels {
                self.set_bus_send_level(&id, &AudioSendId::new(send.clone()), level, duration)?;
            }
        }
        if let Some(enabled) = snapshot.master_limiter_enabled {
            self.master_limiter.set_enabled(enabled, transition);
        }
        Ok(())
    }

    pub(super) fn check_snapshot_targets(
        &self,
        asset: &AudioMixAsset,
        snapshot: &AudioMixSnapshot,
    ) -> Result<(), AudioError> {
        if snapshot.master_limiter_enabled.is_some() && self.master_limiter.settings().is_none() {
            return Err(AudioError::MissingMasterLimiter);
        }
        for (name, target) in &snapshot.buses {
            let bus = AudioBusId::new(name.clone());
            let mix = self.mix(&bus)?;
            if !target.effects.is_empty() {
                let expected = asset.source().node_defaults(name).1;
                for &index in target.effects.keys() {
                    let index = usize::from(index);
                    let control = mix.effects.controls.get(index).ok_or_else(|| {
                        AudioError::UnknownBusEffect {
                            bus: bus.clone(),
                            index,
                        }
                    })?;
                    if !expected
                        .get(index)
                        .is_some_and(|config| config.same_layout(control.config()))
                    {
                        return Err(AudioError::BusEffectLayoutMismatch { bus, index });
                    }
                }
            }
            for send in target.send_levels.keys() {
                self.sends.route(&AudioSendId::new(send.clone()))?;
            }
        }
        Ok(())
    }
}

// A callback which claimed RELEASE owns the old plan until RELEASED. Leave the
// exchange intact on timeout so a late receipt can still be reaped on retry.
#[test]
fn claimed_graph_release_is_bounded_and_accepts_late_receipt() {
    let mut mixer = AudioMixer::mock().unwrap();
    let ack = mixer.dry.exchange.clone();
    ack.store(RELEASING, Ordering::Release);
    let graph = || AudioMixGraph::compile(&crate::AudioMixSource::default()).unwrap();
    assert!(matches!(
        mixer.install_graph(graph()),
        Err(AudioError::GraphReleaseTimeout)
    ));
    assert_eq!(ack.load(Ordering::Acquire), RELEASING);
    ack.store(RELEASED, Ordering::Release);
    mixer.install_graph(graph()).unwrap();
    assert_eq!(mixer.graph_generation(), 1);
}

#[test]
fn rejected_send_plan_preserves_live_bindings_and_control_targets() {
    let mut m = AudioMixer::mock_with_send_pool(SendPoolConfig { capacity: 0 }).unwrap();
    let mut source = crate::AudioMixSource::default();
    source.buses.push(AudioBusDef {
        name: "old".into(),
        ..Default::default()
    });
    m.install_graph(AudioMixGraph::compile(&source).unwrap())
        .unwrap();
    let binding = m.buses["old"].binding.clone();
    let count = m.active.load(Ordering::Acquire);
    let generation = m.graph_generation();
    let master = m.master.settings.volume;
    source.master.volume = 0.25;
    source.buses.last_mut().unwrap().name = "new".into();
    source.reverb_sends.push(crate::ReverbSendDef {
        name: "room".into(),
        config: Default::default(),
    });
    let graph = AudioMixGraph::compile(&source).unwrap();
    let format = m.master.effects.budget().format();
    let plan = graph.prepare(format.sample_rate()).unwrap();
    assert!(matches!(
        m.publish_graph(graph, plan, format, false, false, None),
        Err(AudioError::SendTrackCapacity)
    ));
    assert_eq!(m.graph_generation(), generation);
    assert_eq!(m.master.settings.volume, master);
    assert!(binding.load(Ordering::Acquire));
    assert!(Arc::ptr_eq(&m.buses["old"].binding, &binding));
    assert!(!m.buses.contains_key("new"));
    assert_eq!(m.active.load(Ordering::Acquire), count);
}
