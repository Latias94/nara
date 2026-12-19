use std::{
    collections::{BTreeSet, VecDeque},
    ops::Range,
    sync::Arc,
};

const MAX_HISTORY_LEN: usize = 512;
const MAX_STORED_SPANS: usize = 256;
const MAX_TOTAL_SPANS: usize = 2_048;

/// Why a previously valid baseline can no longer be updated sparsely.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FullFallbackReason {
    HistoryOverflow,
    IntervalBudgetExceeded,
    StructuralResize,
    Reset,
}

/// Cumulative diagnostics for one instance lineage. Clones diverge on write.
/// Counts invalidations at commit time, independently of how many renderers query them.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DirtyRevisionStats {
    /// Nonempty edits published to the sparse history.
    pub sparse_commits: u64,
    /// Commits that evicted one or more baselines or replaced the entire buffer.
    pub full_fallbacks: u64,
    /// Total disjoint intervals published after contiguous and budget coalescing.
    pub coalesced_intervals: u64,
    pub last_fallback_reason: Option<FullFallbackReason>,
}

impl DirtyRevisionStats {
    fn invalidate(&mut self, reason: FullFallbackReason) {
        self.full_fallbacks = self.full_fallbacks.saturating_add(1);
        self.last_fallback_reason = Some(reason);
    }
}

#[derive(Clone, Debug)]
struct Edit {
    previous: u64,
    spans: EditSpans,
}

#[derive(Clone, Debug)]
enum EditSpans {
    Single(Range<usize>),
    Multiple(Arc<[Range<usize>]>),
}

impl std::ops::Deref for EditSpans {
    type Target = [Range<usize>];

    fn deref(&self) -> &Self::Target {
        match self {
            Self::Single(span) => std::slice::from_ref(span),
            Self::Multiple(spans) => spans,
        }
    }
}

#[derive(Clone, Debug, Default)]
struct HistoryInner {
    edits: VecDeque<Edit>,
    total_spans: usize,
    stats: DirtyRevisionStats,
}

/// Each snapshot shares its lineage until the next edit. Only IDs are retained so
/// history never keeps a renderer lease or an old instance allocation alive.
/// At most 512 edits and 2,048 ranges are retained (~44 KiB on 64-bit targets).
#[derive(Clone, Debug, Default)]
pub(crate) struct DirtyRevisionHistory(Arc<HistoryInner>);

impl DirtyRevisionHistory {
    pub(crate) fn dirty_stats(&self) -> DirtyRevisionStats {
        self.0.stats
    }

    pub(crate) fn inherit_stats(&mut self, mut stats: DirtyRevisionStats, resized: bool) {
        stats.invalidate(if resized {
            FullFallbackReason::StructuralResize
        } else {
            FullFallbackReason::Reset
        });
        Arc::make_mut(&mut self.0).stats = stats;
    }

    pub(crate) fn record_indices(
        &mut self,
        previous: u64,
        mut indices: impl Iterator<Item = usize>,
    ) {
        let Some(first) = indices.next() else {
            return;
        };
        let mut run = first..first + 1;
        let mut spans = Vec::new();
        for index in indices {
            if index == run.end {
                run.end += 1;
            } else {
                spans.push(run);
                run = index..index + 1;
            }
        }
        if spans.is_empty() {
            self.push(previous, EditSpans::Single(run));
        } else {
            spans.push(run);
            self.record(previous, spans);
        }
    }

    pub(crate) fn record(&mut self, previous: u64, spans: Vec<Range<usize>>) {
        debug_assert!(!spans.is_empty());
        // Coalesce only the retained copy, after applying the exact write set.
        let spans = coalesce_spans(spans, MAX_STORED_SPANS);
        self.push(previous, EditSpans::Multiple(spans.into()));
    }

    fn push(&mut self, previous: u64, spans: EditSpans) {
        let added = spans.len();
        let inner = Arc::make_mut(&mut self.0);
        let stats = &mut inner.stats;
        stats.sparse_commits = stats.sparse_commits.saturating_add(1);
        stats.coalesced_intervals = stats.coalesced_intervals.saturating_add(added as u64);
        if inner.edits.len() >= MAX_HISTORY_LEN {
            stats.invalidate(FullFallbackReason::HistoryOverflow);
        } else if inner.total_spans + added > MAX_TOTAL_SPANS {
            stats.invalidate(FullFallbackReason::IntervalBudgetExceeded);
        }
        while !inner.edits.is_empty()
            && (inner.edits.len() >= MAX_HISTORY_LEN || inner.total_spans + added > MAX_TOTAL_SPANS)
        {
            if let Some(old) = inner.edits.pop_front() {
                inner.total_spans -= old.spans.len();
            }
        }
        inner.total_spans += added;
        inner.edits.push_back(Edit { previous, spans });
    }

