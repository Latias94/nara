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
    history: DirtyRevisionHistory,
}

impl PartialEq for SkinnedPaletteBuffer3d {
    fn eq(&self, other: &Self) -> bool {
        self.revision == other.revision
            || (self.joints_per_instance == other.joints_per_instance
                && self.instance_palette_slots == other.instance_palette_slots
                && self.instance_bounds == other.instance_bounds
                && self.matrices == other.matrices)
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

    /// Returns dirty-history diagnostics.
    #[must_use]
    pub fn dirty_stats(&self) -> DirtyRevisionStats {
        self.history.dirty_stats()
    }

    /// Returns sorted disjoint instance spans whose palette or mapping changed since `revision`.
    #[must_use]
    pub fn dirty_spans_since(&self, revision: u64) -> Vec<Range<usize>> {
        self.history
            .spans(revision, self.revision, self.instance_palette_slots.len())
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
        for (index, matrix) in matrices.iter().enumerate() {
            if !matrix.is_finite() {
                return Err(SkinnedMultiMeshError::NonFiniteMatrix(index));
            }
            if matrix.row(3) != nara_core::Vec4::W {
                return Err(SkinnedMultiMeshError::NonAffineMatrix(index));
            }
        }
        for (instance, &slot) in instance_palette_slots.iter().enumerate() {
            if (slot as usize) >= palette_count {
                return Err(SkinnedMultiMeshError::PaletteSlotOutOfRange {
                    instance,
                    slot,
                    palette_count,
                });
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
        let revision = next_palette_revision()?;
        let resized = self.instance_palette_slots.len() != instance_palette_slots.len();
        let stats = self.history.dirty_stats();
        let mut history = DirtyRevisionHistory::default();
        history.inherit_stats(stats, resized);
        if !instance_palette_slots.is_empty() {
            history.record(
                self.revision,
                std::iter::once(0..instance_palette_slots.len()).collect(),
            );
        }
        self.matrices = matrices;
        self.instance_palette_slots = instance_palette_slots;
        self.instance_bounds = instance_bounds;
        self.joints_per_instance = joints_per_instance;
        self.revision = revision;
        self.history = history;
        Ok(())
    }

    /// Clears the runtime palette data and stamps a new revision if non-empty.
    pub fn clear(&mut self) -> Result<(), SkinnedMultiMeshError> {
        if self.matrices.is_empty() && self.instance_palette_slots.is_empty() {
            return Ok(());
        }
        let revision = next_palette_revision()?;
        let stats = self.history.dirty_stats();
        let mut history = DirtyRevisionHistory::default();
        history.inherit_stats(stats, true);
        self.matrices = Arc::from([]);
        self.instance_palette_slots = Arc::from([]);
        self.instance_bounds = Arc::from([]);
        self.joints_per_instance = 0;
        self.revision = revision;
        self.history = history;
        Ok(())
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
        assert_eq!(buf.dirty_spans_since(r1), Vec::<Range<usize>>::new());
        assert_eq!(buf.dirty_spans_since(0), vec![0..4]);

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
}
