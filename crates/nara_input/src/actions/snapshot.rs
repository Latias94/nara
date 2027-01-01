use super::*;

impl ActionState {
    pub(crate) fn recorded(&self) -> RecordedActions {
        RecordedActions {
            held: self
                .held
                .iter()
                .filter(|(_, held)| held.visible)
                .map(|(key, held)| {
                    (
                        key.seat,
                        key.action.clone(),
                        key.context.clone(),
                        held.value,
                    )
                })
                .collect(),
            progress: self
                .held
                .iter()
                .filter(|(_, held)| held.progress > 0.0)
                .map(|(key, held)| {
                    (
                        key.seat,
                        key.action.clone(),
                        key.context.clone(),
                        held.progress,
                    )
                })
                .collect(),
            edges: self.edges.frame.clone(),
            buffer_discards: self.buffer_discards.clone(),
            ..RecordedActions::default()
        }
    }

    pub(crate) fn load_recorded(&mut self, actions: &RecordedActions) {
        self.restored = true;
        self.buffer_discards.clone_from(&actions.buffer_discards);
        self.held.clear();
        self.held
            .extend(actions.held.iter().map(|(seat, action, context, value)| {
                let key = ActionKey {
                    seat: *seat,
                    action: action.clone(),
                    context: context.clone(),
                };
                (
                    key,
                    HeldAction {
                        visible: true,
                        ..HeldAction::recorded(*value)
                    },
                )
            }));
        for (seat, action, context, progress) in &actions.progress {
            let key = ActionKey {
                seat: *seat,
                action: action.clone(),
                context: context.clone(),
            };
            self.held
                .entry(key)
                .or_insert_with(|| HeldAction::recorded(ActionValue::released()))
                .progress = *progress;
        }
        self.clear_edges();
        for edge in &actions.edges {
            self.edges.push(edge.clone());
        }
    }

    #[cfg(feature = "replay")]
    pub(crate) fn load_live_snapshot(&mut self, actions: &RecordedActions) {
        self.load_recorded(actions);
        let pending = self.edges.pending.insert(PendingFixedInput::default());
        pending
            .buffer_discards
            .extend(actions.buffer_discards.iter().copied());
        for edge in &actions.edges {
            pending.push(PendingEvent::Edge(edge.clone()));
        }
    }

    pub(crate) fn track_fixed_input(&mut self, live: bool) {
        self.restored = false;
        self.buffer_discards.clear();
        if live {
            self.edges.pending.get_or_insert_default();
        } else {
            self.edges.pending = None;
        }
    }

    pub(crate) fn clear_fixed_relative(&mut self, window: crate::InputWindowId, seat: InputSeatId) {
        if let Some(pending) = &mut self.edges.pending {
            pending.events.retain(|event| !matches!(event, PendingEvent::Relative { key, control, .. } if (control.window, key.seat) == (window, seat)));
            pending.relative_tail_open = false;
        }
    }

