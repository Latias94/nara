//! Retire query slots, resolve deferred timestamps and roll up completed passes.

use super::*;

impl GpuTimestampProfiler {
    /// Advances non-blocking timing state transitions (retiring failed slots, encoding
    /// deferred Metal resolve blits for completed frames, and reading completed maps).
    /// Never blocks; returns the latest pending resolve submission index so callers with
    /// an explicit sync barrier can wait on it without polluting [`Renderer::poll_gpu`].
    pub(in crate::gpu) fn collect_with_context(
        &mut self,
        context: &GpuContext,
        owner: &GpuBoundary<'_>,
    ) -> Option<wgpu::SubmissionIndex> {
        let epoch = context.epoch();
        if self.epoch != epoch {
            return None;
        }
        let mut failed_tickets = Vec::new();
        for slot in &mut self.slots {
            match &slot.pending {
                Some(PendingSlot::Retiring { submission, .. }) => {
                    if submission.status() == GpuWorkStatus::Pending {
                        continue;
                    }
                    if let Some(PendingSlot::Retiring { reset_queries, .. }) = slot.pending.take()
                        && reset_queries
                    {
                        slot.rebuild_queries(context.device(), self.query_count);
                    }
                    continue;
                }
                Some(PendingSlot::AwaitingFrame { submission, .. }) => {
                    if submission.status() == GpuWorkStatus::Pending {
                        continue;
                    }
                }
                _ => continue,
            }
            let Some(PendingSlot::AwaitingFrame {
                submission,
                count,
                source,
                frame_index,
                submitted_at,
                mut scopes,
            }) = slot.pending.take()
            else {
                continue;
            };
            if submission.status() != GpuWorkStatus::Complete {
                if self.write_mode == TimestampWriteMode::PassBoundary && count > 0 {
                    slot.rebuild_queries(context.device(), self.query_count);
                }
                failed_tickets.push(submission.ticket());
                continue;
            }
            if count == 0 {
                let mut empty_scopes = ScopeMask::default();
                for scope in scopes.iter().skip(1) {
                    empty_scopes.insert(scope.index);
                }
                if let Some(root) = scopes.first_mut() {
                    root.gpu_start_offset = Some(Duration::ZERO);
                    root.gpu_duration = Some(Duration::ZERO);
                }
                let frame = GpuFrameTiming {
                    source,
                    frame_index,
                    duration: Duration::ZERO,
                };
                self.completed.publish(
                    submission.ticket(),
                    complete_timing(
                        frame,
                        submitted_at,
                        scopes,
                        empty_scopes,
                        ScopeMask::default(),
                    ),
                );
                continue;
            }
            let mut encoder = context.create_command_encoder("nara_gpu_timestamp_resolve");
            Self::encode_resolve(slot, count, &mut encoder);
            let Ok((resolve_submission, raw_index)) =
                context.submit_owned(owner, [encoder.finish()], Vec::new())
            else {
                if self.write_mode == TimestampWriteMode::PassBoundary {
                    slot.rebuild_queries(context.device(), self.query_count);
                }
                failed_tickets.push(submission.ticket());
                continue;
            };
            if let Ok(map) = context.map_buffer_owned(
                owner,
                &resolve_submission,
                &slot.readback,
                wgpu::MapMode::Read,
            ) {
                slot.pending = Some(PendingSlot::AwaitingReadback(PendingTiming {
                    ticket: submission.ticket(),
                    source,
                    frame_index,
                    submitted_at,
                    map,
                    #[cfg(not(target_family = "wasm"))]
                    resolve_index: Some(raw_index),
                    scopes,
                }));
                #[cfg(target_family = "wasm")]
                let _ = raw_index;
            } else {
                slot.pending = Some(PendingSlot::Retiring {
                    submission: resolve_submission,
                    reset_queries: self.write_mode == TimestampWriteMode::PassBoundary,
                });
                failed_tickets.push(submission.ticket());
            }
        }
        for ticket in failed_tickets {
            self.record_failure(ticket);
        }
        self.collect_inner(epoch, Some(context.device()));
        #[cfg(not(target_family = "wasm"))]
        {
            self.slots
                .iter()
                .filter_map(|slot| match &slot.pending {
                    Some(PendingSlot::AwaitingReadback(pending)) => pending.resolve_index.clone(),
                    _ => None,
                })
                .next_back()
        }
        #[cfg(target_family = "wasm")]
        None
    }

