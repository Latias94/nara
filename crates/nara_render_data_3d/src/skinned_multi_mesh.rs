use std::{
    ops::Range,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
};

use nara_core::{Aabb3d, Mat4};
use nara_ecs::Component;
use nara_reflect::{ComponentCodecError, Schema};
use nara_render_data::dirty_revision::{DirtyRevisionHistory, DirtyRevisionStats};

/// Maximum joints supported per instanced skinned mesh palette.
pub const MAX_SKINNED_MULTI_MESH_JOINTS: u32 = 256;

#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum SkinnedMultiMeshError {
    #[error("joints_per_instance must be in 1..={MAX_SKINNED_MULTI_MESH_JOINTS}, got {0}")]
    InvalidJointCount(u32),
    #[error(
        "palette matrix count {matrices} is not a multiple of joints_per_instance {joints_per_instance}"
    )]
    UnalignedPaletteMatrices {
        matrices: usize,
        joints_per_instance: u32,
    },
    #[error(
        "instance palette slot {slot} at instance {instance} exceeds available palette count {palette_count}"
    )]
    PaletteSlotOutOfRange {
        instance: usize,
        slot: u32,
        palette_count: usize,
    },
    #[error("palette matrix at index {0} contains non-finite values")]
    NonFiniteMatrix(usize),
    #[error("palette matrix at index {0} is not affine")]
    NonAffineMatrix(usize),
    #[error("instance bounds length {bounds} does not match instance slot count {instances}")]
    BoundsLengthMismatch { bounds: usize, instances: usize },
    #[error("instance bounds at index {0} is invalid")]
    InvalidBounds(usize),
    #[error("skinned palette revisions are exhausted")]
    RevisionExhausted,
}

/// Runtime skinning palette buffer paired with a [`crate::MultiMesh3d`] host entity.
///
/// Stores a contiguous `[palette_count * joints_per_instance]` array of skinning matrices plus a
/// per-instance palette slot table so near units can hold unique 60 Hz palettes while distant LOD
/// crowds share quantized animation frame palettes with zero duplicate VRAM uploads.
#[derive(Clone, Debug, Default)]
pub struct SkinnedPaletteBuffer3d {
    matrices: Arc<[Mat4]>,
    instance_palette_slots: Arc<[u32]>,
    instance_bounds: Arc<[Option<Aabb3d>]>,
    joints_per_instance: u32,
    revision: u64,
    palette_revision: u64,
    mapping_revision: u64,
    bounds_revision: u64,
    palette_history: DirtyRevisionHistory,
    // Keep the last exact slot set even for highly fragmented stagger updates.
    // Older readers can conservatively use the bounded, coalesced history.
    latest_palette_edit: (u64, Arc<[Range<usize>]>),
    mapping_history: DirtyRevisionHistory,
    bounds_history: DirtyRevisionHistory,
    animation_bounds: Option<Aabb3d>,
}

fn same_matrix_bits(a: &[Mat4], b: &[Mat4]) -> bool {
    a.len() == b.len()
        && a.iter().zip(b).all(|(left, right)| {
            left.to_cols_array().map(f32::to_bits) == right.to_cols_array().map(f32::to_bits)
        })
}

impl PartialEq for SkinnedPaletteBuffer3d {
    fn eq(&self, other: &Self) -> bool {
        self.revision == other.revision
            || (self.joints_per_instance == other.joints_per_instance
                && self.instance_palette_slots == other.instance_palette_slots
                && self.animation_bounds == other.animation_bounds
                && self.instance_bounds == other.instance_bounds
                && same_matrix_bits(&self.matrices, &other.matrices))
    }
}

impl SkinnedPaletteBuffer3d {
    /// Creates an empty runtime palette buffer.
    #[must_use]
    pub fn empty() -> Self {
        Self::default()
    }

    /// Returns the flat skinning matrices `[palette_count * joints_per_instance]`.
    #[must_use]
    pub fn matrices(&self) -> &[Mat4] {
        &self.matrices
    }

    /// Returns the palette index for each instance in the paired [`crate::MultiMesh3d`].
    #[must_use]
    pub fn instance_palette_slots(&self) -> &[u32] {
        &self.instance_palette_slots
    }

    /// Returns optional per-instance conservative mesh-local deformed bounds (empty if none set).
    #[must_use]
    pub fn instance_bounds(&self) -> &[Option<Aabb3d>] {
        &self.instance_bounds
    }

    /// Returns the number of joints per palette slice (`0` when unpopulated).
    #[must_use]
    pub const fn joints_per_instance(&self) -> u32 {
        self.joints_per_instance
    }