    pub(crate) fn take_fixed_input(&mut self) -> Option<Arc<RecordedActions>> {
        let pending = self.edges.pending.get_or_insert_default();
        if pending.overflowed {
            *pending = PendingFixedInput::default();
            return None;
        }
        if pending.events.is_empty() && pending.buffer_discards.is_empty() {
            return self.steady_fixed_input();
        }
        let mut edges = Vec::new();
        let events = std::mem::take(&mut pending.events);
        let buffer_discards = std::mem::take(&mut pending.buffer_discards)
            .into_iter()
            .collect();
        pending.relative_tail_open = false;
        let mut actions = BTreeMap::new();
        let mut continuous = Vec::new();
        for (key, held) in &self.held {
            let (totals, scripted_visible) = held.fixed_totals();
            if totals.is_visible() || scripted_visible {
                continuous.push((
                    key.seat,
                    key.action.clone(),
                    key.context.clone(),
                    totals.value(held.value.kind()),
                ));
            }
            actions.insert(key.clone(), (held.value.kind(), totals, scripted_visible));
        }
        // Restore the continuous sums from before the first event for each action.
        // Keep hold progress from the end of the tick.
        for event in events.iter().rev() {
            if let PendingEvent::Continuous {
                key, kind, before, ..
            } = event
            {
                let (kind_at_start, totals, _) = actions
                    .entry(key.clone())
                    .or_insert_with(|| (*kind, ActionTotals::default(), false));
                *kind_at_start = *kind;
                totals.sum = before.sum;
                totals.active = before.active;
            }
        }
        let mut relative = RelativeTotals::default();
        let mut look: BTreeMap<(ActionKey, crate::VirtualControlId, crate::TouchKey), Motion> =
            BTreeMap::new();
        for event in &events {
            let (key, value, binding) = match event {
                #[cfg(feature = "replay")]
                PendingEvent::Edge(edge) => {
                    edges.push(edge.clone());
                    continue;
                }
                PendingEvent::Continuous {
                    key,
                    kind,
                    before,
                    after,
                    binding,
                } => {
                    let (current_kind, totals, _) =
                        actions.get_mut(key).expect("continuous baseline");
                    let previous = totals.value(*current_kind);
                    *current_kind = *kind;
                    totals.replace_totals(*before, *after);
                    record(&mut edges, key, previous, totals.value(*kind), *binding);
                    continue;
                }
                PendingEvent::Relative {
                    key,
                    control,
                    binding,
                    delta,
                } => {
                    let (prior, next) = relative.accumulate(key, *control, binding, *delta);
                    let (kind, totals, _) = actions
                        .entry(key.clone())
                        .or_insert_with(|| (next.kind(), ActionTotals::default(), false));
                    let before = totals.value(*kind);
                    totals.replace(prior, next);
                    record(
                        &mut edges,
                        key,
                        before,
                        totals.value(*kind),
                        Some(control.binding),
                    );
                    continue;
                }
                PendingEvent::Look {
                    key,
                    control,
                    touch,
                    delta,
                } => {
                    let entry = look
                        .entry((key.clone(), *control, *touch))
                        .or_insert(Motion::ZERO);
                    let prior = *entry;
                    *entry += *delta;
                    let next = *entry;
                    let (kind, totals, _) = actions.entry(key.clone()).or_insert_with(|| {
                        (ActionValueKind::Axis2d, ActionTotals::default(), false)
                    });
                    let before = totals.value(*kind);
                    totals.replace_look(prior, next);
                    record(&mut edges, key, before, totals.value(*kind), None);
                    continue;
                }
                PendingEvent::Pulse {
                    key,
                    value,
                    binding,
                    ..
                } => (key, *value, *binding),
            };
            let (kind, totals, _) = actions
                .entry(key.clone())
                .or_insert_with(|| (value.kind(), ActionTotals::default(), false));
            let before = totals.value(*kind);
            totals.add(value, 0.0);
            record(&mut edges, key, before, totals.value(*kind), binding);
        }
        let mut snapshot = RecordedActions {
            edges,
            buffer_discards,
            ..RecordedActions::default()
        };
        for (key, (kind, totals, scripted_visible)) in actions {
            if totals.progress > 0.0 {
                snapshot.progress.push((
                    key.seat,
                    key.action.clone(),
                    key.context.clone(),
                    totals.progress,
                ));
            }
            if totals.is_visible() || scripted_visible {
                snapshot
                    .held
                    .push((key.seat, key.action, key.context, totals.value(kind)));
            }
        }
        snapshot.continuous = (continuous != snapshot.held).then_some(continuous);
        if !snapshot.within_limits() {
            if let Some(pending) = &mut self.edges.pending {
                *pending = PendingFixedInput::default();
            }
            return None;
        }
        Some(Arc::new(snapshot))
    }

    fn steady_fixed_input(&mut self) -> Option<Arc<RecordedActions>> {
        let held = || {
            self.held.iter().filter_map(|(key, held)| {
                let (totals, scripted_visible) = held.fixed_totals();
                (totals.is_visible() || scripted_visible).then(|| {
                    (
                        key.seat,
                        &key.action,
                        &key.context,
                        totals.value(held.value.kind()),
                    )
                })
            })
        };
        let progress = || {
            self.held.iter().filter_map(|(key, held)| {
                let (totals, _) = held.fixed_totals();
                (totals.progress > 0.0).then_some((
                    key.seat,
                    &key.action,
                    &key.context,
                    totals.progress,
                ))
            })
        };
        if let Some(cached) = &self.edges.steady
            && held().eq(cached
                .held
                .iter()
                .map(|(seat, action, context, value)| (*seat, action, context, *value)))
            && progress().eq(cached
                .progress
                .iter()
                .map(|(seat, action, context, value)| (*seat, action, context, *value)))
        {
            return Some(Arc::clone(cached));
        }
        let snapshot = RecordedActions {
            held: held()
                .map(|(seat, action, context, value)| {
                    (seat, action.clone(), context.clone(), value)
                })
                .collect(),
            progress: progress()
                .map(|(seat, action, context, value)| {
                    (seat, action.clone(), context.clone(), value)
                })
                .collect(),
            ..RecordedActions::default()
        };
        if !snapshot.within_limits() {
            return None;
        }
        Some(Arc::clone(self.edges.steady.insert(Arc::new(snapshot))))
    }
}

type RelativeSources<'a> = Vec<(&'a ActionBinding, Motion)>;

#[derive(Default)]
struct RelativeTotals<'a>(BTreeMap<(&'a ActionKey, Control), RelativeSources<'a>>);

impl<'a> RelativeTotals<'a> {
    fn accumulate(
        &mut self,
        key: &'a ActionKey,
        control: Control,
        binding: &'a ActionBinding,
        delta: Motion,
    ) -> (ActionValue, ActionValue) {
        let sources = self.0.entry((key, control)).or_default();
        let index = sources
            .iter()
            .position(|(source, _)| *source == binding)
            .unwrap_or_else(|| {
                sources.push((binding, Motion::ZERO));
                sources.len() - 1
            });
        let total = &mut sources[index].1;
        let prior = relative_value(control, binding, *total);
        *total += delta;
        let next = relative_value(control, binding, *total);
        (prior, next)
    }
}