    pub fn collect(&mut self, epoch: GpuEpoch) {
        self.collect_inner(epoch, None);
    }

    fn collect_inner(&mut self, epoch: GpuEpoch, device: Option<&wgpu::Device>) {
        if self.epoch != epoch {
            return;
        }
        let mut failed_tickets = Vec::new();
        for slot in &mut self.slots {
            let ready = matches!(
                &slot.pending,
                Some(PendingSlot::AwaitingReadback(pending))
                    if pending.map.status(epoch) != GpuWorkStatus::Pending
            );
            if !ready {
                continue;
            }
            let Some(PendingSlot::AwaitingReadback(mut pending)) = slot.pending.take() else {
                continue;
            };
            let period = self.sample_period_ns;
            let sample = read_mapped(&slot.readback, &pending.map, epoch, |data| {
                let (duration, empty_scopes, incomplete_scopes) = match self.write_mode {
                    TimestampWriteMode::PassBoundary => {
                        let rolled = roll_up_passes(
                            data,
                            &slot.pass_samples,
                            &mut pending.scopes,
                            &mut slot.tick_floor,
                            period,
                        )?;
                        (
                            rolled.duration,
                            rolled.empty_scopes,
                            rolled.incomplete_scopes,
                        )
                    }
                    TimestampWriteMode::Encoder => {
                        let origin = timestamp(data, 0)?;
                        let duration = elapsed(origin, timestamp(data, 1)?, period)?;
                        for scope in &mut pending.scopes {
                            let i = 2 * usize::from(scope.index);
                            if let Some(pair) = timestamp(data, i).zip(timestamp(data, i + 1)) {
                                set_interval(scope, origin, pair, period);
                            }
                        }
                        (duration, ScopeMask::default(), ScopeMask::default())
                    }
                };
                let frame = GpuFrameTiming {
                    source: pending.source,
                    frame_index: pending.frame_index,
                    duration,
                };
                Some(complete_timing(
                    frame,
                    pending.submitted_at,
                    pending.scopes,
                    empty_scopes,
                    incomplete_scopes,
                ))
            });
            if let Some(sample) = sample {
                self.completed.publish(pending.ticket, sample);
            } else {
                if self.write_mode == TimestampWriteMode::PassBoundary
                    && let Some(device) = device
                {
                    slot.rebuild_queries(device, self.query_count);
                }
                failed_tickets.push(pending.ticket);
            }
        }
        for ticket in failed_tickets {
            self.record_failure(ticket);
        }
    }
}

fn complete_timing(
    frame: GpuFrameTiming,
    submitted_at: TraceInstant,
    scopes: Vec<GpuTimingScope>,
    empty_scopes: ScopeMask,
    incomplete_scopes: ScopeMask,
) -> CompletedTiming {
    let passes = (!scopes.is_empty()).then(|| {
        let passes = scopes
            .iter()
            .filter_map(|scope| {
                let GpuScopeKind::Pass(id) = scope.kind else {
                    return None;
                };
                Some(GpuPassTiming {
                    target: scope.target?,
                    id,
                    start_offset: scope.gpu_start_offset,
                    duration: scope.gpu_duration,
                })
            })
            .collect();
        GpuPassTimings {
            frame,
            passes,
            submitted_at,
            scopes: GpuScopeTimings {
                scopes: scopes.into(),
                empty_scopes,
                incomplete_scopes,
                frame_index: frame.frame_index,
                submitted_at,
            },
        }
    });
    CompletedTiming { frame, passes }
}

const WRAP_HALF: u64 = 1u64 << 63;