    /// Returns the number of distinct palette slices currently resident in [`Self::matrices`].
    #[must_use]
    pub fn palette_count(&self) -> usize {
        self.matrices
            .len()
            .checked_div(self.joints_per_instance as usize)
            .unwrap_or(0)
    }

    /// Returns the monotonic revision stamped on every committed palette or mapping change.
    #[must_use]
    pub const fn revision(&self) -> u64 {
        self.revision
    }

    /// Revision of the packed joint matrices, independent of placement and mapping.
    #[must_use]
    pub fn palette_revision(&self) -> u64 {
        self.palette_revision
    }

    #[must_use]
    pub fn mapping_revision(&self) -> u64 {
        self.mapping_revision
    }

    #[must_use]
    pub fn bounds_revision(&self) -> u64 {
        self.bounds_revision
    }

    /// Mesh-local envelope for the entire animation. Extraction checks each changed
    /// palette and falls back to its actual bounds if it escapes this envelope.
    #[must_use]
    pub fn animation_bounds(&self) -> Option<Aabb3d> {
        self.animation_bounds
    }

    pub fn set_animation_bounds(
        &mut self,
        bounds: Option<Aabb3d>,
    ) -> Result<(), SkinnedMultiMeshError> {
        if self.animation_bounds != bounds {
            self.revision = next_palette_revision()?;
            self.animation_bounds = bounds;
            self.bounds_revision = self.revision;
            self.bounds_history = DirtyRevisionHistory::default();
        }
        Ok(())
    }

    /// Number and extent of changes to the instance mapping.
    #[must_use]
    pub fn dirty_stats(&self) -> DirtyRevisionStats {
        self.mapping_history.dirty_stats()
    }

    /// Ranges in palette slots, not matrix or instance indices.
    #[must_use]
    pub fn palette_spans_since(&self, revision: u64) -> Vec<Range<usize>> {
        if revision != 0 && revision == self.latest_palette_edit.0 {
            return self.latest_palette_edit.1.to_vec();
        }
        self.palette_history
            .spans(revision, self.palette_revision, self.palette_count())
    }

    #[must_use]
    pub fn mapping_spans_since(&self, revision: u64) -> Vec<Range<usize>> {
        self.mapping_history.spans(
            revision,
            self.mapping_revision,
            self.instance_palette_slots.len(),
        )
    }

    #[must_use]
    pub fn bounds_spans_since(&self, revision: u64) -> Vec<Range<usize>> {
        self.bounds_history.spans(
            revision,
            self.bounds_revision,
            self.instance_palette_slots.len(),
        )
    }

    /// Replaces all unique per-instance palettes (1:1 mapping: instance `i` -> palette slot `i`).
    pub fn set_unique_palettes(
        &mut self,
        joints_per_instance: u32,
        matrices: impl Into<Arc<[Mat4]>>,
        instance_bounds: impl Into<Arc<[Option<Aabb3d>]>>,
    ) -> Result<(), SkinnedMultiMeshError> {
        let matrices = matrices.into();
        validate_joint_count(joints_per_instance)?;
        let joints = joints_per_instance as usize;
        if !matrices.len().is_multiple_of(joints) {
            return Err(SkinnedMultiMeshError::UnalignedPaletteMatrices {
                matrices: matrices.len(),
                joints_per_instance,
            });
        }
        let palette_count = matrices.len() / joints;
        let slots: Arc<[u32]> = (0..palette_count as u32).collect();
        self.set_shared_palettes(joints_per_instance, matrices, slots, instance_bounds)
    }

