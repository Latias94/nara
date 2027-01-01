use super::*;
use nara_ecs::bevy_ecs::change_detection::ContiguousMut;

#[cfg(not(target_arch = "wasm32"))]
const FLAT_ROOT_PAR_THRESHOLD: usize = 2_048;
const FLAT_ROOT_CHUNK_SIZE: usize = 512;

#[derive(Clone, Copy, Default)]
struct FlatChunkResult {
    first_global_changed: Option<usize>,
    first_inherited_changed: Option<usize>,
    updated_rows: usize,
}

impl FlatChunkResult {
    fn merge(self, other: Self) -> Self {
        Self {
            first_global_changed: self.first_global_changed.or(other.first_global_changed),
            first_inherited_changed: self
                .first_inherited_changed
                .or(other.first_inherited_changed),
            updated_rows: self.updated_rows + other.updated_rows,
        }
    }
}

fn update_flat_root_chunk(
    chunk_start: usize,
    (transforms, transform_ticks): (&[Transform], &[Tick]),
    (globals, global_changed_ticks): (&mut [GlobalTransform], &mut [Tick]),
    visibility: Option<&[Visibility]>,
    mut inherited: Option<(&mut [InheritedVisibility], &mut [Tick])>,
    since: Option<Tick>,
    now: Tick,
) -> FlatChunkResult {
    let mut result = FlatChunkResult::default();
    for local_i in 0..transforms.len() {
        let changed = transform_ticks[local_i];
        if !since.is_none_or(|since| changed.is_newer_than(since, now)) {
            continue;
        }
        result.updated_rows += 1;
        let new_global = GlobalTransform(transforms[local_i].affine());
        if globals[local_i] != new_global {
            globals[local_i] = new_global;
            global_changed_ticks[local_i] = now;
            if result.first_global_changed.is_none() {
                result.first_global_changed = Some(chunk_start + local_i);
            }
        }
        if let Some((inh_vals, inh_ticks)) = inherited.as_mut() {
            let new_vis = match visibility.map_or(Visibility::Inherited, |v| v[local_i]) {
                Visibility::Inherited | Visibility::Visible => InheritedVisibility::VISIBLE,
                Visibility::Hidden => InheritedVisibility::HIDDEN,
            };
            if inh_vals[local_i] != new_vis {
                inh_vals[local_i] = new_vis;
                inh_ticks[local_i] = now;
                if result.first_inherited_changed.is_none() {
                    result.first_inherited_changed = Some(chunk_start + local_i);
                }
            }
        }
    }
    result
}