fn set_interval(scope: &mut GpuTimingScope, origin: u64, (start, end): (u64, u64), period: f64) {
    // Round shared endpoints once relative to the frame, including on 24 MHz clocks.
    scope.gpu_start_offset = elapsed(origin, start, period);
    scope.gpu_duration = scope
        .gpu_start_offset
        .and_then(|offset| elapsed(origin, end, period)?.checked_sub(offset));
}

fn include_rel(bounds: &mut Option<(u64, u64)>, (start, end): (u64, u64)) {
    let (min, max) = bounds.get_or_insert((start, end));
    *min = (*min).min(start);
    *max = (*max).max(end);
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct RollupResult {
    pub(super) duration: Duration,
    pub(super) empty_scopes: ScopeMask,
    pub(super) incomplete_scopes: ScopeMask,
}

pub(super) fn roll_up_passes(
    data: &[u8],
    samples: &[PassSample],
    scopes: &mut [GpuTimingScope],
    tick_floor: &mut TickFloor,
    period: f64,
) -> Option<RollupResult> {
    // Track which scopes actually launched GPU passes vs remained empty, so empty
    // scopes under PassBoundary do not falsely invalidate parent exclusive_ns().
    let mut had_pass_mask = ScopeMask::default();
    let mut failed_pass_mask = ScopeMask::default();
    let mut raw_valid: Vec<(Option<u16>, u64, u64)> = Vec::with_capacity(samples.len());
    for sample in samples {
        if let Some(index) = sample.scope {
            had_pass_mask.insert(index);
        }
        let i = 2 * sample.pass_index as usize;
        if let Some((start, end)) = timestamp(data, i).zip(timestamp(data, i + 1))
            && end.wrapping_sub(start) < WRAP_HALF
        {
            raw_valid.push((sample.scope, start, end));
        } else if let Some(index) = sample.scope {
            failed_pass_mask.insert(index);
        }
    }

    // Metal does not reset counter samples. Compute all bounds in wrap-safe relative
    // ticks so multi-sample frames crossing u64::MAX -> 0 and monotonic slot reuse work
    // cleanly without false positives or false negatives.
    let (ref_origin, rel_samples, next_floor) = match *tick_floor {
        TickFloor::Unseen | TickFloor::ZeroOnly => {
            let has_nonzero = raw_valid.iter().any(|&(_, s, e)| s != 0 || e != 0);
            if !has_nonzero {
                if raw_valid.is_empty() {
                    return None;
                }
                let rel = raw_valid
                    .iter()
                    .map(|&(scope, _, _)| (scope, 0u64, 0u64))
                    .collect::<Vec<_>>();
                (0u64, rel, TickFloor::ZeroOnly)
            } else {
                let mut filtered = Vec::with_capacity(raw_valid.len());
                for (scope, start, end) in raw_valid {
                    if start == 0 && end == 0 {
                        if let Some(i) = scope {
                            failed_pass_mask.insert(i);
                        }
                        continue;
                    }
                    filtered.push((scope, start, end));
                }
                // Pick the wrap-safe earliest start across filtered passes as ref_origin.
                let anchor = filtered[0].1;
                let mut min_delta = 0i64;
                for &(_, start, _) in &filtered {
                    let delta = start.wrapping_sub(anchor) as i64;
                    min_delta = min_delta.min(delta);
                }
                let ref_origin = anchor.wrapping_add(min_delta as u64);
                let mut rel = Vec::with_capacity(filtered.len());
                let mut max_end_off = 0u64;
                for (scope, start, end) in filtered {
                    let start_off = start.wrapping_sub(ref_origin);
                    let end_off = end.wrapping_sub(ref_origin);
                    if start_off >= WRAP_HALF || end_off < start_off || end_off >= WRAP_HALF {
                        if let Some(i) = scope {
                            failed_pass_mask.insert(i);
                        }
                        continue;
                    }
                    max_end_off = max_end_off.max(end_off);
                    rel.push((scope, start_off, end_off));
                }
                if rel.is_empty() {
                    return None;
                }
                (
                    ref_origin,
                    rel,
                    TickFloor::Monotonic(ref_origin.wrapping_add(max_end_off)),
                )
            }
        }
        TickFloor::Monotonic(floor) => {
            // Fresh samples must satisfy start >= floor and end > floor in wrap-safe order.
            // This rejects stale (floor, floor) slots while accepting fresh (floor, floor + 1).
            let mut rel = Vec::with_capacity(raw_valid.len());
            let mut max_end_off = 0u64;
            for (scope, start, end) in raw_valid {
                let start_off = start.wrapping_sub(floor);
                let end_off = end.wrapping_sub(floor);
                if start_off >= WRAP_HALF
                    || end_off == 0
                    || end_off >= WRAP_HALF
                    || end_off < start_off
                {
                    if let Some(i) = scope {
                        failed_pass_mask.insert(i);
                    }
                    continue;
                }
                max_end_off = max_end_off.max(end_off);
                rel.push((scope, start_off, end_off));
            }
            if rel.is_empty() {
                return None;
            }
            (
                floor,
                rel,
                TickFloor::Monotonic(floor.wrapping_add(max_end_off)),
            )
        }
    };

    let mut frame_bounds = None;
    let mut bounds = [None; MAX_PROFILED_SCOPES];
    for &(scope, start_off, end_off) in &rel_samples {
        include_rel(&mut frame_bounds, (start_off, end_off));
        if let Some(i) = scope {
            include_rel(&mut bounds[usize::from(i)], (start_off, end_off));
        }
    }
    let (frame_start_off, frame_end_off) = frame_bounds?;
    let origin = ref_origin.wrapping_add(frame_start_off);
    let end = ref_origin.wrapping_add(frame_end_off);
    *tick_floor = next_floor;

    // Propagate pass presence, failure/drop incompleteness, and bounds bottom-up.
    let mut incomplete_scopes = failed_pass_mask;
    for idx in (0..scopes.len()).rev() {
        let index = scopes[idx].index;
        if scopes[idx].dropped_children != 0 {
            incomplete_scopes.insert(index);
            // In PassBoundary mode, a dropped pass in a child means its rolled-up interval
            // may omit work, so mark its parent incomplete too to protect exclusive_ns().
            if let Some(parent) = scopes[idx].parent {
                incomplete_scopes.insert(parent);
            }
        }
        if let Some((start_off, end_off)) = bounds[idx] {
            let abs_pair = (
                ref_origin.wrapping_add(start_off),
                ref_origin.wrapping_add(end_off),
            );
            set_interval(&mut scopes[idx], origin, abs_pair, period);
            if let Some(parent) = scopes[idx].parent {
                include_rel(&mut bounds[usize::from(parent)], (start_off, end_off));
            }
        }
        if let Some(parent) = scopes[idx].parent {
            if had_pass_mask.contains(index) {
                had_pass_mask.insert(parent);
            }
            if failed_pass_mask.contains(index) {
                incomplete_scopes.insert(parent);
            }
        }
    }
    let mut empty_scopes = ScopeMask::default();
    for scope in scopes {
        if !had_pass_mask.contains(scope.index) && scope.dropped_children == 0 {
            empty_scopes.insert(scope.index);
        }
    }
    Some(RollupResult {
        duration: elapsed(origin, end, period)?,
        empty_scopes,
        incomplete_scopes,
    })
}

fn timestamp(bytes: &[u8], index: usize) -> Option<u64> {
    bytes
        .as_chunks::<8>()
        .0
        .get(index)
        .copied()
        .map(u64::from_ne_bytes)
        // Metal resolves unwritten or failed counter samples to MTLCounterErrorValue (u64::MAX).
        .filter(|&value| value != u64::MAX)
}

fn elapsed(start: u64, end: u64, period_ns: f64) -> Option<Duration> {
    let ticks = end.wrapping_sub(start);
    if ticks >= WRAP_HALF {
        return None;
    }
    Duration::try_from_secs_f64(ticks as f64 * period_ns * 1e-9).ok()
}