    /// Replaces the palette storage and per-instance slot mapping atomically.
    ///
    /// Pass an empty slice for `instance_bounds` if conservative bounds are supplied on
    /// `MultiMesh3dInstance::bounds` or computed by the renderer from the palette matrices.
    pub fn set_shared_palettes(
        &mut self,
        joints_per_instance: u32,
        matrices: impl Into<Arc<[Mat4]>>,
        instance_palette_slots: impl Into<Arc<[u32]>>,
        instance_bounds: impl Into<Arc<[Option<Aabb3d>]>>,
    ) -> Result<(), SkinnedMultiMeshError> {
        validate_joint_count(joints_per_instance)?;
        let matrices = matrices.into();
        let instance_palette_slots = instance_palette_slots.into();
        let instance_bounds = instance_bounds.into();
        let joints = joints_per_instance as usize;
        if !matrices.len().is_multiple_of(joints) {
            return Err(SkinnedMultiMeshError::UnalignedPaletteMatrices {
                matrices: matrices.len(),
                joints_per_instance,
            });
        }
        let palette_count = matrices.len() / joints;
        let resized = self.joints_per_instance != joints_per_instance
            || self.palette_count() != palette_count;
        let mut changed: Vec<Range<usize>> = Vec::new();
        if resized || !Arc::ptr_eq(&matrices, &self.matrices) {
            for (slot, block) in matrices.chunks_exact(joints).enumerate() {
                let start = slot * joints;
                if self.joints_per_instance == joints_per_instance
                    && start < self.matrices.len()
                    && same_matrix_bits(block, &self.matrices[start..start + joints])
                {
                    continue;
                }
                for (offset, matrix) in block.iter().enumerate() {
                    if !matrix.is_finite() {
                        return Err(SkinnedMultiMeshError::NonFiniteMatrix(start + offset));
                    }
                    if matrix.row(3) != nara_core::Vec4::W {
                        return Err(SkinnedMultiMeshError::NonAffineMatrix(start + offset));
                    }
                }
                if let Some(last) = changed.last_mut()
                    && last.end == slot
                {
                    last.end += 1;
                } else {
                    changed.push(slot..slot + 1);
                }
            }
        }
        let remap = self.instance_palette_slots != instance_palette_slots;
        if remap || palette_count < self.palette_count() {
            for (instance, &slot) in instance_palette_slots.iter().enumerate() {
                if (slot as usize) >= palette_count {
                    return Err(SkinnedMultiMeshError::PaletteSlotOutOfRange {
                        instance,
                        slot,
                        palette_count,
                    });
                }
            }
        }
        if !instance_bounds.is_empty() && instance_bounds.len() != instance_palette_slots.len() {
            return Err(SkinnedMultiMeshError::BoundsLengthMismatch {
                bounds: instance_bounds.len(),
                instances: instance_palette_slots.len(),
            });
        }
        for (index, bounds) in instance_bounds.iter().enumerate() {
            if let Some(aabb) = bounds
                && (!aabb.min().is_finite()
                    || !aabb.max().is_finite()
                    || aabb.min().x > aabb.max().x
                    || aabb.min().y > aabb.max().y
                    || aabb.min().z > aabb.max().z)
            {
                return Err(SkinnedMultiMeshError::InvalidBounds(index));
            }
        }
        let bounds_changed = self.instance_bounds != instance_bounds;
        if !resized && changed.is_empty() && !remap && !bounds_changed {
            return Ok(());
        }
        // All validation precedes publication. A resize severs the old index lineage.
        let revision = next_palette_revision()?;
        if resized || !changed.is_empty() {
            // Shrinking can leave an unchanged prefix (an exact, empty edit).
            // Discard older histories so no reader can index past the new end.
            if resized {
                self.palette_history = DirtyRevisionHistory::default();
            } else {
                self.palette_history
                    .record(self.palette_revision, changed.clone());
            }
            self.latest_palette_edit = (self.palette_revision, changed.into());
            self.palette_revision = revision;
            self.matrices = matrices;
            self.joints_per_instance = joints_per_instance;
        }
        if remap {
            record_changes(
                &mut self.mapping_history,
                self.mapping_revision,
                &self.instance_palette_slots,
                &instance_palette_slots,
            );
            self.mapping_revision = revision;
            self.instance_palette_slots = instance_palette_slots;
        }
        if bounds_changed {
            record_changes(
                &mut self.bounds_history,
                self.bounds_revision,
                &self.instance_bounds,
                &instance_bounds,
            );
            self.bounds_revision = revision;
            self.instance_bounds = instance_bounds;
        }
        self.revision = revision;
        Ok(())
    }

    /// Clears the runtime palette and mapping, preserving the configured animation envelope.
    pub fn clear(&mut self) -> Result<(), SkinnedMultiMeshError> {
        if self.joints_per_instance != 0 {
            let revision = next_palette_revision()?;
            *self = Self {
                revision,
                palette_revision: revision,
                mapping_revision: revision,
                bounds_revision: revision,
                animation_bounds: self.animation_bounds,
                ..Self::default()
            };
        }
        Ok(())
    }
}

fn record_changes<T: PartialEq>(
    history: &mut DirtyRevisionHistory,
    previous: u64,
    old: &[T],
    new: &[T],
) {
    if old.len() != new.len() {
        let stats = history.dirty_stats();
        *history = DirtyRevisionHistory::default();
        history.inherit_stats(stats, true);
    } else {
        history.record_indices(previous, (0..new.len()).filter(|&i| old[i] != new[i]));
    }
}

