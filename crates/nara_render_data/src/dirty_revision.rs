use std::{
    collections::{BTreeSet, VecDeque},
    ops::Range,
    sync::Arc,
};

const HISTORY_LEN: usize = 32;
const MAX_STORED_SPANS: usize = 64;

#[derive(Clone, Debug)]
struct Edit {
    previous: u64,
    spans: Arc<[Range<usize>]>,
}

/// Each snapshot shares its lineage until the next edit. Only IDs are retained so
/// history never keeps a renderer lease or an old instance allocation alive.
/// At most 32 × 64 ranges are retained (32 KiB of range data on 64-bit targets).
#[derive(Clone, Debug, Default)]
pub(crate) struct DirtyRevisionHistory(Arc<VecDeque<Edit>>);

impl DirtyRevisionHistory {
    pub(crate) fn record(&mut self, previous: u64, mut spans: Vec<Range<usize>>) {
        debug_assert!(!spans.is_empty());
        // Collapse only the retained copy, after applying the exact write set.
        if spans.len() > MAX_STORED_SPANS {
            spans[0].end = spans.last().unwrap().end;
            spans.truncate(1);
        }
        let edits = Arc::make_mut(&mut self.0);
        if edits.len() == HISTORY_LEN {
            edits.pop_front();
        }
        edits.push_back(Edit {
            previous,
            spans: spans.into(),
        });
    }

    // Revision numbers are global, so gaps and sibling snapshots are possible.
    fn since(&self, revision: u64) -> Option<impl Iterator<Item = &Edit>> {
        let first = self.0.iter().rposition(|edit| edit.previous == revision)?;
        Some(self.0.range(first..))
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

    #[test]
    fn history_caps_fragmented_records_without_expanding_to_the_whole_buffer() {
        let mut history = DirtyRevisionHistory::default();
        let checkerboard = |n| (0..n).map(|i| 2 * i + 1..2 * i + 2).collect::<Vec<_>>();
        history.record(1, checkerboard(64));
        assert_eq!(history.spans(1, 2, 50_002), checkerboard(64));
        for (prior, count) in [(2, 65), (3, 25_000)] {
            history.record(prior, checkerboard(count));
            let expected = 1..2 * count;
            assert_eq!(history.0.back().unwrap().spans.len(), 1);
            assert_eq!(
                history.spans(prior, prior + 1, 50_002),
                std::slice::from_ref(&expected)
            );
            assert_eq!(history.range(prior, prior + 1, 50_002), expected);
        }
    }
}
