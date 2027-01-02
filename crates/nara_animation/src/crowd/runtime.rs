use super::*;

pub(super) fn matrix_storage(len: usize) -> Result<Vec<Mat4>, CrowdEvalError> {
    let mut result = Vec::new();
    result.try_reserve_exact(len).map_err(capacity)?;
    result.resize(len, Mat4::IDENTITY);
    Ok(result)
}

pub(super) fn matrix_len(count: usize, width: usize) -> Result<usize, CrowdEvalError> {
    count
        .checked_mul(width)
        .filter(|&n| n <= (1usize << 30) / size_of::<Mat4>())
        .ok_or(CrowdEvalError::MatrixCapacity)
}

fn capacity(_: std::collections::TryReserveError) -> CrowdEvalError {
    CrowdEvalError::MatrixCapacity
}

#[derive(Clone, Copy)]
struct EvalJob {
    slot: usize,
    clip_index: usize,
    time: prepose::SampleTime,
    full: bool,
}

enum PoseSource {
    Evaluate,
    History(usize),
    Cached,
}

struct PoseGroup {
    job: EvalJob,
    source: PoseSource,
    shared: bool,
}

#[derive(Default)]
pub(super) struct FrameScratch {
    slots: HashMap<SharedPaletteCacheKey, usize>,
    // The table lives for one evaluation only. Layout, active mask, bindings,
    // scale inheritance and root transforms cannot change within that call.
    poses: HashMap<(usize, prepose::SampleTime, bool), usize>,
    groups: Vec<PoseGroup>,
    remap: Vec<usize>,
    claimed: Vec<bool>,
    jobs: Vec<EvalJob>,
    batch: Vec<Option<BatchClip<'static>>>,
    retained: Vec<(usize, StaggerHistoryMeta, prepose::SampleTime, usize)>,
    eviction: Vec<(u64, SharedPaletteCacheKey)>,
    inserts: Vec<(SharedPaletteCacheKey, CachedPaletteEntry)>,
}

#[cfg(test)]
impl FrameScratch {
    pub(super) fn job_count(&self) -> usize {
        self.jobs.len()
    }
}

// Include every key field so the randomized map order never breaks ties.
fn eviction_order((tick, k): &(u64, SharedPaletteCacheKey)) -> impl Ord + use<> {
    (
        *tick,
        k.clip_id,
        k.quantized_frame,
        k.quantized_fps_bits,
        k.compiled_layout_id,
        k.clip_binding_id,
        k.active_set_id,
        k.scale_inheritance,
    )
}

impl SkinnedCrowdEvaluator {
    pub(super) fn evict_shared_cache(&mut self) {
        let limit = self.policy.max_shared_cache_entries;
        if limit == 0 {
            self.shared_cache.clear();
        }
        if let Some(n) = self
            .shared_cache
            .len()
            .checked_sub(limit)
            .filter(|n| *n > 0)
        {
            let keys = &mut self.scratch.eviction;
            keys.clear();
            keys.extend(
                self.shared_cache
                    .iter()
                    .map(|(&key, entry)| (entry.last_used_tick, key)),
            );
            let (oldest, _, _) = keys.select_nth_unstable_by_key(n, eviction_order);
            for (_, key) in oldest {
                self.shared_cache.remove(key);
            }
        }
    }

    pub(super) fn evaluate_internal(
        &mut self,
        agents: &[CrowdAgentAnimState],
        view_origins: &[Vec3],
        use_parallel: bool,
    ) -> Result<CrowdEvaluationOutput, CrowdEvalError> {
        let mut frame = std::mem::take(&mut self.scratch);
        let result = self.evaluate_frame(
            agents,
            view_origins,
            use_parallel,
            &mut frame,
            matrix_storage,
        );
        self.scratch = frame;
        result
    }

