use super::*;

fn machine_path(path: &str) -> impl Iterator<Item = &str> {
    let mut segments = path.split('/');
    if path == "root" || path.starts_with("root/") {
        segments.next();
    }
    segments
}

impl AnimationGraphPlayer {
    #[must_use]
    pub fn new(graph: Handle<AnimationGraph>) -> Self {
        Self {
            presentation: GraphPresentation::default(),
            graph,
            clock: SimClock::Fixed,
            parameters: BTreeMap::new(),
            navigation: BTreeMap::new(),
            next_request: 0,
            marker_threshold: 0.5,
            marker_overlays: HashMap::new(),
            notify_config_rev: 0,
            notify_windows: HashMap::new(),
            #[cfg(feature = "skeletal-3d")]
            skeletal_notify_windows: HashMap::new(),
            active_notify_windows: BTreeMap::new(),
            sync_group_bindings: BTreeMap::new(),
            sync_groups: BTreeMap::new(),
            single_cut_transitions: false,
            #[cfg(feature = "skeletal-3d")]
            skeletal_scalars: Vec::new(),
            playing: true,
            sampling: false,
            runtime: None,
            candidate: None,
            bindings: Bindings::new(),
            held_fields: Vec::new(),
            error: None,
        }
    }

    #[must_use]
    pub const fn graph(&self) -> Handle<AnimationGraph> {
        self.graph
    }

    /// Starts another graph with its authored parameter defaults.
    pub fn play(&mut self, graph: Handle<AnimationGraph>) {
        self.graph = graph;
        self.parameters.clear();
        self.restart();
    }

    /// Starts from the initial state, keeping overrides and armed triggers.
    pub fn restart(&mut self) {
        self.runtime = None;
        self.navigation.clear();
        self.presentation.request_halflives.clear();
        self.candidate = None;
        self.presentation.snapshot = Snapshot::new();
        self.presentation.dead_blend = None;
        self.active_notify_windows.clear();
        self.sync_groups.clear();
        self.presentation.uro_tick = 0;
        self.presentation.uro_skipped_pose_evals = 0;
        self.presentation.uro_accumulated_delta = Duration::ZERO;
        self.presentation.pending_inertialize_cut = None;
        self.presentation.inertializer.reset();
        #[cfg(feature = "skeletal-3d")]
        self.skeletal_scalars.clear();
        self.playing = true;
        self.sampling = false;
        self.error = None;
    }

    pub fn is_playing(&self) -> bool {
        self.playing
    }

    pub fn pause(&mut self) {
        self.playing = false;
    }

    pub fn resume(&mut self) {
        self.playing = true;
    }

    /// Overrides a parameter or arms a trigger. Before the graph first evaluates, name and
    /// type are checked when it becomes resident. Use `clear_parameter` to restore the default.
    pub fn set_parameter(
        &mut self,
        name: impl AsRef<str>,
        value: AnimParam,
    ) -> Result<(), AnimationGraphError> {
        let name = name.as_ref();
        if name.is_empty() || !value.is_finite() {
            return Err(AnimationGraphError::ParameterValue(name.to_owned()));
        }
        if let Some(runtime) = &self.runtime {
            runtime.asset.graph.0.parameter(name, value)?;
        }
        if let Some(previous) = self.parameters.get_mut(name) {
            *previous = value;
        } else {
            self.parameters.insert(name.to_owned(), value);
        }
        Ok(())
    }

    pub fn clear_parameter(&mut self, name: &str) {
        self.parameters.remove(name);
    }

    pub fn trigger_param(&mut self, name: impl AsRef<str>) -> Result<(), AnimationGraphError> {
        self.set_parameter(name, AnimParam::Trigger)
    }

