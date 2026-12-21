use std::collections::BTreeMap;

use nara_core::{Affine2, Affine3A, Color, Vec2, Vec4};
use nara_scene::spatial::{GlobalTransform, Transform};

use crate::{MultiMesh2dInstance, MultiMesh2dInstancesError, MultiMesh3dInstance};

/// A sparse, scoped write set. Repeated writes to one ordinal compose in call order.
pub struct MultiMeshBatch<'a, T> {
    original: &'a [T],
    staged: Staged<T>,
    error: Option<BatchError>,
}

pub type MultiMesh2dBatch<'a> = MultiMeshBatch<'a, MultiMesh2dInstance>;
pub type MultiMesh3dBatch<'a> = MultiMeshBatch<'a, MultiMesh3dInstance>;

pub(crate) struct Staged<T>(BTreeMap<usize, T>);

#[derive(Clone, Copy)]
pub(crate) enum BatchError {
    OutOfRange,
    UnrepresentablePlanarTransform(usize),
}

impl From<BatchError> for MultiMesh2dInstancesError {
    fn from(error: BatchError) -> Self {
        match error {
            BatchError::OutOfRange => Self::OutOfRange,
            BatchError::UnrepresentablePlanarTransform(index) => {
                Self::UnrepresentablePlanarTransform(index)
            }
        }
    }
}

impl<'a, T: Copy> MultiMeshBatch<'a, T> {
    pub(crate) fn stage(
        original: &'a [T],
        edit: impl FnOnce(&mut Self),
    ) -> Result<Staged<T>, BatchError> {
        let mut batch = Self {
            original,
            staged: Staged(BTreeMap::new()),
            error: None,
        };
        edit(&mut batch);
        batch.error.map_or(Ok(batch.staged), Err)
    }

    /// Edits one record, starting from the latest staged value for that ordinal.
    pub fn update(&mut self, index: usize, edit: impl FnOnce(&mut T)) {
        let Some(original) = self.original.get(index) else {
            self.error.get_or_insert(BatchError::OutOfRange);
            return;
        };
        edit(self.staged.0.entry(index).or_insert(*original));
    }

    pub fn set_instance(&mut self, index: usize, value: T) {
        self.update(index, |slot| *slot = value);
    }
}

impl MultiMesh2dBatch<'_> {
    /// Projects a transform into planar TRS. A rejected transform invalidates the entire batch.
    pub fn set_transform(
        &mut self,
        index: usize,
        transform: Transform,
    ) -> Result<(), MultiMesh2dInstancesError> {
        let planar = planar_trs(transform).ok_or(BatchError::UnrepresentablePlanarTransform(index));
        let (translation, rotation, scale) = match (self.original.get(index), planar) {
            (None, _) => {
                self.error.get_or_insert(BatchError::OutOfRange);
                return Err(MultiMesh2dInstancesError::OutOfRange);
            }
            (Some(_), Err(error)) => {
                self.error.get_or_insert(error);
                return Err(error.into());
            }
            (Some(_), Ok(planar)) => planar,
        };
        self.update(index, |slot| {
            slot.translation = translation;
            slot.rotation = rotation;
            slot.scale = scale;
        });
        Ok(())
    }

    pub fn set_color(&mut self, index: usize, color: Color) {
        self.update(index, |slot| slot.color = color);
    }
}

fn planar_trs(transform: Transform) -> Option<(Vec2, f32, Vec2)> {
    let (translation, x, y, _) = GlobalTransform::from_transform(transform).affine_2d_axes();
    let lengths = Vec2::new(x.x.hypot(x.y), y.x.hypot(y.y));
    if !translation.is_finite() || !lengths.is_finite() || !transform.rotation.is_finite() {
        return None;
    }
    let rotation = if lengths == Vec2::ZERO {
        0.0
    } else if lengths.x >= lengths.y {
        x.y.atan2(x.x)
    } else {
        (-y.x).atan2(y.y)
    };
    let (sin, cos) = rotation.sin_cos();
    let scale = Vec2::new(
        lengths.x.copysign(x.dot(Vec2::new(cos, sin))),
        lengths.y.copysign(y.dot(Vec2::new(-sin, cos))),
    );
    let projected = Affine2::from_scale_angle_translation(scale, rotation, translation);
    (projected.matrix2.x_axis.abs_diff_eq(x, 1e-5 * lengths.x)
        && projected.matrix2.y_axis.abs_diff_eq(y, 1e-5 * lengths.y))
    .then_some((translation, rotation, scale))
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
        MultiMesh3dInstances,
    };
    use nara_core::Vec3;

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
        let transform = Transform {
            translation: Vec3::new(12.0, 12.0, 30.0),
            ..Default::default()
        };
        mesh.edit_batch(|batch| {
            for i in [6, 3, 2, 4] {
                batch.set_transform(i, transform).unwrap();
                batch.set_color(i, Color::rgb(1.0, 0.5, 0.25));
            }
        })
        .unwrap();
        assert_eq!(mesh.instances.dirty_spans_since(before), [2..5, 6..7]);
        assert_eq!(mesh.dirty_stats().coalesced_intervals, 2);
        assert_eq!(mesh.instances.as_slice()[3].translation, transform.xy());
        assert_eq!(mesh.instances.as_slice()[3].color.g, 0.5);
        let saved = mesh.instances.clone();
        mesh.edit_batch(|batch| batch.set_transform(3, transform).unwrap())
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
    fn planar_projection_preserves_signed_columns_and_rejects_shear_atomically() {
        let mut data = MultiMesh2dInstances::new(vec![MultiMesh2dInstance::default(); 3]).unwrap();
        for transform in [
            Transform::from_rotation_x(std::f32::consts::PI),
            Transform::from_rotation_x(std::f32::consts::FRAC_PI_3),
            Transform::from_rotation_z(0.7).with_scale(Vec3::new(-2.0, 3.0, 1.0)),
        ] {
            data.edit_batch(|batch| batch.set_transform(0, transform).unwrap())
                .unwrap();
            let stored = data.as_slice()[0];
            let actual = Affine2::from_scale_angle_translation(
                stored.scale,
                stored.rotation,
                stored.translation,
            );
            let (translation, x_axis, y_axis, determinant) =
                GlobalTransform::from_transform(transform).affine_2d_axes();
            assert!(actual.matrix2.x_axis.abs_diff_eq(x_axis, 1e-5));
            assert!(actual.matrix2.y_axis.abs_diff_eq(y_axis, 1e-5));
            assert_eq!(actual.translation, translation);
            assert_eq!(
                stored.scale.element_product().is_sign_negative(),
                determinant.is_sign_negative()
            );
        }
        let saved = data.clone();
        let shear = Transform::from_rotation(nara_core::Quat::from_euler(
            nara_scene::spatial::EulerRot::XYZ,
            0.6,
            0.7,
            0.4,
        ));
        assert_eq!(
            data.edit_batch(|batch| {
                batch.set_color(1, Color::BLACK);
                assert_eq!(
                    batch.set_transform(2, shear),
                    Err(MultiMesh2dInstancesError::UnrepresentablePlanarTransform(2))
                );
            }),
            Err(MultiMesh2dInstancesError::UnrepresentablePlanarTransform(2))
        );
        assert_eq!(data, saved);
        assert_eq!(data.revision(), saved.revision());
        assert_eq!(data.dirty_stats(), saved.dirty_stats());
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