    pub(super) fn evaluate_frame(
        &mut self,
        agents: &[CrowdAgentAnimState],
        views: &[Vec3],
        parallel: bool,
        frame: &mut FrameScratch,
        allocate: impl FnOnce(usize) -> Result<Vec<Mat4>, CrowdEvalError>,
    ) -> Result<CrowdEvaluationOutput, CrowdEvalError> {
        let width = self.layout.palette_len();
        let FrameScratch {
            slots,
            poses,
            groups,
            remap,
            claimed,
            jobs,
            batch,
            retained,
            eviction,
            inserts,
        } = frame;
        slots.clear();
        poses.clear();
        groups.clear();
        jobs.clear();
        retained.clear();
        inserts.clear();
        let mut instance_slots = Vec::new();
        instance_slots
            .try_reserve_exact(agents.len())
            .map_err(capacity)?;
        let mut tier_counts = [0; 3];
        let divisor = u64::from(self.policy.resolved_stagger());
        let mut reused = 0;
        let mut shared_palette_count = 0;
        let mut last_shared = None;
        // First occurrence fixes a provisional slot, independent of cache hits or worker order.
        for (i, agent) in agents.iter().enumerate() {
            let clip =
                self.clips
                    .get(agent.clip_index)
                    .ok_or(CrowdEvalError::ClipIndexOutOfRange {
                        agent: i,
                        clip_index: agent.clip_index,
                        clip_count: self.clips.len(),
                    })?;
            if !agent.time_seconds.is_finite() {
                return Err(SampleError::InvalidTime.into());
            }
            let view = self
                .policy
                .select_tier_for_views(agent.world_position, views);
            let tier = agent
                .min_tier
                .map_or(view, |tier| view.highest_precision(tier));
            tier_counts[tier.index()] += 1;
            let mut shared_key = None;
            let mut retained_meta = None;
            let mut previous = None;
            let time = if tier == CrowdLodTier::SharedCache {
                // Identical runs bypass both quantization and hashing. Check the tier
                // and validate the clip/time first, even for a repeated input.
                let input = (clip.canonical_index, agent.time_seconds.to_bits());
                if let Some((last, slot)) = last_shared
                    && last == input
                {
                    instance_slots.push(slot);
                    continue;
                }
                let (key, seconds) = self.build_shared_cache_key(clip, agent.time_seconds);
                if let Some(&slot) = slots.get(&key) {
                    last_shared = Some((input, slot as u32));
                    instance_slots.push(slot as u32);
                    continue;
                }
                shared_key = Some(key);
                clip.asset.sample_time(seconds)?
            } else {
                if tier == CrowdLodTier::FastLane
                    && divisor > 1
                    && let Some(agent_id) = agent.agent_id
                {
                    let meta = StaggerHistoryMeta {
                        agent_id,
                        clip_index: agent.clip_index,
                    };
                    retained_meta = Some(meta);
                    if agents.len() == self.prev_agent_count
                        && !agent_id.wrapping_add(self.tick).is_multiple_of(divisor)
                        && let Some(&(old, time, slot)) = self.prev_agent_meta.get(&i)
                        && old == meta
                    {
                        previous = Some((time, slot));
                        reused += 1;
                    }
                }
                match previous {
                    Some((time, _)) => time,
                    None => clip.asset.sample_time(agent.time_seconds)?,
                }
            };
            let full = tier == CrowdLodTier::Full;
            let pose = (clip.canonical_index, time, full);
            let next = groups.len();
            poses.try_reserve(1).map_err(capacity)?;
            let slot = *poses.entry(pose).or_insert(next);
            if slot == next {
                u32::try_from(slot).map_err(|_| CrowdEvalError::PaletteSlotOverflow)?;
                groups.try_reserve(1).map_err(capacity)?;
                groups.push(PoseGroup {
                    job: EvalJob {
                        slot,
                        clip_index: clip.canonical_index,
                        time,
                        full,
                    },
                    source: PoseSource::Evaluate,
                    shared: false,
                });
            }
            let group = &mut groups[slot];
            if let Some((_, old)) = previous {
                group.source = PoseSource::History(old);
            }
            if let Some(key) = shared_key {
                slots.try_reserve(1).map_err(capacity)?;
                slots.insert(key, slot);
                last_shared = Some((
                    (clip.canonical_index, agent.time_seconds.to_bits()),
                    slot as u32,
                ));
                shared_palette_count += usize::from(!group.shared);
                group.shared = true;
            }
            if let Some(meta) = retained_meta {
                retained.try_reserve(1).map_err(capacity)?;
                retained.push((i, meta, time, slot));
            }
            instance_slots.push(slot as u32);
        }
        let total = groups.len();
        u32::try_from(total).map_err(|_| CrowdEvalError::PaletteSlotOverflow)?;
        // Preserve each group's previous physical range when groups split or merge.
        // A recycled ordinal can influence placement only, never the pose it receives.
        let remapped =
            self.previous_slots.len() == agents.len() && *self.previous_slots != instance_slots;
        if remapped {
            remap.clear();
            claimed.clear();
            remap.try_reserve(total).map_err(capacity)?;
            claimed.try_reserve(total).map_err(capacity)?;
            remap.resize(total, usize::MAX);
            claimed.resize(total, false);
            for (&group, &old) in instance_slots.iter().zip(self.previous_slots.iter()) {
                let target = &mut remap[group as usize];
                let old = old as usize;
                if *target == usize::MAX && old < total && !claimed[old] {
                    *target = old;
                    claimed[old] = true;
                }
            }
            let free = (0..total).filter(|&i| !claimed[i]);
            for (target, slot) in remap.iter_mut().filter(|t| **t == usize::MAX).zip(free) {
                *target = slot;
            }
            for group in &mut instance_slots {
                *group = remap[*group as usize] as u32;
            }
            for group in groups.iter_mut() {
                group.job.slot = remap[group.job.slot];
            }
            for (_, _, _, slot) in retained.iter_mut() {
                *slot = remap[*slot];
            }
        }
        let mut matrices = allocate(matrix_len(total, width)?)?;
        // History wins over resident keys, then FK fills only unresolved groups.
        // Several quantized keys can resolve to the same exact sample.
        let mut missing_keys = 0;
        for (key, slot) in slots.iter_mut() {
            let group = &mut groups[*slot];
            *slot = group.job.slot;
            if let Some(hit) = self.shared_cache.get(key) {
                if matches!(group.source, PoseSource::Evaluate) {
                    matrices[*slot * width..(*slot + 1) * width].copy_from_slice(&hit.matrices);
                    group.source = PoseSource::Cached;
                }
            } else {
                missing_keys += 1;
            }
        }
        let mut cache_misses = 0;
        for group in groups.iter() {
            match group.source {
                PoseSource::History(old) => {
                    let history = self
                        .prev_agent_palettes
                        .as_deref()
                        .and_then(|matrices| matrices.get(old * width..(old + 1) * width))
                        .ok_or(CrowdEvalError::MatrixCapacity)?;
                    let slot = group.job.slot;
                    matrices[slot * width..(slot + 1) * width].copy_from_slice(history);
                }
                PoseSource::Cached => {}
                PoseSource::Evaluate => {
                    jobs.try_reserve(1).map_err(capacity)?;
                    jobs.push(group.job);
                    cache_misses += usize::from(group.shared);
                }
            }
        }
        if remapped {
            jobs.sort_unstable_by_key(|job| job.slot);
        }
        // Reborrow the empty slots for this frame. No clip references survive the call.
        let mut views = std::mem::take(batch);
        let result = self.evaluate_jobs(jobs, &mut matrices, parallel, &mut views);
        *batch = recycle_batch(views);
        result?;

        // Rank misses before copying palettes so even a cold batch only stages the cache budget.
        let limit = self.policy.max_shared_cache_entries;
        eviction.clear();
        if limit > 0 && missing_keys > 0 {
            eviction
                .try_reserve(self.shared_cache.len() + missing_keys)
                .map_err(capacity)?;
            eviction.extend(slots.keys().map(|&k| (self.tick, k)));
            eviction.extend(
                self.shared_cache
                    .iter()
                    .filter(|(k, _)| !slots.contains_key(k))
                    .map(|(&k, e)| (e.last_used_tick, k)),
            );
            let drop = eviction.len().saturating_sub(limit);
            if drop > 0 {
                eviction.select_nth_unstable_by_key(drop, eviction_order);
            }
            inserts
                .try_reserve(limit.min(missing_keys))
                .map_err(capacity)?;
            for &(_, key) in &eviction[drop..] {
                if !self.shared_cache.contains_key(&key)
                    && let Some(&slot) = slots.get(&key)
                {
                    let mut block = matrix_storage(width)?;
                    block.copy_from_slice(&matrices[slot * width..(slot + 1) * width]);
                    inserts.push((
                        key,
                        CachedPaletteEntry {
                            last_used_tick: self.tick,
                            matrices: block.into_boxed_slice(),
                        },
                    ));
                }
            }
            self.shared_cache
                .try_reserve(inserts.len())
                .map_err(capacity)?;
        }
        let matrices: Arc<[Mat4]> = matrices.into();
        self.prev_agent_meta
            .try_reserve(retained.len().saturating_sub(self.prev_agent_meta.len()))
            .map_err(capacity)?;
        // No fallible operations after this point. A rejected frame preserves all history.
        self.prev_agent_palettes = (!retained.is_empty()).then(|| Arc::clone(&matrices));
        self.prev_agent_meta.clear();
        for &(agent, meta, time, slot) in retained.iter() {
            self.prev_agent_meta.insert(agent, (meta, time, slot));
        }
        for (_, key) in eviction.iter().take(eviction.len().saturating_sub(limit)) {
            self.shared_cache.remove(key);
        }
        for key in slots.keys() {
            if let Some(hit) = self.shared_cache.get_mut(key) {
                hit.last_used_tick = self.tick;
            }
        }
        self.shared_cache.extend(inserts.drain(..));
        if *self.previous_slots != instance_slots {
            self.previous_slots = instance_slots.into();
        }
        self.prev_agent_count = agents.len();
        self.tick = self.tick.wrapping_add(1);
        Ok(CrowdEvaluationOutput {
            joints_per_instance: width as u32,
            matrices,
            instance_palette_slots: Arc::clone(&self.previous_slots),
            unique_palette_count: total - shared_palette_count,
            shared_palette_count,
            tier_counts,
            staggered_reused_count: reused,
            cache_hits: tier_counts[CrowdLodTier::SharedCache.index()] - cache_misses,
            cache_misses,
        })
    }
}