    /// Inspects a resident machine. Use `root` for the base machine and state paths such as
    /// `Combat/Melee` for machines nested in those states. Layer nodes expose their base input.
    #[must_use]
    pub fn machine(&self, name: &str) -> Option<AnimationMachine<'_>> {
        self.inspect_machine(machine_path(name))
    }

    /// Each segment is a literal state name, including any `/` or `root`. `&[]` selects the root.
    #[must_use]
    pub fn machine_segments(&self, path: &[&str]) -> Option<AnimationMachine<'_>> {
        self.inspect_machine(path.iter().copied())
    }

    fn inspect_machine<'a>(
        &self,
        path: impl Iterator<Item = &'a str>,
    ) -> Option<AnimationMachine<'_>> {
        let runtime = self.runtime.as_ref()?;
        let (slot, machine) = runtime.asset.graph.0.machine_at(path)?;
        let state = match &runtime.nodes[slot] {
            NodeState::Machine(state) => Some(state),
            _ => None,
        };
        Some(AnimationMachine { machine, state })
    }

    /// Requests a cut to a state the next time the machine samples successfully.
    pub fn travel_state(&mut self, machine: &str, state: &str) -> Result<(), AnimationGraphError> {
        self.cross_fade_state(machine, state, Duration::ZERO)
    }

    /// Requests a transition by name. The most recent request for a machine takes precedence.
    /// An inactive nested machine retains its request until it samples. The current state is a no-op.
    pub fn cross_fade_state(
        &mut self,
        machine: &str,
        state: &str,
        duration: Duration,
    ) -> Result<(), AnimationGraphError> {
        self.request_state(machine_path(machine), state, duration, None)
    }

    /// Requests a cut using literal state names as in [`Self::machine_segments`].
    pub fn travel_state_segments(
        &mut self,
        path: &[&str],
        state: &str,
    ) -> Result<(), AnimationGraphError> {
        self.cross_fade_state_segments(path, state, Duration::ZERO)
    }

    /// Requests a blend using literal state names as in [`Self::machine_segments`].
    pub fn cross_fade_state_segments(
        &mut self,
        path: &[&str],
        state: &str,
        duration: Duration,
    ) -> Result<(), AnimationGraphError> {
        self.request_state(path.iter().copied(), state, duration, None)
    }

    /// Requests a single-cut `afterpose` inertialized transition to `state` with spring
    /// half-life `halflife_secs`. Evaluates only the destination state after the cut.
    pub fn inertialize_state(
        &mut self,
        machine: &str,
        state: &str,
        halflife_secs: f32,
    ) -> Result<(), AnimationGraphError> {
        if !(halflife_secs.is_finite() && halflife_secs > 0.0) {
            return Err(AnimationGraphError::InvalidInertializeHalflife);
        }
        self.request_state(
            machine_path(machine),
            state,
            Duration::ZERO,
            Some(halflife_secs),
        )
    }

    /// Requests a single-cut `afterpose` inertialized transition using literal state names.
    pub fn inertialize_state_segments(
        &mut self,
        path: &[&str],
        state: &str,
        halflife_secs: f32,
    ) -> Result<(), AnimationGraphError> {
        if !(halflife_secs.is_finite() && halflife_secs > 0.0) {
            return Err(AnimationGraphError::InvalidInertializeHalflife);
        }
        self.request_state(
            path.iter().copied(),
            state,
            Duration::ZERO,
            Some(halflife_secs),
        )
    }

    /// Configures whether state-machine transitions use dual-sample crossfades or single-cut
    /// `afterpose` spring inertialization.
    pub fn set_transition_blend_mode(
        &mut self,
        mode: TransitionBlendMode,
    ) -> Result<(), AnimationGraphError> {
        self.single_cut_transitions = match mode {
            TransitionBlendMode::CrossFade => false,
            TransitionBlendMode::Inertialize { halflife_secs } => {
                if !(halflife_secs.is_finite() && halflife_secs > 0.0) {
                    return Err(AnimationGraphError::InvalidInertializeHalflife);
                }
                self.presentation.transition_halflife = halflife_secs;
                true
            }
        };
        Ok(())
    }

    #[must_use]
    pub const fn transition_blend_mode(&self) -> TransitionBlendMode {
        if self.single_cut_transitions {
            TransitionBlendMode::Inertialize {
                halflife_secs: self.presentation.transition_halflife,
            }
        } else {
            TransitionBlendMode::CrossFade
        }
    }

    /// Whether an `afterpose` spring inertialization offset is currently decaying.
    #[must_use]
    pub fn is_inertializing(&self) -> bool {
        self.presentation.inertializer.is_active()
    }

    fn check_window_count(&self, added: usize, replaced: usize) -> Result<(), AnimationGraphError> {
        let count = self
            .notify_windows
            .values()
            .map(|v| v.1.len())
            .sum::<usize>();
        #[cfg(feature = "skeletal-3d")]
        let count = count
            + self
                .skeletal_notify_windows
                .values()
                .map(|v| v.1.len())
                .sum::<usize>();
        if added > 4096 - (count - replaced) {
            return Err(AnimationGraphError::NotifyBudgetExceeded);
        }
        Ok(())
    }
    /// Registers rollback-safe Anim Notify State windows (`Begin` / `Tick` / `End`) on a property clip.
    pub fn set_notify_windows(
        &mut self,
        clip: Handle<PropertyAnimationClip>,
        windows: Vec<AnimNotifyStateWindow>,
    ) -> Result<(), AnimationGraphError> {
        self.check_window_count(
            windows.len(),
            self.notify_windows.get(&clip).map_or(0, |v| v.1.len()),
        )?;
        validate_notify_windows(windows.as_slice())?;
        self.notify_config_rev = self.notify_config_rev.wrapping_add(1);
        if windows.is_empty() {
            self.notify_windows.remove(&clip);
        } else {
            self.notify_windows
                .insert(clip, (self.notify_config_rev, windows));
        }
        Ok(())
    }

    /// Registers rollback-safe Anim Notify State windows (`Begin` / `Tick` / `End`) on a `PCLIP` skeletal clip.
    #[cfg(feature = "skeletal-3d")]
    pub fn set_skeletal_notify_windows(
        &mut self,
        clip: Handle<crate::SkeletalClipAsset>,
        windows: Vec<AnimNotifyStateWindow>,
    ) -> Result<(), AnimationGraphError> {
        self.check_window_count(
            windows.len(),
            self.skeletal_notify_windows
                .get(&clip)
                .map_or(0, |v| v.1.len()),
        )?;
        validate_notify_windows(windows.as_slice())?;
        self.notify_config_rev = self.notify_config_rev.wrapping_add(1);
        if windows.is_empty() {
            self.skeletal_notify_windows.remove(&clip);
        } else {
            self.skeletal_notify_windows
                .insert(clip, (self.notify_config_rev, windows));
        }
        Ok(())
    }

    /// Configures Update Rate Optimization (URO) for presentation sampling.
    /// Fixed clocks keep evaluating gameplay transforms and root motion every tick.
    pub fn set_update_cadence(&mut self, cadence: AnimationUpdateCadence) {
        self.presentation.update_cadence = AnimationUpdateCadence {
            eval_interval: cadence.eval_interval.max(1),
            phase_offset: cadence.phase_offset,
            offscreen: cadence.offscreen,
        };
    }

    #[must_use]
    pub const fn update_cadence(&self) -> AnimationUpdateCadence {
        self.presentation.update_cadence
    }

    /// Most recent presentation sample. Fixed gameplay reads ECS components instead.
    pub fn presented_property(
        &self,
        entity: Entity,
        component: &str,
        path: &str,
    ) -> Option<&KeyframeValue> {
        self.presentation.snapshot.samples().find_map(|(i, v)| {
            let f = self.bindings.field(&self.bindings, i);
            (f.target == entity && f.component.as_str() == component && f.path.to_string() == path)
                .then_some(v)
        })
    }
    /// Display-only skeletal locals. Absent until the first visible sample after restore.
    #[cfg(feature = "skeletal-3d")]
    pub fn presented_locals(&self) -> Option<&[afterpose::Transform]> {
        self.presentation.inertializer.presented_locals()
    }

    /// Number of presentation ticks since the last restart or restore.
    #[must_use]
    pub const fn uro_tick(&self) -> u64 {
        self.presentation.uro_tick
    }

    /// Number of ticks where presentation sampling was skipped by URO.
    #[must_use]
    pub const fn uro_skipped_pose_evals(&self) -> u64 {
        self.presentation.uro_skipped_pose_evals
    }

    /// Binds a state's blend space or clip node to a named phase-aligned sync group at runtime.
    /// `path` selects the state machine (`&[]` for root) followed by the state name as the last segment.
    pub fn bind_sync_group(
        &mut self,
        state_path: &[&str],
        group: impl Into<String>,
        role: crate::graph::SyncGroupRole,
    ) -> Result<(), AnimationGraphError> {
        let group = group.into();
        if group.is_empty() || group.len() > MAX_NAME_BYTES {
            return Err(AnimationGraphError::InvalidSyncGroup(
                "sync group name must be nonempty and bounded",
            ));
        }
        let mut key = Vec::with_capacity(state_path.len());
        for &segment in state_path {
            if segment.is_empty() || segment.len() > MAX_NAME_BYTES {
                return Err(AnimationGraphError::InvalidSyncGroup(
                    "sync group state path segment must be nonempty and bounded",
                ));
            }
            key.push(segment.to_owned());
        }
        self.sync_group_bindings
            .insert(key, SyncGroupBinding::new(group, role));
        Ok(())
    }

    /// Binds the root blend space or clip node to a named sync group at runtime.
    pub fn bind_root_sync_group(
        &mut self,
        group: impl Into<String>,
        role: crate::graph::SyncGroupRole,
    ) -> Result<(), AnimationGraphError> {
        self.bind_sync_group(&[], group, role)
    }

    /// Removes a runtime sync-group binding added via [`Self::bind_sync_group`].
    pub fn clear_sync_group(&mut self, state_path: &[&str]) {
        let key: Vec<String> = state_path.iter().map(|s| (*s).to_owned()).collect();
        self.sync_group_bindings.remove(&key);
    }

    /// Returns the last committed normalized phase in `[0.0, 1.0)` for `group`.
    #[must_use]
    pub fn sync_group_phase(&self, group: &str) -> Option<f64> {
        self.sync_groups.get(group).map(|state| state.phase)
    }

    /// Returns the accumulated cycle count for `group`.
    #[must_use]
    pub fn sync_group_cycles(&self, group: &str) -> Option<f64> {
        self.sync_groups.get(group).map(|state| state.cycles)
    }

    /// Latest sampled Section `[6]` scalar / morph weights from active `PCLIP` skeletal clips.
    #[cfg(feature = "skeletal-3d")]
    #[must_use]
    pub fn skeletal_scalars(&self) -> &[f32] {
        &self.skeletal_scalars
    }

    fn request_state<'a>(
        &mut self,
        path: impl Iterator<Item = &'a str>,
        state: &str,
        duration: Duration,
        inertialize_halflife: Option<f32>,
    ) -> Result<(), AnimationGraphError> {
        let mut machine = Vec::new();
        for segment in path {
            if segment.is_empty() || segment.len() > MAX_NAME_BYTES || machine.len() == MAX_NODES {
                return Err(AnimationGraphError::InvalidGraph(
                    "invalid state machine path",
                ));
            }
            machine.push(segment.to_owned());
        }
        if state.is_empty() || state.len() > MAX_NAME_BYTES {
            return Err(AnimationGraphError::InvalidStateName(state.to_owned()));
        }
        if let Some(runtime) = &self.runtime {
            runtime.asset.graph.0.navigation_target(&machine, state)?;
        }
        if self.navigation.len() == MAX_NODES && !self.navigation.contains_key(&machine) {
            return Err(AnimationGraphError::TransitionLimit);
        }
        self.next_request = self.next_request.wrapping_add(1);
        let replaced = self.navigation.insert(
            machine,
            StateRequest {
                id: self.next_request,
                state: state.to_owned(),
                duration,
            },
        );
        if let Some(old) = replaced {
            self.presentation.request_halflives.remove(&old.id);
        }
        if let Some(halflife) = inertialize_halflife {
            debug_assert!(duration.is_zero());
            self.presentation
                .request_halflives
                .insert(self.next_request, halflife);
        }
        Ok(())
    }

    /// Sets the minimum positive clip influence at the moment a crossed marker is emitted.
    pub fn set_marker_threshold(&mut self, weight: f32) -> Result<(), AnimationGraphError> {
        if !(0.0..=1.0).contains(&weight) {
            return Err(AnimationGraphError::InvalidMarkerThreshold);
        }
        self.marker_threshold = weight;
        Ok(())
    }

    /// Replaces this player's runtime marker track for `clip`. Every activation of that clip
    /// visits the combined tracks on its own clock and with its own play ID. Equal markers
    /// appear once. Markers beyond the resident clip's duration are skipped, including after
    /// reload. Replacing the overlay takes effect on the next sample at the current playhead.
    pub fn set_marker_overlay(
        &mut self,
        clip: Handle<PropertyAnimationClip>,
        mut markers: Vec<PropertyMarker>,
    ) -> Result<(), PropertyAnimationClipError> {
        validate_markers(&mut markers, Duration::from_nanos(u64::MAX))?;
        if markers.is_empty() {
            self.marker_overlays.remove(&clip);
        } else {
            self.marker_overlays.insert(clip, markers);
        }
        Ok(())
    }

    /// Returns the play IDs of the clip nodes with committed samples for this activation.
    /// A graph can play the same clip on several layers at once.
    pub fn clip_play_ids(
        &self,
        clip: Handle<PropertyAnimationClip>,
    ) -> impl Iterator<Item = AnimationPlayId> + '_ {
        self.runtime
            .iter()
            .flat_map(|runtime| &runtime.nodes)
            .filter_map(move |node| match node {
                NodeState::Clip {
                    handle, play_id, ..
                } if *handle == clip => Some(*play_id),
                _ => None,
            })
    }

    /// Sets the duration of the next graph reload's pose offset. Zero applies an immediate cut.
    pub fn set_hot_reload_blend_duration(&mut self, duration: Duration) {
        self.presentation.hot_reload_blend_duration = duration;
    }

    /// The committed state of the root state machine, including its crossfade destination.
    /// Layer nodes expose the state machine of their base input.
    #[must_use]
    pub fn current_state(&self) -> Option<&str> {
        self.machine("root")?.current_state()
    }

    /// Elapsed graph time in the current state reported by [`Self::current_state`].
    #[must_use]
    pub fn state_elapsed(&self) -> Option<Duration> {
        self.machine("root")?.state_elapsed()
    }

    /// Reads the active value for a resident graph parameter. An unarmed trigger returns `None`.
    #[must_use]
    pub fn parameter(&self, name: &str) -> Option<AnimParam> {
        if let Some(value) = self.parameters.get(name) {
            return Some(*value);
        }
        let parameters = self.runtime.as_ref()?.asset.graph.parameters();
        let index = parameters
            .binary_search_by(|parameter| parameter.name.as_str().cmp(name))
            .ok()?;
        let value = parameters[index].default;
        (value != AnimParam::Trigger).then_some(value)
    }

    #[must_use]
    pub const fn error(&self) -> Option<&AnimationGraphError> {
        self.error.as_ref()
    }
}

impl<'a> AnimationMachine<'a> {
    #[must_use]
    pub fn current_state(self) -> Option<&'a str> {
        Some(self.machine.states[self.state?.current].name.as_str())
    }

    #[must_use]
    pub fn state_elapsed(self) -> Option<Duration> {
        Some(self.state?.age)
    }

    pub fn states(self) -> impl Iterator<Item = &'a str> {
        self.machine.states.iter().map(|state| state.name.as_str())
    }
}

fn validate_notify_windows(windows: &[AnimNotifyStateWindow]) -> Result<(), AnimationGraphError> {
    for window in windows {
        if window.name.is_empty() || window.name.len() > MAX_NAME_BYTES {
            return Err(AnimationGraphError::InvalidNotifyWindow(
                "notify window name must be nonempty and bounded",
            ));
        }
        if window.start >= window.end {
            return Err(AnimationGraphError::InvalidNotifyWindow(
                "notify window start must be strictly less than end",
            ));
        }
    }
    Ok(())
}