fn run_flat_root_table(
    (transforms, transform_ticks): (&[Transform], &[Tick]),
    (globals, global_changed_ticks): (&mut [GlobalTransform], &mut [Tick]),
    visibility: Option<&[Visibility]>,
    inherited: Option<(&mut [InheritedVisibility], &mut [Tick])>,
    since: Option<Tick>,
    now: Tick,
    allow_parallel: bool,
) -> FlatChunkResult {
    #[cfg(not(target_arch = "wasm32"))]
    if allow_parallel && transforms.len() >= FLAT_ROOT_PAR_THRESHOLD {
        let len = transforms.len();
        let chunk_count = len.div_ceil(FLAT_ROOT_CHUNK_SIZE);
        let mut results = vec![FlatChunkResult::default(); chunk_count];
        let mut inherited = inherited.map(|(values, ticks)| {
            values
                .chunks_mut(FLAT_ROOT_CHUNK_SIZE)
                .zip(ticks.chunks_mut(FLAT_ROOT_CHUNK_SIZE))
        });
        nara_app::tasks::compute_pool().scope(|scope| {
            for (chunk_idx, (((t_chunk, tt_chunk), (g_chunk, gt_chunk)), result_slot)) in transforms
                .chunks(FLAT_ROOT_CHUNK_SIZE)
                .zip(transform_ticks.chunks(FLAT_ROOT_CHUNK_SIZE))
                .zip(
                    globals
                        .chunks_mut(FLAT_ROOT_CHUNK_SIZE)
                        .zip(global_changed_ticks.chunks_mut(FLAT_ROOT_CHUNK_SIZE)),
                )
                .zip(results.iter_mut())
                .enumerate()
            {
                let start = chunk_idx * FLAT_ROOT_CHUNK_SIZE;
                let end = start + t_chunk.len();
                let vis_chunk = visibility.map(|v| &v[start..end]);
                let inh_chunk = inherited.as_mut().and_then(Iterator::next);
                scope.spawn(async move {
                    *result_slot = update_flat_root_chunk(
                        start,
                        (t_chunk, tt_chunk),
                        (g_chunk, gt_chunk),
                        vis_chunk,
                        inh_chunk,
                        since,
                        now,
                    );
                });
            }
        });
        return results
            .into_iter()
            .fold(FlatChunkResult::default(), FlatChunkResult::merge);
    }
    #[cfg(target_arch = "wasm32")]
    let _ = allow_parallel;

    let mut summary = FlatChunkResult::default();
    let mut inh_rest = inherited;
    for (chunk_idx, ((t_chunk, tt_chunk), (g_chunk, gt_chunk))) in transforms
        .chunks(FLAT_ROOT_CHUNK_SIZE)
        .zip(transform_ticks.chunks(FLAT_ROOT_CHUNK_SIZE))
        .zip(
            globals
                .chunks_mut(FLAT_ROOT_CHUNK_SIZE)
                .zip(global_changed_ticks.chunks_mut(FLAT_ROOT_CHUNK_SIZE)),
        )
        .enumerate()
    {
        let start = chunk_idx * FLAT_ROOT_CHUNK_SIZE;
        let end = start + t_chunk.len();
        let vis_chunk = visibility.map(|v| &v[start..end]);
        let inh_chunk = inh_rest.take().map(|(vals, ticks)| {
            let (v_head, v_tail) = vals.split_at_mut(t_chunk.len());
            let (t_head, t_tail) = ticks.split_at_mut(t_chunk.len());
            inh_rest = Some((v_tail, t_tail));
            (v_head, t_head)
        });
        let chunk_res = update_flat_root_chunk(
            start,
            (t_chunk, tt_chunk),
            (g_chunk, gt_chunk),
            vis_chunk,
            inh_chunk,
            since,
            now,
        );
        summary = summary.merge(chunk_res);
    }
    summary
}

pub(super) fn propagate_flat_roots(
    flat_roots: &mut Query<'_, '_, FlatRootData, FlatRootFilter>,
    since: Option<Tick>,
    now: Tick,
    allow_parallel: bool,
) -> (usize, usize) {
    let mut scanned = 0usize;
    let mut updated = 0usize;
    if let Ok(tables) = flat_roots.contiguous_iter_mut() {
        for (transforms, globals, visibility, inherited) in tables {
            let (transforms, transform_ticks) = ContiguousRef::split(transforms);
            if since.is_some() && transform_ticks.summary_tick_is_changed() == Some(false) {
                continue;
            }
            scanned += transforms.len();
            let transform_changed = transform_ticks.changed();
            let (global_vals, mut global_ticks) =
                ContiguousMut::bypass_change_detection_split(globals);
            let mut inherited_split = inherited.map(ContiguousMut::bypass_change_detection_split);

            let summary = {
                let global_changed = global_ticks.changed_mut();
                let inherited_slices = inherited_split
                    .as_mut()
                    .map(|(vals, ticks)| (&mut **vals, ticks.changed_mut()));
                run_flat_root_table(
                    (transforms, transform_changed),
                    (global_vals, global_changed),
                    visibility,
                    inherited_slices,
                    since,
                    now,
                    allow_parallel,
                )
            };
            updated += summary.updated_rows;
            if let Some(row) = summary.first_global_changed {
                global_ticks
                    .reborrow()
                    .slice(row as u32..row as u32 + 1)
                    .mark_all_as_changed();
            }
            if let (Some(row), Some((_, inh_ticks))) =
                (summary.first_inherited_changed, inherited_split.as_mut())
            {
                inh_ticks
                    .reborrow()
                    .slice(row as u32..row as u32 + 1)
                    .mark_all_as_changed();
            }
        }
    } else {
        for (transform, mut global, visibility, inherited) in flat_roots.iter_mut() {
            scanned += 1;
            if !since.is_none_or(|since| transform.last_changed().is_newer_than(since, now)) {
                continue;
            }
            updated += 1;
            global.set_if_neq(GlobalTransform(transform.affine()));
            if let Some(mut inherited) = inherited {
                let expected = match visibility.copied().unwrap_or_default() {
                    Visibility::Inherited | Visibility::Visible => InheritedVisibility::VISIBLE,
                    Visibility::Hidden => InheritedVisibility::HIDDEN,
                };
                inherited.set_if_neq(expected);
            }
        }
    }
    (scanned, updated)
}