    // Revision numbers are global, so gaps and sibling snapshots are possible.
    fn since(&self, revision: u64) -> Option<impl Iterator<Item = &Edit>> {
        let first = self
            .0
            .edits
            .iter()
            .rposition(|edit| edit.previous == revision)?;
        Some(self.0.edits.range(first..))
    }

    pub(crate) fn range(&self, revision: u64, current: u64, len: usize) -> Range<usize> {
        if revision == current {
            return 0..0;
        }
        self.since(revision)
            .into_iter()
            .flatten()
            .map(|edit| edit.spans[0].start..edit.spans.last().unwrap().end)
            .reduce(|a, b| a.start.min(b.start)..a.end.max(b.end))
            .unwrap_or(0..len)
    }

    pub(crate) fn spans(&self, revision: u64, current: u64, len: usize) -> Vec<Range<usize>> {
        if revision == current || len == 0 {
            return Vec::new();
        }
        let Some(edits) = self.since(revision) else {
            return std::iter::once(0..len).collect();
        };
        let mut spans: Vec<_> = edits.flat_map(|edit| edit.spans.iter().cloned()).collect();
        spans.sort_unstable_by_key(|span| span.start);
        spans.dedup_by(|next, prior| {
            if next.start > prior.end {
                return false;
            }
            prior.end = prior.end.max(next.end);
            true
        });
        spans
    }
}

fn coalesce_spans(mut spans: Vec<Range<usize>>, max_spans: usize) -> Vec<Range<usize>> {
    if spans.len() <= max_spans {
        return spans;
    }
    // Greedily merge adjacent pairs separated by the smallest gap so slightly
    // fragmented batches stay sparse instead of collapsing to [first..last].
    let n = spans.len();
    let mut next: Vec<usize> = (1..=n).collect();
    next[n - 1] = usize::MAX;
    let mut gaps: BTreeSet<(usize, usize)> = (0..n - 1)
        .map(|i| (spans[i + 1].start.saturating_sub(spans[i].end), i))
        .collect();
    let mut remaining = n;
    while remaining > max_spans {
        let Some((_, left)) = gaps.pop_first() else {
            break;
        };
        let right = next[left];
        if right == usize::MAX {
            continue;
        }
        let after = next[right];
        if after != usize::MAX {
            gaps.remove(&(spans[after].start.saturating_sub(spans[right].end), right));
        }
        spans[left].end = spans[left].end.max(spans[right].end);
        next[left] = after;
        next[right] = usize::MAX;
        if after != usize::MAX {
            gaps.insert((spans[after].start.saturating_sub(spans[left].end), left));
        }
        remaining -= 1;
    }
    let mut out = Vec::with_capacity(remaining);
    let mut cur = 0;
    while cur != usize::MAX {
        out.push(spans[cur].clone());
        cur = next[cur];
    }
    out
}

/// Validate even overwritten records. Compare only final values, in ordinal order,
/// so a batch restoring the original contents needs no revision or COW allocation.
pub(crate) fn plan_edits<T: PartialEq, E: Copy>(
    records: &[T],
    edits: &[(usize, &[T])],
    out_of_range: E,
    mut validate: impl FnMut(usize, &T, &T) -> Result<(), E>,
    mut changed: impl FnMut(usize, &T, &T),
) -> Result<Vec<Range<usize>>, E> {
    for &(first, values) in edits {
        let end = first.checked_add(values.len()).ok_or(out_of_range)?;
        let old = records.get(first..end).ok_or(out_of_range)?;
        for (offset, (old, new)) in old.iter().zip(values).enumerate() {
            validate(first + offset, old, new)?;
        }
    }

    let mut spans: Vec<Range<usize>> = Vec::new();
    let mut compare = |index: usize, new: &T| {
        let old = &records[index];
        if old == new {
            return;
        }
        changed(index, old, new);
        if let Some(last) = spans.last_mut()
            && last.end == index
        {
            last.end += 1;
        } else {
            spans.push(index..index + 1);
        }
    };
    if edits
        .windows(2)
        .all(|pair| pair[0].0 + pair[0].1.len() <= pair[1].0)
    {
        for &(first, values) in edits {
            for (index, value) in (first..).zip(values) {
                compare(index, value);
            }
        }
    } else {
        // Sweep input boundaries, never the gaps between them. The latest active
        // edit wins. Scratch space scales with the number of ranges, even for
        // overlapping edits covering the entire buffer.
        let mut events = Vec::new();
        for (order, &(first, values)) in edits.iter().enumerate() {
            if !values.is_empty() {
                events.push((first, order, true));
                events.push((first + values.len(), order, false));
            }
        }
        events.sort_unstable();
        let mut active = BTreeSet::<usize>::new();
        let mut cursor = 0;
        for (end, order, entering) in events {
            if let Some(&last) = active.last() {
                let (first, values) = edits[last];
                for index in cursor..end {
                    compare(index, &values[index - first]);
                }
            }
            cursor = end;
            if entering {
                active.insert(order);
            } else {
                active.remove(&order);
            }
        }
    }
    Ok(spans)
}