/// Companion component attached alongside [`crate::MultiMesh3d`] to supply per-instance GPU
/// skinning palettes for animated crowds without spawning per-bone ECS entities.
///
/// Reuses the host [`crate::MultiMesh3d`]'s mesh, material, LODs, instance transforms, asset
/// cooking validation, and motion-history ordinal contract while holding the runtime skinning
/// palettes separately (`#[schema(skip)]`, rebuilt after load by the animation evaluator).
#[derive(Clone, Debug, Default, PartialEq, Component, Schema)]
#[schema(
    id = "nara.SkinnedMultiMesh3d",
    version = 1,
    group = "Rendering",
    default,
    authoring_initial,
    validate = Self::validate
)]
pub struct SkinnedMultiMesh3d {
    /// Joints per instance palette (`0` when unconfigured; active range `1..=256`).
    #[schema(default)]
    pub joints_per_instance: u32,
    /// Runtime skinning palettes and per-instance slot indices (rebuilt at runtime).
    #[schema(skip)]
    pub palettes: SkinnedPaletteBuffer3d,
}

impl SkinnedMultiMesh3d {
    /// Creates an empty companion component configured for `joints_per_instance` joints.
    pub fn new(joints_per_instance: u32) -> Result<Self, SkinnedMultiMeshError> {
        validate_joint_count(joints_per_instance)?;
        Ok(Self {
            joints_per_instance,
            palettes: SkinnedPaletteBuffer3d::empty(),
        })
    }

    /// Validates the serialized configuration fields.
    pub fn validate(&self) -> Result<(), ComponentCodecError> {
        if self.joints_per_instance > MAX_SKINNED_MULTI_MESH_JOINTS {
            return Err(ComponentCodecError::invalid_field(
                "joints_per_instance",
                "at most 256 joints per instanced skinned mesh",
            ));
        }
        Ok(())
    }

    /// Returns the active joint count per palette (`0` if unconfigured or empty).
    #[must_use]
    pub fn active_joints_per_instance(&self) -> u32 {
        if self.palettes.joints_per_instance() > 0 {
            self.palettes.joints_per_instance()
        } else {
            self.joints_per_instance
        }
    }
}

fn validate_joint_count(joints_per_instance: u32) -> Result<(), SkinnedMultiMeshError> {
    if joints_per_instance == 0 || joints_per_instance > MAX_SKINNED_MULTI_MESH_JOINTS {
        return Err(SkinnedMultiMeshError::InvalidJointCount(
            joints_per_instance,
        ));
    }
    Ok(())
}

static NEXT_PALETTE_REVISION: AtomicU64 = AtomicU64::new(1);

