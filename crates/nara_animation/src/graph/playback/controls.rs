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
            graph,
            clock: SimClock::Fixed,
            parameters: BTreeMap::new(),
            navigation: BTreeMap::new(),
            next_request: 0,
            marker_threshold: 0.5,
            marker_overlays: HashMap::new(),
            playing: true,
            sampling: false,
            runtime: None,
            candidate: None,
            snapshot: Snapshot::new(),
            dead_blend: None,
            hot_reload_blend_duration: Duration::from_millis(150),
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
        self.candidate = None;
        self.snapshot = Snapshot::new();
        self.dead_blend = None;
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
        self.request_state(machine_path(machine), state, duration)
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
        self.request_state(path.iter().copied(), state, duration)
    }

    fn request_state<'a>(
        &mut self,
        path: impl Iterator<Item = &'a str>,
        state: &str,
        duration: Duration,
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
        self.navigation.insert(
            machine,
            StateRequest {
                id: self.next_request,
                state: state.to_owned(),
                duration,
            },
        );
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
        self.hot_reload_blend_duration = duration;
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