/// Replay in input order, skipping slots whose final value compares equal. Copying
/// those slots could change signed-zero bits without a corresponding GPU upload.
pub(crate) fn apply_edits<T: Copy>(
    records: &mut Arc<[T]>,
    edits: &[(usize, &[T])],
    spans: &[Range<usize>],
) {
    let records = Arc::make_mut(records);
    for &(first, values) in edits {
        let end = first + values.len();
        let start = spans.partition_point(|span| span.end <= first);
        for span in &spans[start..] {
            if span.start >= end {
                break;
            }
            let lo = first.max(span.start);
            let hi = end.min(span.end);
            records[lo..hi].copy_from_slice(&values[lo - first..hi - first]);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spread(count: usize, total: usize) -> Vec<Range<usize>> {
        assert!(count >= 2 && count <= total);
        let step = (total - 1) / (count - 1);
        (0..count)
            .map(|i| {
                let idx = if i + 1 == count { total - 1 } else { i * step };
                idx..idx + 1
            })
            .collect()
    }

    fn covers_all(merged: &[Range<usize>], exact: &[Range<usize>]) -> bool {
        exact.iter().all(|need| {
            merged
                .iter()
                .any(|have| have.start <= need.start && need.end <= have.end)
        })
    }

    #[test]
    fn history_keeps_fragmented_records_sparse_and_bounded() {
        let mut history = DirtyRevisionHistory::default();
        for (prior, count) in [(1, 64), (2, 65), (3, 128), (4, MAX_STORED_SPANS)] {
            let exact = spread(count, 50_000);
            history.record(prior, exact.clone());
            assert_eq!(history.spans(prior, prior + 1, 50_000), exact);
            assert_eq!(history.range(prior, prior + 1, 50_000), 0..50_000);
        }

        // One over the per-edit cap merges only the single smallest gap.
        let over = spread(MAX_STORED_SPANS + 1, 50_000);
        history.record(5, over.clone());
        let retained = history.spans(5, 6, 50_000);
        assert_eq!(retained.len(), MAX_STORED_SPANS);
        assert!(covers_all(&retained, &over));
        let visited: usize = retained.iter().map(|r| r.len()).sum();
        assert!(visited < 600, "expected single-gap merge, got {visited}");

        // Heavy fragmentation stays strictly capped without spanning the whole buffer.
        let dense = spread(512, 50_000);
        history.record(6, dense.clone());
        let retained = history.spans(6, 7, 50_000);
        assert_eq!(retained.len(), MAX_STORED_SPANS);
        assert!(covers_all(&retained, &dense));
        assert!(retained.iter().map(|r| r.len()).sum::<usize>() < 26_000);
        assert!(history.0.total_spans <= MAX_TOTAL_SPANS);
    }

    #[test]
    #[allow(clippy::single_range_in_vec_init)]
    fn history_retains_many_single_slot_edits_after_prior_frames_and_on_branches() {
        let mut history = DirtyRevisionHistory::default();
        for rev in 0..990u64 {
            let idx = (rev as usize * 37) % 50_000;
            history.record(rev, vec![idx..idx + 1]);
        }
        let branch = history.clone();
        let mut expected = Vec::new();
        for step in 0..128usize {
            let idx = step * 389;
            expected.push(idx..idx + 1);
            history.record(990 + step as u64, vec![idx..idx + 1]);
        }
        assert_eq!(history.spans(990, 990 + 128, 50_000), expected);
        // A forked branch keeps its own edit chain independently, while an unknown revision
        // not present on this lineage safely falls back to 0..len.
        // (Real MultiMesh sibling revisions are covered in tests/integration/multi_mesh_history.rs.)
        let mut sibling = branch;
        sibling.record(990, vec![7..8]);
        assert_eq!(history.spans(9_999, 990 + 128, 50_000), vec![0..50_000]);
        assert_eq!(sibling.spans(990, 991, 50_000), vec![7..8]);
        assert!(history.0.edits.len() <= MAX_HISTORY_LEN);
        assert!(history.0.total_spans <= MAX_TOTAL_SPANS);
        // Evicted ancestor safely returns the full range.
        assert_eq!(history.spans(0, 990 + 128, 50_000), vec![0..50_000]);
    }
}