fn next_palette_revision() -> Result<u64, SkinnedMultiMeshError> {
    NEXT_PALETTE_REVISION
        .try_update(Ordering::Relaxed, Ordering::Relaxed, |current| {
            current.checked_add(1)
        })
        .map_err(|_| SkinnedMultiMeshError::RevisionExhausted)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn equal_palettes_ignore_revision_and_skip_runtime_state_on_round_trip() {
        let mut a = SkinnedMultiMesh3d::new(1).unwrap();
        let mut b = a.clone();
        for value in [&mut a, &mut b] {
            value
                .palettes
                .set_shared_palettes(1, vec![Mat4::IDENTITY], vec![0], vec![])
                .unwrap();
        }
        assert_ne!(a.palettes.revision(), b.palettes.revision());
        assert_eq!(a, b);
        let mut invalid = Mat4::IDENTITY;
        invalid.x_axis.w = 0.5;
        assert_eq!(
            a.palettes
                .set_shared_palettes(1, vec![invalid], vec![0], vec![]),
            Err(SkinnedMultiMeshError::NonAffineMatrix(0))
        );
        assert_eq!(a, b);
        let encoded = a.encode_component().unwrap();
        let decoded = SkinnedMultiMesh3d::decode_component((&encoded).into()).unwrap();
        assert_eq!(decoded, SkinnedMultiMesh3d::new(1).unwrap());
        assert_eq!(decoded.encode_component().unwrap(), encoded);
        assert_ne!(decoded, a);
    }

    #[test]
    fn shared_palettes_validate_alignment_slots_and_track_revisions() {
        let mut buf = SkinnedPaletteBuffer3d::empty();
        assert_eq!(buf.revision(), 0);

        let matrices = vec![Mat4::IDENTITY; 4]; // 2 palettes * 2 joints
        buf.set_shared_palettes(2, matrices, vec![0, 1, 0, 1], vec![])
            .unwrap();
        assert_eq!(buf.palette_count(), 2);
        assert_eq!(buf.joints_per_instance(), 2);
        assert_eq!(buf.instance_palette_slots(), &[0, 1, 0, 1]);
        let r1 = buf.revision();
        assert!(r1 > 0);
        assert_eq!(buf.mapping_spans_since(r1), Vec::<Range<usize>>::new());
        assert_eq!(buf.mapping_spans_since(0), vec![0..4]);

        assert!(matches!(
            buf.set_shared_palettes(2, vec![Mat4::IDENTITY; 3], vec![0], vec![]),
            Err(SkinnedMultiMeshError::UnalignedPaletteMatrices { .. })
        ));
        assert!(matches!(
            buf.set_shared_palettes(2, vec![Mat4::IDENTITY; 2], vec![1], vec![]),
            Err(SkinnedMultiMeshError::PaletteSlotOutOfRange { slot: 1, .. })
        ));
        assert!(matches!(
            SkinnedMultiMesh3d::new(0),
            Err(SkinnedMultiMeshError::InvalidJointCount(0))
        ));
        assert!(matches!(
            SkinnedMultiMesh3d::new(MAX_SKINNED_MULTI_MESH_JOINTS + 1),
            Err(SkinnedMultiMeshError::InvalidJointCount(_))
        ));
    }

    #[test]
    fn independent_snapshots_compare_signed_zero_by_bits() {
        let snapshot = |zero| {
            let mut matrix = Mat4::IDENTITY;
            matrix.x_axis.y = zero;
            let mut buffer = SkinnedPaletteBuffer3d::empty();
            buffer.set_unique_palettes(1, [matrix], []).unwrap();
            buffer
        };
        let positive = snapshot(0.0);
        let same = snapshot(0.0);
        let negative = snapshot(-0.0);
        assert_ne!(positive.revision(), same.revision());
        assert_eq!(positive, same);
        assert_ne!(positive, negative);
    }

    #[test]
    fn publication_tracks_slots_mapping_and_bounds_independently_and_atomically() {
        use nara_core::Vec3;
        let mut buf = SkinnedPaletteBuffer3d::default();
        let mut matrices = vec![Mat4::IDENTITY; 8];
        let mut slots = vec![0, 1, 2, 3, 1, 2];
        let publish = |buf: &mut SkinnedPaletteBuffer3d, matrices: &[Mat4], slots: &[u32]| {
            buf.set_shared_palettes(2, matrices, slots, Vec::new())
        };
        publish(&mut buf, &matrices, &slots).unwrap();
        let (initial, mapping) = (buf.palette_revision(), buf.mapping_revision());
        publish(&mut buf, &matrices, &slots).unwrap();
        assert_eq!(buf.revision(), initial);
        matrices[3] = Mat4::from_translation(Vec3::X);
        matrices[6].x_axis.y = -0.;
        publish(&mut buf, &matrices, &slots).unwrap();
        let changed = buf.palette_revision();
        assert_ne!(changed, initial);
        assert_eq!(buf.palette_spans_since(initial), [1..2, 3..4]);
        assert_eq!(buf.mapping_revision(), mapping);
        slots[0] = 3;
        slots[5] = 1;
        publish(&mut buf, &matrices, &slots).unwrap();
        assert_eq!(buf.mapping_spans_since(mapping), [0..1, 5..6]);
        assert_eq!(buf.palette_revision(), changed);
        let mapped = buf.mapping_revision();
        let mut bounds = vec![None; slots.len()];
        buf.set_shared_palettes(2, matrices.clone(), slots.clone(), bounds.clone())
            .unwrap();
        let before = buf.bounds_revision();
        bounds[3] = Aabb3d::new(Vec3::ZERO, Vec3::ONE);
        buf.set_shared_palettes(2, matrices.clone(), slots.clone(), bounds)
            .unwrap();
        assert_eq!(buf.bounds_spans_since(before), vec![3..4]);
        assert_eq!(
            (buf.mapping_revision(), buf.palette_revision()),
            (mapped, changed)
        );
        let snapshot = buf.clone();
        assert!(matches!(
            publish(&mut buf, &matrices[..6], &slots),
            Err(SkinnedMultiMeshError::PaletteSlotOutOfRange { .. })
        ));
        matrices[7].w_axis.x = f32::NAN;
        assert_eq!(
            publish(&mut buf, &matrices, &slots),
            Err(SkinnedMultiMeshError::NonFiniteMatrix(7))
        );
        assert_eq!(snapshot.revision(), buf.revision());
        assert_eq!(snapshot.matrices(), buf.matrices());
        assert_eq!(snapshot.instance_bounds(), buf.instance_bounds());
    }
}