struct BatchClip<'a> {
    view: prepose::ClipView<'a>,
    binding: ClipBindingRef<'a>,
}

// In-place collection on the pinned toolchain reuses the allocation while changing
// the element lifetime. Clearing first avoids rewriting every slot on release.
fn recycle_batch(mut views: Vec<Option<BatchClip<'_>>>) -> Vec<Option<BatchClip<'static>>> {
    views.clear();
    views.into_iter().map(|_| None).collect()
}

impl SkinnedCrowdEvaluator {
    fn evaluate_jobs<'a>(
        &'a mut self,
        jobs: &[EvalJob],
        outputs: &mut [Mat4],
        use_parallel: bool,
        batch: &mut Vec<Option<BatchClip<'a>>>,
    ) -> Result<(), CrowdEvalError> {
        if jobs.is_empty() {
            return Ok(());
        }
        let layout = &self.layout;
        let template = &self.fast_lane_template;
        let workers = &mut self.workers;
        let clips = &self.clips;
        let scale = self.policy.scale_inheritance;
        batch.try_reserve_exact(clips.len()).map_err(capacity)?;
        batch.resize_with(clips.len(), || None);
        for job in jobs {
            let index = job.clip_index;
            let slot = batch.get_mut(index).ok_or(CrowdEvalError::MatrixCapacity)?;
            if slot.is_none() {
                let asset = &*clips[index].asset;
                let binding = layout.resolve_clip_binding(asset.joint_count()).ok_or(
                    CrowdEvalError::ClipBindingMismatch {
                        clip_index: index,
                        clip_joints: asset.joint_count(),
                    },
                )?;
                *slot = Some(BatchClip {
                    view: asset.view(),
                    binding,
                });
            }
        }
        let width = layout.palette_len();
        let run = |worker: &mut SkeletalLodFastLane,
                   chunk: &[EvalJob],
                   base: usize,
                   out: &mut [Mat4]|
         -> Result<(), CrowdEvalError> {
            for &job in chunk {
                let EvalJob {
                    slot,
                    clip_index: index,
                    time,
                    full,
                } = job;
                let clip = batch[index]
                    .as_ref()
                    .ok_or(CrowdEvalError::MatrixCapacity)?;
                let start = (slot - base) * width;
                worker.evaluate_view(
                    &clip.view,
                    time,
                    clip.binding,
                    Affine3A::IDENTITY,
                    Affine3A::IDENTITY,
                    scale,
                    full,
                    &mut out[start..start + width],
                )?;
            }
            Ok(())
        };
        // Jobs are ordered by output slot, with gaps for cache hits and stagger reuse.
        // Split at slot boundaries so each worker writes directly to its final range.
        let chunks = jobs.len().div_ceil(EVAL_CHUNK_SIZE);
        #[cfg(all(feature = "runtime", not(target_arch = "wasm32")))]
        if use_parallel && chunks >= 2 {
            let pool = nara_app::tasks::compute_pool();
            let count = chunks.min(pool.thread_num().max(1));
            if workers.len() < count {
                workers.resize_with(count, || template.clone());
            }
            let results: Vec<Result<(), CrowdEvalError>> = pool.scope(|scope| {
                let mut rest = outputs;
                let mut base = 0;
                for (worker, chunk) in workers
                    .iter_mut()
                    .zip(jobs.chunks(jobs.len().div_ceil(count)))
                {
                    let Some(last) = chunk.last() else { continue };
                    let end = last.slot + 1;
                    let (out, tail) = rest.split_at_mut((end - base) * width);
                    scope.spawn(async move { run(worker, chunk, base, out) });
                    rest = tail;
                    base = end;
                }
            });
            for result in results {
                result?;
            }
            return Ok(());
        }
        let _ = (chunks, use_parallel);
        if workers.is_empty() {
            workers.push(template.clone());
        }
        run(&mut workers[0], jobs, 0, outputs)
    }
}

#[test]
fn recycling_clip_views_preserves_dense_storage() {
    let mut batch = Vec::new();
    batch.resize_with(64, || None);
    let storage = batch.as_ptr();
    let empty = recycle_batch(batch);
    assert!(empty.is_empty());
    assert_eq!(empty.as_ptr(), storage);
}
