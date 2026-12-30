use super::*;

impl Evaluation<'_, '_> {
    #[allow(clippy::too_many_arguments)]
    pub(super) fn advance_notify_windows(
        &mut self,
        slot: usize,
        play_id: AnimationPlayId,
        config_rev: u64,
        windows: &[AnimNotifyStateWindow],
        duration: Duration,
        mode: PropertyPlaybackMode,
        traversal: ClipTraversal,
    ) -> Result<(), EvalError> {
        let ClipTraversal {
            before,
            after,
            span,
            ..
        } = traversal;
        let half = duration.as_nanos().max(1);
        let segments = if mode == PropertyPlaybackMode::Once || duration.is_zero() {
            1
        } else {
            (after.as_nanos() / half).saturating_sub(before.as_nanos() / half) + 1
        };
        let work = segments
            .saturating_mul(windows.len() as u128)
            .saturating_add(self.scratch.active_notify_windows.len() as u128);
        if work.saturating_add(self.scratch.notify_scans as u128)
            > super::super::NOTIFY_SCANS_PER_TICK as u128
        {
            return Err(AnimationGraphError::NotifyBudgetExceeded.into());
        }
        self.scratch.notify_scans += work as usize;

        self.scratch.end_windows(self.entity, span.start, |key, _| {
            key.slot == slot
                && key.play_id_clock == play_id.0 as u8
                && key.play_id_seq == play_id.1
                && (key.config_rev != config_rev || key.window_index >= windows.len())
        });
        if windows.is_empty() {
            return Ok(());
        }
        let final_phase = sample_time(after, duration, mode);
        let visible = |scratch: &TickScratch, time| {
            let weight: f64 = scratch.influences.iter().map(|i| i.at(time)).product();
            weight > 0.0 && weight >= self.marker_threshold
        };
        for (window_index, win) in windows.iter().enumerate() {
            if self.scratch.notify_event_order > super::super::NOTIFY_EVENTS_PER_TICK {
                return Err(AnimationGraphError::NotifyBudgetExceeded.into());
            }
            let key = NotifyWindowKey {
                slot,
                play_id_clock: play_id.0 as u8,
                play_id_seq: play_id.1,
                config_rev,
                window_index,
            };
            self.scratch.visited_notify_keys.insert(key);
            let emit = |scratch: &mut TickScratch, time, phase, clip_time| {
                scratch.queue_notify_state_event(
                    time,
                    AnimNotifyStateEvent {
                        entity: self.entity,
                        clock: self.clock,
                        play_id,
                        name: win.name.clone(),
                        phase,
                        clip_time,
                        normalized_time: notify_normalized_time(clip_time, win.start, win.end),
                    },
                );
            };
            let mut active = self.scratch.active_notify_windows.contains_key(&key);
            let mut crossed = false;
            for (u0, p0, p1, forward) in traversal.segments(duration, mode) {
                let time_at = |position: Duration| {
                    traversal.crossing(
                        u0 + position
                            .abs_diff(p0)
                            .as_nanos()
                            .min(p1.abs_diff(p0).as_nanos()),
                    )
                };
                // Entry is inclusive at start on the forward pass and strictly below end on return.
                let entry = if forward && p0 < win.end && p1 >= win.start {
                    Some(p0.max(win.start))
                } else if !forward && p0 > win.start && p1 < win.end {
                    Some(p0.min(win.end))
                } else {
                    None
                };
                if !active
                    && let Some(at) = entry
                    && visible(self.scratch, time_at(at))
                {
                    emit(self.scratch, time_at(at), AnimNotifyStatePhase::Begin, at);
                    active = true;
                    crossed = true;
                }
                if active
                    && (if forward {
                        p1 >= win.end
                    } else {
                        p1 <= win.start
                    })
                {
                    let exit = if forward { win.end } else { win.start };
                    let at = if forward { exit.max(p0) } else { exit.min(p0) };
                    emit(self.scratch, time_at(at), AnimNotifyStatePhase::End, exit);
                    active = false;
                    crossed = true;
                }
            }
            if active && !visible(self.scratch, span.end) {
                emit(
                    self.scratch,
                    span.end,
                    AnimNotifyStatePhase::End,
                    final_phase.min(win.end),
                );
                active = false;
            }
            if active {
                self.scratch
                    .active_notify_windows
                    .entry(key)
                    .or_insert_with(|| ActiveNotifyWindow {
                        play_id,
                        name: win.name.clone(),
                        start: win.start,
                        end: win.end,
                        last_clip_time: final_phase,
                    })
                    .last_clip_time = final_phase;
                if !crossed {
                    emit(
                        self.scratch,
                        span.end,
                        AnimNotifyStatePhase::Tick,
                        final_phase,
                    );
                }
            } else {
                self.scratch.active_notify_windows.remove(&key);
            }
        }
        Ok(())
    }
}

impl ClipTraversal {
    // Split lazily at half-cycle boundaries. Loop includes phase zero on an exact wrap,
    // whereas PingPong visits the turning point only once.
    fn segments(
        self,
        duration: Duration,
        mode: PropertyPlaybackMode,
    ) -> impl Iterator<Item = (u128, Duration, Duration, bool)> {
        let start = self.before.as_nanos();
        let end = self.after.as_nanos();
        let d = duration.as_nanos().max(1);
        let single = duration.is_zero() || start == end || mode == PropertyPlaybackMode::Once;
        let last = if single {
            start / d
        } else if mode == PropertyPlaybackMode::Loop {
            end / d
        } else {
            end.saturating_sub(1) / d
        };
        (start / d..=last).map(move |i| {
            if single {
                return (
                    start,
                    sample_time(self.before, duration, mode),
                    sample_time(self.after, duration, mode),
                    true,
                );
            }
            let base = i * d;
            let u0 = start.max(base);
            let forward = mode == PropertyPlaybackMode::Loop || i.is_multiple_of(2);
            let phase =
                |u| Duration::from_nanos_u128(if forward { u - base } else { base + d - u });
            (u0, phase(u0), phase(end.min(base + d)), forward)
        })
    }
}
