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

        let visible = |scratch: &TickScratch, time| {
            let weight: f64 = scratch.influences.iter().map(|i| i.at(time)).product();
            weight > 0.0 && weight >= self.marker_threshold
        };
        let starts_visible = visible(self.scratch, span.start);
        let ends_visible = visible(self.scratch, span.end);
        let start_phase = sample_time(before, duration, mode);
        // Reconcile the slot before emitting any new Begin, including on a sync-group seek.
        self.scratch.end_windows(self.entity, span.start, |key, _| {
            key.slot == slot
                && (key.play_id_clock != play_id.0 as u8
                    || key.play_id_seq != play_id.1
                    || key.config_rev != config_rev
                    || !starts_visible
                    || windows.get(key.window_index).is_none_or(|win| {
                        start_phase < win.start || start_phase >= win.end.min(duration)
                    }))
        });
        if windows.is_empty() || duration.is_zero() {
            return Ok(());
        }
        let Some(region) = visible_span(
            &self.scratch.influences,
            self.marker_threshold,
            span,
            starts_visible,
            ends_visible,
        ) else {
            return Ok(());
        };
        let position = |time: Duration| {
            if time == span.end {
                return after;
            }
            let offset = seconds((time - span.start).as_secs_f64() * traversal.speed);
            before.saturating_add(offset).min(after)
        };
        let exposed = ClipTraversal {
            before: position(region.start),
            after: position(region.end),
            span: region,
            ..traversal
        };
        let final_phase = sample_time(exposed.after, duration, mode);
        for (window_index, win) in windows.iter().enumerate() {
            if self.scratch.notify_event_order > super::super::NOTIFY_EVENTS_PER_TICK {
                return Err(AnimationGraphError::NotifyBudgetExceeded.into());
            }
            let end = win.end.min(duration);
            if win.start >= end {
                continue;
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
                        normalized_time: notify_normalized_time(clip_time, win.start, end),
                    },
                );
            };
            let mut active = self.scratch.active_notify_windows.contains_key(&key);
            let mut crossed = false;
            for (u0, p0, p1, forward) in exposed.segments(duration, mode) {
                let time_at = |position: Duration| {
                    traversal
                        .crossing(
                            u0 + position
                                .abs_diff(p0)
                                .as_nanos()
                                .min(p1.abs_diff(p0).as_nanos()),
                        )
                        .clamp(exposed.span.start, exposed.span.end)
                };
                // Entry is inclusive at start on the forward pass and strictly below end on return.
                let entry = if forward && p0 < end && p1 >= win.start {
                    Some(p0.max(win.start))
                } else if !forward && p0 > win.start && p1 < end {
                    Some(p0.min(end))
                } else {
                    None
                };
                if !active
                    && let Some(at) = entry
                    && (exposed.span.start != span.start || visible(self.scratch, time_at(at)))
                {
                    emit(self.scratch, time_at(at), AnimNotifyStatePhase::Begin, at);
                    active = true;
                    crossed = true;
                }
                if active && (if forward { p1 >= end } else { p1 <= win.start }) {
                    let exit = if forward { end } else { win.start };
                    let at = if forward { exit.max(p0) } else { exit.min(p0) };
                    emit(self.scratch, time_at(at), AnimNotifyStatePhase::End, exit);
                    active = false;
                    crossed = true;
                }
            }
            if active && !ends_visible {
                emit(
                    self.scratch,
                    exposed.span.end,
                    AnimNotifyStatePhase::End,
                    final_phase.min(end),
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
                        end,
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

// Machine traversal splits at every fade boundary, so all factors are nonnegative
// affine functions here. Their product is log-concave: even opposite ramps expose
// at most one interval. Search on the Duration grid, never on frame fractions.
fn visible_span(
    influences: &[Influence],
    threshold: f64,
    span: Span,
    starts: bool,
    ends: bool,
) -> Option<Span> {
    if starts && ends {
        return Some(span);
    }
    if starts != ends
        && let Some(cut) = linear_fade_crossing(influences, threshold)
    {
        let cut = cut.clamp(span.start, span.end);
        return Some(if starts {
            Span { end: cut, ..span }
        } else {
            Span { start: cut, ..span }
        });
    }
    let visible = |time| {
        let weight: f64 = influences.iter().map(|i| i.at(time)).product();
        weight > 0. && weight >= threshold
    };
    let peak = if starts {
        span.start
    } else if ends {
        span.end
    } else {
        // Find the zero of d(log weight)/dt. Test both adjacent nanoseconds for
        // a narrow interval, including the case of a single tangent point.
        let mut lo = span.start;
        let mut hi = span.end;
        if !influences.iter().any(|i| i.at(lo) < i.at(hi))
            || !influences.iter().any(|i| i.at(lo) > i.at(hi))
        {
            return None;
        }
        while (hi - lo).as_nanos() > 1 {
            let mid = lo + (hi - lo) / 2;
            let slope: f64 = influences
                .iter()
                .filter_map(|i| match *i {
                    Influence::Crossfade {
                        from, to, duration, ..
                    } if from != to => Some((to - from) / (duration.as_secs_f64() * i.at(mid))),
                    _ => None,
                })
                .sum();
            if slope > 0. {
                lo = mid;
            } else {
                hi = mid;
            }
        }
        if visible(lo) {
            lo
        } else if visible(hi) {
            hi
        } else {
            return None;
        }
    };
    let boundary = |mut outside: Duration| {
        let mut inside = peak;
        while outside.abs_diff(inside).as_nanos() > 1 {
            let mid = outside.min(inside) + outside.abs_diff(inside) / 2;
            if visible(mid) {
                inside = mid;
            } else {
                outside = mid;
            }
        }
        inside
    };
    Some(Span {
        start: if starts {
            span.start
        } else {
            boundary(span.start)
        },
        end: if ends { span.end } else { boundary(span.end) },
    })
}

// One changing fade multiplied by any number of constant layer or blend weights is linear.
// Solve on the original fade clock so splitting a tick cannot move the threshold.
fn linear_fade_crossing(influences: &[Influence], threshold: f64) -> Option<Duration> {
    let mut scale = 1.0;
    let mut fade = None;
    for &influence in influences {
        match influence {
            Influence::Constant(weight) => scale *= weight,
            Influence::Crossfade { from, to, .. } if from == to => scale *= from,
            Influence::Crossfade {
                span_start,
                elapsed,
                duration,
                from,
                to,
            } if fade.is_none() => {
                fade = Some((span_start, elapsed, duration, from, to));
            }
            _ => return None,
        }
    }
    let (span_start, elapsed, duration, from, to) = fade?;
    let fraction = ((threshold / scale - from) / (to - from)).clamp(0.0, 1.0);
    let mut crossing = seconds(duration.as_secs_f64() * fraction);
    if threshold == 0.0 && from == 0.0 {
        // A zero threshold still requires positive influence.
        crossing = Duration::from_nanos(1);
    }
    Some(span_start.saturating_add(crossing.saturating_sub(elapsed)))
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
                    mode != PropertyPlaybackMode::PingPong || i.is_multiple_of(2),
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
