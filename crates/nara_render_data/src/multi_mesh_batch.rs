use std::collections::BTreeMap;

use nara_core::{Affine3A, Color, Vec4};
use nara_scene::spatial::Transform2d;

use crate::{MultiMesh2dInstance, MultiMesh3dInstance};

/// A sparse, scoped write set. Repeated writes to one ordinal compose in call order.
pub struct MultiMeshBatch<'a, T> {
    original: &'a [T],
    staged: Staged<T>,
    out_of_range: bool,
}

pub type MultiMesh2dBatch<'a> = MultiMeshBatch<'a, MultiMesh2dInstance>;
pub type MultiMesh3dBatch<'a> = MultiMeshBatch<'a, MultiMesh3dInstance>;

pub(crate) struct Staged<T>(BTreeMap<usize, T>);

impl<'a, T: Copy> MultiMeshBatch<'a, T> {
    pub(crate) fn stage(original: &'a [T], edit: impl FnOnce(&mut Self)) -> Option<Staged<T>> {
        let mut batch = Self {
            original,
            staged: Staged(BTreeMap::new()),
            out_of_range: false,
        };
        edit(&mut batch);
        (!batch.out_of_range).then_some(batch.staged)
    }

    /// Edits one record, starting from the latest staged value for that ordinal.
    pub fn update(&mut self, index: usize, edit: impl FnOnce(&mut T)) {
        let Some(original) = self.original.get(index) else {
            self.out_of_range = true;
            return;
        };
        edit(self.staged.0.entry(index).or_insert(*original));
    }

    pub fn set_instance(&mut self, index: usize, value: T) {
        self.update(index, |slot| *slot = value);
    }
}

impl MultiMesh2dBatch<'_> {
    /// Copies the planar transform. Draw depth belongs to the whole mesh.
    pub fn set_transform(&mut self, index: usize, transform: Transform2d) {
        self.update(index, |slot| {
            slot.translation = transform.translation;
            slot.rotation = transform.rotation;
            slot.scale = transform.scale;
        });
    }

    pub fn set_color(&mut self, index: usize, color: Color) {
        self.update(index, |slot| slot.color = color);
    }
}

impl MultiMesh3dBatch<'_> {
    pub fn set_transform(&mut self, index: usize, transform: Affine3A) {
        self.update(index, |slot| slot.transform = transform);
    }

    pub fn set_color(&mut self, index: usize, color: Vec4) {
        self.update(index, |slot| slot.color = color);
    }
}

impl<T> Staged<T> {
    pub(crate) fn commit<E>(
        self,
        apply: impl FnOnce(&[(usize, &[T])]) -> Result<(), E>,
    ) -> Result<(), E> {
        // Pack in ordinal order so adjacent slots share one input slice. Only the
        // history may merge gaps, never the records sent to set_ranges.
        let mut values = Vec::with_capacity(self.0.len());
        let mut runs = Vec::new();
        let mut next = None;
        for (index, value) in self.0 {
            if next != Some(index) {
                runs.push((index, values.len()));
            }
            values.push(value);
            next = Some(index + 1);
        }
        let mut end = values.len();
        let mut ranges = Vec::with_capacity(runs.len());
        for (first, start) in runs.into_iter().rev() {
            ranges.push((first, &values[start..end]));
            end = start;
        }
        ranges.reverse();
        apply(&ranges)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        DirtyRevisionStats, FullFallbackReason, MultiMesh2d, MultiMesh2dInstances,
        MultiMesh2dInstancesError, MultiMesh3dInstances,
    };
    use nara_core::{Vec2, Vec3};

    #[test]
    fn scattered_brush_publishes_one_sparse_record_without_writing_gaps() {
        let mut expected = vec![MultiMesh3dInstance::default(); 4800];
        let mut data = MultiMesh3dInstances::new(expected.clone()).unwrap();
        let before = data.revision();
        data.edit_batch(|batch| {
            for i in (0..600).rev() {
                let index = i * 8;
                let transform = Affine3A::from_translation(Vec3::splat((i + 1) as f32));
                let color = Vec4::new(i as f32, -0.0, 0.5, 1.0);
                batch.set_color(index, Vec4::ZERO);
                batch.set_transform(index, transform);
                batch.set_color(index, color);
                expected[index].transform = transform;
                expected[index].color = color;
            }
        })
        .unwrap();
        let spans = data.dirty_spans_since(before);
        assert_eq!(spans.len(), 256);
        assert!(spans.iter().map(|s| s.len()).sum::<usize>() < expected.len());
        assert_eq!(data.geometry_spans_since(before), spans);
        assert_eq!(
            data.dirty_stats(),
            DirtyRevisionStats {
                sparse_commits: 1,
                coalesced_intervals: 256,
                ..Default::default()
            }
        );
        for (actual, expected) in data.as_slice().iter().zip(expected) {
            assert_eq!(
                actual.transform.to_cols_array().map(f32::to_bits),
                expected.transform.to_cols_array().map(f32::to_bits)
            );
            assert_eq!(
                actual.color.to_array().map(f32::to_bits),
                expected.color.to_array().map(f32::to_bits)
            );
        }
    }

    #[test]
    fn planar_edits_merge_neighbors_and_reject_partial_writes() {
        let mut mesh = MultiMesh2d::default().with_instances(
            MultiMesh2dInstances::new(vec![MultiMesh2dInstance::default(); 8]).unwrap(),
        );
        let before = mesh.instances.revision();
        let transform = Transform2d {
            translation: Vec2::splat(12.0),
            ..Default::default()
        };
        mesh.edit_batch(|batch| {
            for i in [6, 3, 2, 4] {
                batch.set_transform(i, transform);
                batch.set_color(i, Color::rgb(1.0, 0.5, 0.25));
            }
        })
        .unwrap();
        assert_eq!(mesh.instances.dirty_spans_since(before), [2..5, 6..7]);
        assert_eq!(mesh.dirty_stats().coalesced_intervals, 2);
        assert_eq!(
            mesh.instances.as_slice()[3].translation,
            transform.translation
        );
        assert_eq!(mesh.instances.as_slice()[3].color.g, 0.5);
        let saved = mesh.instances.clone();
        mesh.edit_batch(|batch| batch.set_transform(3, transform))
            .unwrap();
        assert_eq!(
            mesh.edit_batch(|batch| {
                batch.set_color(1, Color::rgb(0.0, 0.0, 0.0));
                batch.set_color(8, Color::WHITE);
            }),
            Err(MultiMesh2dInstancesError::OutOfRange)
        );
        assert_eq!(
            mesh.edit_batch(|batch| batch.update(2, |v| v.rotation = f32::NAN)),
            Err(MultiMesh2dInstancesError::InvalidInstance(2))
        );
        assert_eq!(mesh.instances, saved);
        assert_eq!(mesh.instances.revision(), saved.revision());
        assert_eq!(mesh.dirty_stats(), saved.dirty_stats());
    }

    #[test]
    fn evictions_and_replacements_report_the_invalidated_baseline() {
        let mut data = MultiMesh3dInstances::new(vec![MultiMesh3dInstance::default(); 4]).unwrap();
        let original = data.clone();
        for n in 0..513 {
            data.set_color_if_changed(1, Vec4::splat((n + 2) as f32))
                .unwrap();
        }
        assert_eq!(original.dirty_stats(), DirtyRevisionStats::default());
        assert_eq!(data.dirty_range_since(original.revision()), 0..4);
        assert_eq!(data.dirty_stats().full_fallbacks, 1);
        assert_eq!(
            data.dirty_stats().last_fallback_reason,
            Some(FullFallbackReason::HistoryOverflow)
        );
        data.replace_all(vec![MultiMesh3dInstance::default(); 4])
            .unwrap();
        assert_eq!(
            data.dirty_stats().last_fallback_reason,
            Some(FullFallbackReason::Reset)
        );
        data.replace_all(vec![MultiMesh3dInstance::default(); 512])
            .unwrap();
        assert_eq!(
            data.dirty_stats().last_fallback_reason,
            Some(FullFallbackReason::StructuralResize)
        );
        for n in 0..9 {
            data.edit_batch(|batch| {
                for index in (0..512).step_by(2) {
                    batch.set_color(index, Vec4::splat((n + 2) as f32));
                }
            })
            .unwrap();
        }
        assert_eq!(data.dirty_stats().full_fallbacks, 4);
        assert_eq!(
            data.dirty_stats().last_fallback_reason,
            Some(FullFallbackReason::IntervalBudgetExceeded)
        );
    }
}
