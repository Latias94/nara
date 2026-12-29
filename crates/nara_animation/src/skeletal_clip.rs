//! Compressed skeletal animation (`PCLIP`) and streaming pose database (`PDB0`/`PBCK`) runtime
//! backed by `prepose 0.3.0`, with zero-staging handoff into `afterpose 0.3.0`.

use std::{collections::BTreeMap, sync::Arc, time::Duration};

use nara_core::{Affine3A, Mat4, Quat, Vec3};
use nara_scene_data::spatial::Transform as NaraTransform;
use prepose::{
    BulkChunkView, BulkTier, ChunkProvider, ClipBindingRef, ClipError, ClipHeader, ClipView,
    CompiledLodMask, DatabaseError, DatabaseLimits, DatabaseView, FkError, JointVelocity,
    LocalPose, LocalPoseRef, PoseWriter, RootMotionDelta, RootTime, SampleError, SampleTier,
    SampleTime, ScaleInheritance, SkeletonView, ValidationLimits, VelocityWriter, local_to_model,
    root_time_from_seconds_f64, sample_time_from_seconds_f64,
};

/// Default joint budget for far-field LOD crowd skinning fast-lanes.
pub const DEFAULT_LOD_FAST_LANE_BONES: usize = 16;

// Compile-time ABI parity check between `prepose::Transform` and `afterpose::Transform`.
const _: () = {
    assert!(core::mem::size_of::<prepose::Transform>() == 48);
    assert!(core::mem::size_of::<afterpose::Transform>() == 48);
    assert!(core::mem::align_of::<prepose::Transform>() == 16);
    assert!(core::mem::align_of::<afterpose::Transform>() == 16);
    assert!(
        core::mem::offset_of!(prepose::Transform, translation)
            == core::mem::offset_of!(afterpose::Transform, translation)
    );
    assert!(
        core::mem::offset_of!(prepose::Transform, rotation)
            == core::mem::offset_of!(afterpose::Transform, rotation)
    );
    assert!(
        core::mem::offset_of!(prepose::Transform, scale)
            == core::mem::offset_of!(afterpose::Transform, scale)
    );
};

/// Converts a `prepose::Transform` into an ABI-identical `afterpose::Transform`.
#[inline]
#[must_use]
pub const fn prepose_to_afterpose_transform(t: prepose::Transform) -> afterpose::Transform {
    afterpose::Transform::new(t.translation, t.rotation, t.scale)
}

/// Converts an `afterpose::Transform` into an ABI-identical `prepose::Transform`.
#[inline]
#[must_use]
pub const fn afterpose_to_prepose_transform(t: afterpose::Transform) -> prepose::Transform {
    prepose::Transform::new(t.translation, t.rotation, t.scale)
}

/// Converts a Nara spatial `Transform` into an `afterpose::Transform`.
#[inline]
#[must_use]
pub fn nara_to_afterpose_transform(t: NaraTransform) -> afterpose::Transform {
    afterpose::Transform::new(t.translation, t.orientation(), t.scale)
}

/// Converts an `afterpose::Transform` into a Nara spatial `Transform`.
#[inline]
#[must_use]
pub const fn afterpose_to_nara_transform(t: afterpose::Transform) -> NaraTransform {
    NaraTransform {
        translation: t.translation,
        rotation: t.rotation,
        scale: t.scale,
    }
}

/// Converts a Nara spatial `Transform` into a `prepose::Transform`.
#[inline]
#[must_use]
pub fn nara_to_prepose_transform(t: NaraTransform) -> prepose::Transform {
    prepose::Transform::new(t.translation, t.orientation(), t.scale)
}

/// Converts a `prepose::Transform` into a Nara spatial `Transform`.
#[inline]
#[must_use]
pub const fn prepose_to_nara_transform(t: prepose::Transform) -> NaraTransform {
    NaraTransform {
        translation: t.translation,
        rotation: t.rotation,
        scale: t.scale,
    }
}

/// Zero-staging [`prepose::PoseWriter`] writing decompressed joint transforms directly into
/// a contiguous 48-byte `afterpose::Transform` buffer (e.g. inside `afterpose::Pose::mutate_locals_all`).
pub struct AfterposePoseWriter<'a>(pub &'a mut [afterpose::Transform]);

impl PoseWriter for AfterposePoseWriter<'_> {
    #[inline]
    fn expected_len(&self) -> Option<usize> {
        Some(self.0.len())
    }

    #[inline]
    fn write_rotation(&mut self, joint: usize, rotation: Quat) {
        self.0[joint].rotation = rotation;
    }

    #[inline]
    fn write_translation(&mut self, joint: usize, translation: Vec3) {
        self.0[joint].translation = translation;
    }

    #[inline]
    fn write_scale(&mut self, joint: usize, scale: Vec3) {
        self.0[joint].scale = scale;
    }

    #[inline]
    fn write_transform(&mut self, joint: usize, transform: prepose::Transform) {
        self.0[joint] = prepose_to_afterpose_transform(transform);
    }
}

/// Zero-staging [`prepose::VelocityWriter`] writing analytic joint velocities directly into
/// an `afterpose::JointVelocity` buffer for velocity-continuous inertialization.
pub struct AfterposeVelocityWriter<'a>(pub &'a mut [afterpose::JointVelocity]);

impl VelocityWriter for AfterposeVelocityWriter<'_> {
    #[inline]
    fn expected_len(&self) -> Option<usize> {
        Some(self.0.len())
    }

    #[inline]
    fn write_velocity(&mut self, joint: usize, velocity: JointVelocity) {
        self.0[joint] = afterpose::JointVelocity {
            linear: velocity.linear,
            angular: velocity.angular,
        };
    }
}

/// Validated `PCLIP` v0.1 compressed skeletal clip asset backed by `prepose 0.3.0`.
#[derive(Clone, Debug)]
pub struct SkeletalClipAsset {
    bytes: Arc<[u8]>,
    header: ClipHeader,
    limits: ValidationLimits,
    joint_names: Arc<[String]>,
    scalar_names: Arc<[String]>,
}

impl PartialEq for SkeletalClipAsset {
    fn eq(&self, other: &Self) -> bool {
        self.bytes == other.bytes
            && self.joint_names == other.joint_names
            && self.scalar_names == other.scalar_names
    }
}

impl Eq for SkeletalClipAsset {}

impl SkeletalClipAsset {
    /// Zero-copy validation of a `PCLIP` v0.1 byte slice using default safety limits.
    pub fn validate_bytes(bytes: &[u8]) -> Result<(), ClipError> {
        Self::validate_bytes_with_limits(bytes, ValidationLimits::default())
    }

    /// Zero-copy validation of a `PCLIP` v0.1 byte slice under explicit resource limits.
    pub fn validate_bytes_with_limits(
        bytes: &[u8],
        limits: ValidationLimits,
    ) -> Result<(), ClipError> {
        ClipView::parse_with_limits(bytes, limits).map(|_| ())
    }

    /// Parses and validates an owned `PCLIP` v0.1 byte buffer using default safety limits.
    pub fn from_bytes(bytes: impl Into<Arc<[u8]>>) -> Result<Self, ClipError> {
        Self::from_bytes_with_limits(bytes, ValidationLimits::default())
    }

    /// Parses and validates an owned `PCLIP` v0.1 byte buffer under explicit resource limits.
    pub fn from_bytes_with_limits(
        bytes: impl Into<Arc<[u8]>>,
        limits: ValidationLimits,
    ) -> Result<Self, ClipError> {
        let bytes = bytes.into();
        let view = ClipView::parse_with_limits(&bytes, limits)?;
        let header = *view.header();
        Ok(Self {
            bytes,
            header,
            limits: ValidationLimits {
                verify_checksum: false,
                ..limits
            },
            joint_names: Arc::from([]),
            scalar_names: Arc::from([]),
        })
    }

    /// Attaches authored joint names (in clip track order) for diagnostics and lookup.
    #[must_use]
    pub fn with_joint_names(mut self, names: impl Into<Arc<[String]>>) -> Self {
        self.joint_names = names.into();
        self
    }

    /// Attaches authored scalar / morph curve names (in Section `[6]` track order).
    #[must_use]
    pub fn with_scalar_names(mut self, names: impl Into<Arc<[String]>>) -> Self {
        self.scalar_names = names.into();
        self
    }

    /// Borrows a zero-copy validated [`prepose::ClipView`] over the underlying `PCLIP` bytes.
    #[inline]
    #[must_use]
    pub fn view(&self) -> ClipView<'_> {
        ClipView::parse_with_limits(&self.bytes, self.limits)
            .expect("SkeletalClipAsset bytes were validated on construction")
    }

    /// Underlying immutable `PCLIP` bytes.
    #[inline]
    #[must_use]
    pub fn as_bytes(&self) -> &[u8] {
        &self.bytes
    }

    /// Parsed `pclip` v0.1 header.
    #[inline]
    #[must_use]
    pub const fn header(&self) -> &ClipHeader {
        &self.header
    }

    /// Number of skeletal joints stored in this clip.
    #[inline]
    #[must_use]
    pub const fn joint_count(&self) -> usize {
        self.header.joint_count as usize
    }

    /// Number of scalar / morph / IK curves stored in Section `[6]`.
    #[inline]
    #[must_use]
    pub const fn scalar_count(&self) -> usize {
        self.header.scalar_track_count as usize
    }

    /// Number of logical uniform-grid frames.
    #[inline]
    #[must_use]
    pub const fn logical_frames(&self) -> u32 {
        self.header.logical_frames
    }

    /// Whether the clip loops across its seam (`N - 1 -> 0`).
    #[inline]
    #[must_use]
    pub const fn is_looping(&self) -> bool {
        self.header.is_loop_wrap()
    }

    /// Whether a Section `[5]` root motion track is present.
    #[inline]
    #[must_use]
    pub const fn has_root_motion(&self) -> bool {
        self.header.has_root_motion()
    }

    /// Authored joint names, if provided.
    #[inline]
    #[must_use]
    pub fn joint_names(&self) -> &[String] {
        &self.joint_names
    }

    /// Authored scalar / morph curve names, if provided.
    #[inline]
    #[must_use]
    pub fn scalar_names(&self) -> &[String] {
        &self.scalar_names
    }

    /// Looks up a scalar / morph curve index by authored name.
    #[must_use]
    pub fn scalar_index(&self, name: &str) -> Option<usize> {
        self.scalar_names.iter().position(|entry| entry == name)
    }

    /// Clip duration in seconds (`f64`).
    /// Looping clips span `logical_frames / rate`; non-looping clips span `(logical_frames - 1) / rate`.
    #[must_use]
    pub fn duration_secs_f64(&self) -> f64 {
        let frames = self.header.logical_frames;
        if frames == 0 {
            return 0.0;
        }
        let span = if self.header.is_loop_wrap() {
            frames
        } else {
            frames.saturating_sub(1)
        };
        f64::from(span) / self.header.sample_rate_f64()
    }

    /// Clip duration as [`Duration`].
    #[must_use]
    pub fn duration(&self) -> Duration {
        Duration::try_from_secs_f64(self.duration_secs_f64()).unwrap_or(Duration::ZERO)
    }

    /// Converts seconds to a deterministic `prepose::SampleTime`.
    pub fn sample_time(&self, seconds: f64) -> Result<SampleTime, SampleError> {
        sample_time_from_seconds_f64(&self.header, seconds)
    }

    /// Converts seconds to a cycle-aware `prepose::RootTime`.
    pub fn root_time(&self, seconds: f64) -> Result<RootTime, SampleError> {
        root_time_from_seconds_f64(&self.header, seconds)
    }

    /// Samples root translation and rotation within the primary cycle.
    pub fn sample_root(&self, seconds: f64) -> Result<(Vec3, Quat), SampleError> {
        let time = self.sample_time(seconds)?;
        self.view().sample_root(time)
    }

    /// Samples cycle-aware SE(3) root motion delta between `from_sec` and `to_sec`.
    pub fn sample_root_delta(
        &self,
        from_sec: f64,
        to_sec: f64,
    ) -> Result<RootMotionDelta, SampleError> {
        let from = self.root_time(from_sec)?;
        let to = self.root_time(to_sec)?;
        self.view().sample_root_delta(from, to)
    }

    /// Samples cycle-aware SE(3) root motion delta between exact `RootTime` instants.
    pub fn sample_root_delta_times(
        &self,
        from: RootTime,
        to: RootTime,
    ) -> Result<RootMotionDelta, SampleError> {
        self.view().sample_root_delta(from, to)
    }

    /// Samples all Section `[6]` scalar / morph curves at `seconds`.
    pub fn sample_scalars(&self, seconds: f64, out: &mut [f32]) -> Result<(), SampleError> {
        let time = self.sample_time(seconds)?;
        self.view().sample_scalars(time, out)
    }

    /// Samples one Section `[6]` scalar / morph curve at `seconds`.
    pub fn sample_scalar(&self, seconds: f64, index: usize) -> Result<f32, SampleError> {
        let time = self.sample_time(seconds)?;
        self.view().sample_scalar(time, index)
    }

    /// Decompresses directly into any [`prepose::PoseWriter`].
    pub fn sample_pose_writer<W: PoseWriter + ?Sized>(
        &self,
        seconds: f64,
        binding: ClipBindingRef<'_>,
        rest: Option<LocalPoseRef<'_>>,
        writer: &mut W,
    ) -> Result<(), SampleError> {
        let time = self.sample_time(seconds)?;
        self.view().sample_pose_writer(time, binding, rest, writer)
    }

    /// Single-pass zero-staging decompression directly into a slice of 48-byte `afterpose::Transform`s.
    pub fn sample_into_afterpose(
        &self,
        seconds: f64,
        binding: ClipBindingRef<'_>,
        rest: Option<LocalPoseRef<'_>>,
        out: &mut [afterpose::Transform],
    ) -> Result<(), SampleError> {
        let time = self.sample_time(seconds)?;
        let view = self.view();
        Self::sample_view_into_afterpose(&view, time, binding, rest, out)
    }

    /// Samples an already-parsed [`ClipView`] directly into 48-byte `afterpose::Transform`s without
    /// re-parsing or re-validating the underlying `PCLIP` container.
    pub(crate) fn sample_view_into_afterpose(
        view: &ClipView<'_>,
        time: SampleTime,
        binding: ClipBindingRef<'_>,
        rest: Option<LocalPoseRef<'_>>,
        out: &mut [afterpose::Transform],
    ) -> Result<(), SampleError> {
        let mut writer = AfterposePoseWriter(out);
        view.sample_pose_writer(time, binding, rest, &mut writer)
    }

    /// Single-pass decompression + analytic velocity output directly into `afterpose` buffers.
    pub fn sample_into_afterpose_with_velocity(
        &self,
        seconds: f64,
        binding: ClipBindingRef<'_>,
        rest: Option<LocalPoseRef<'_>>,
        out: &mut [afterpose::Transform],
        velocities: &mut [afterpose::JointVelocity],
    ) -> Result<(), SampleError> {
        let time = self.sample_time(seconds)?;
        let mut pose_writer = AfterposePoseWriter(out);
        let mut vel_writer = AfterposeVelocityWriter(velocities);
        self.view().sample_pose_writer_with_velocity(
            time,
            binding,
            rest,
            &mut pose_writer,
            &mut vel_writer,
        )
    }

    /// Single-pass decompression directly into an `afterpose::Pose`, invalidating its FK cache.
    pub fn sample_into_pose(
        &self,
        seconds: f64,
        binding: ClipBindingRef<'_>,
        rest: Option<LocalPoseRef<'_>>,
        pose: &mut afterpose::Pose,
    ) -> Result<(), SampleError> {
        let time = self.sample_time(seconds)?;
        let mut result = Ok(());
        let view = self.view();
        pose.mutate_locals_all(|locals| {
            let mut writer = AfterposePoseWriter(locals);
            result = view.sample_pose_writer(time, binding, rest, &mut writer);
        });
        result
    }
}

/// Errors from [`SkeletalLodFastLane`] setup or skinning matrix evaluation.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum SkeletalLodError {
    #[error(transparent)]
    Sample(#[from] SampleError),
    #[error(transparent)]
    Fk(#[from] FkError),
    #[error("LOD skinning output length {actual} does not match palette length {expected}")]
    OutputLength { expected: usize, actual: usize },
}

/// Precompiled far-LOD skeletal fast lane (typically 16 core joints) that evaluates partial
/// `prepose::local_to_model_lod` FK and exports GPU skinning matrices without touching ECS transforms.
#[derive(Clone, Debug)]
pub struct SkeletalLodFastLane {
    plan: Arc<LodPlan>,
    local_transforms: Box<[prepose::Transform]>,
    local_scratch: LocalPose,
    model_scratch: Vec<Affine3A>,
}

#[derive(Debug)]
struct LodPlan {
    parents: Box<[u16]>,
    rest_transforms: Box<[prepose::Transform]>,
    rest_pose: LocalPose,
    skeleton_hash: u64,
    lod_mask: CompiledLodMask,
    fk_mask: CompiledLodMask,
    active_flags: Box<[bool]>,
    palette_bones: Box<[u16]>,
    inverse_bind: Box<[Affine3A]>,
}

impl SkeletalLodFastLane {
    /// Compiles a LOD fast-lane from `parent < child` topology, active leaf joints (e.g. a 16-bone
    /// core body subset), and palette mapping. Inactive joints rigidly retain their rest pose
    /// relative to their parent under the requested [`ScaleInheritance`] policy.
    pub fn compile(
        parents: &[u16],
        rest_transforms: &[prepose::Transform],
        active_leaves: &[u16],
        palette_bones: &[u16],
        inverse_bind: &[Affine3A],
        skeleton_hash: u64,
    ) -> Result<Self, FkError> {
        if parents.len() != rest_transforms.len() {
            return Err(FkError::LengthMismatch {
                expected: parents.len(),
                actual: rest_transforms.len(),
            });
        }
        if palette_bones.len() != inverse_bind.len() {
            return Err(FkError::LengthMismatch {
                expected: palette_bones.len(),
                actual: inverse_bind.len(),
            });
        }
        let lod_mask = CompiledLodMask::compile(parents, active_leaves)?;
        let n = parents.len();
        let mut active_flags = vec![false; n];
        for &j in lod_mask.active_joints() {
            active_flags[j as usize] = true;
        }
        for &bone in palette_bones {
            if bone as usize >= n {
                return Err(FkError::PaletteBoneOutOfBounds {
                    bone,
                    skeleton_len: n,
                });
            }
        }
        // Every palette read must be computed, including rest-local descendants
        // of animated joints. LOD FK leaves unlisted model slots untouched.
        let fk_mask = CompiledLodMask::compile(parents, palette_bones)?;
        let rest_pose = LocalPose::from_transforms(rest_transforms);
        Ok(Self {
            plan: Arc::new(LodPlan {
                fk_mask,
                parents: parents.into(),
                rest_transforms: rest_transforms.into(),
                rest_pose,
                skeleton_hash,
                lod_mask,
                active_flags: active_flags.into(),
                palette_bones: palette_bones.into(),
                inverse_bind: inverse_bind.into(),
            }),
            local_transforms: rest_transforms.into(),
            // Always pre-allocate scale storage so clips with constant OR animated non-unit
            // scale tracks never fail with `MissingScaleStorage` or reallocate mid-frame.
            local_scratch: LocalPose::identity(n, true),
            model_scratch: vec![Affine3A::IDENTITY; n],
        })
    }

    /// Convenience constructor selecting the first `max_bones.min(parents.len())` joints (default 16)
    /// as the active far-LOD core skeleton.
    pub fn compile_prefix(
        parents: &[u16],
        rest_transforms: &[prepose::Transform],
        max_bones: usize,
        palette_bones: &[u16],
        inverse_bind: &[Affine3A],
        skeleton_hash: u64,
    ) -> Result<Self, FkError> {
        let count = max_bones.min(parents.len());
        let leaves: Vec<u16> = (0..count as u16).collect();
        Self::compile(
            parents,
            rest_transforms,
            &leaves,
            palette_bones,
            inverse_bind,
            skeleton_hash,
        )
    }

    /// Compiles a far-field LOD fast lane directly from a [`crate::CompiledSkinLayout`] (supporting
    /// both standalone skeletons and unified full-scene layouts where `palette_len() <= bone_count()`).
    pub fn from_compiled_layout(
        layout: &crate::CompiledSkinLayout,
        active_leaves: &[u16],
        skeleton_hash: u64,
    ) -> Result<Self, FkError> {
        let rest_transforms: Vec<prepose::Transform> = layout
            .afterpose_skeleton()
            .rest_locals()
            .iter()
            .copied()
            .map(afterpose_to_prepose_transform)
            .collect();
        Self::compile(
            layout.parents_u16(),
            &rest_transforms,
            active_leaves,
            layout.palette_bones_u16(),
            layout.inverse_bind(),
            skeleton_hash,
        )
    }

    /// Active ancestor-closed joint indices evaluated on every LOD tick.
    #[inline]
    #[must_use]
    pub fn active_joints(&self) -> &[u16] {
        self.plan.lod_mask.active_joints()
    }

    /// Samples `clip` at `seconds` into active LOD joints, keeps inactive joints at their rest
    /// transforms, runs `prepose::local_to_model` under `scale_inheritance`, and writes GPU
    /// skinning `Mat4` matrices into `out` without allocating.
    #[allow(clippy::too_many_arguments)]
    pub fn evaluate_skinning_matrices(
        &mut self,
        clip: &SkeletalClipAsset,
        seconds: f64,
        binding: ClipBindingRef<'_>,
        character_root: Affine3A,
        space_from_world: Affine3A,
        scale_inheritance: ScaleInheritance,
        out: &mut [Mat4],
    ) -> Result<(), SkeletalLodError> {
        self.evaluate_view(
            &clip.view(),
            clip.sample_time(seconds)?,
            binding,
            character_root,
            space_from_world,
            scale_inheritance,
            false,
            out,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn evaluate_view(
        &mut self,
        view: &ClipView<'_>,
        time: SampleTime,
        binding: ClipBindingRef<'_>,
        character_root: Affine3A,
        space_from_world: Affine3A,
        scale_inheritance: ScaleInheritance,
        full: bool,
        out: &mut [Mat4],
    ) -> Result<(), SkeletalLodError> {
        if out.len() != self.plan.palette_bones.len() {
            return Err(SkeletalLodError::OutputLength {
                expected: self.plan.palette_bones.len(),
                actual: out.len(),
            });
        }

        self.local_transforms
            .copy_from_slice(&self.plan.rest_transforms);

        struct ActiveOnlyWriter<'a> {
            dst: &'a mut [prepose::Transform],
            active: &'a [bool],
            full: bool,
        }
        impl PoseWriter for ActiveOnlyWriter<'_> {
            #[inline]
            fn expected_len(&self) -> Option<usize> {
                Some(self.dst.len())
            }
            #[inline]
            fn write_rotation(&mut self, joint: usize, rotation: Quat) {
                if self.full || self.active[joint] {
                    self.dst[joint].rotation = rotation;
                }
            }
            #[inline]
            fn write_translation(&mut self, joint: usize, translation: Vec3) {
                if self.full || self.active[joint] {
                    self.dst[joint].translation = translation;
                }
            }
            #[inline]
            fn write_scale(&mut self, joint: usize, scale: Vec3) {
                if self.full || self.active[joint] {
                    self.dst[joint].scale = scale;
                }
            }
            #[inline]
            fn write_transform(&mut self, joint: usize, transform: prepose::Transform) {
                if self.full || self.active[joint] {
                    self.dst[joint] = transform;
                }
            }
        }

        if full || !self.plan.lod_mask.active_joints().is_empty() {
            let mut writer = ActiveOnlyWriter {
                dst: &mut self.local_transforms,
                active: &self.plan.active_flags,
                full,
            };
            view.sample_pose_writer(
                time,
                binding,
                Some(self.plan.rest_pose.as_ref()),
                &mut writer,
            )?;
        }
        self.local_scratch
            .as_mut()
            .copy_from_transforms(&self.local_transforms)
            .expect("local_scratch is pre-allocated with matching length and scale storage");
        let skeleton = SkeletonView {
            parents: &self.plan.parents,
            rest_pose: self.plan.rest_pose.as_ref(),
            skeleton_hash: self.plan.skeleton_hash,
        };
        if full {
            local_to_model(
                &skeleton,
                self.local_scratch.as_ref(),
                character_root,
                scale_inheritance,
                &mut self.model_scratch,
            )?;
        } else {
            prepose::local_to_model_lod(
                &skeleton,
                self.local_scratch.as_ref(),
                self.plan.fk_mask.active_joints(),
                character_root,
                scale_inheritance,
                &mut self.model_scratch,
            )?;
        }
        for (slot, dst) in out.iter_mut().enumerate() {
            let bone = self.plan.palette_bones[slot] as usize;
            *dst = Mat4::from(
                space_from_world * self.model_scratch[bone] * self.plan.inverse_bind[slot],
            );
        }
        Ok(())
    }
}

/// Validated `PBCK` bulk transform page mounted into a [`PoseDatabaseAsset`] stream.
#[derive(Clone, Debug)]
pub struct BulkChunkAsset {
    bytes: Arc<[u8]>,
    limits: DatabaseLimits,
    chunk_id: u32,
    tier: BulkTier,
    database_hash: u32,
    content_hash: u32,
}

impl PartialEq for BulkChunkAsset {
    fn eq(&self, other: &Self) -> bool {
        self.bytes == other.bytes
            && self.chunk_id == other.chunk_id
            && self.tier == other.tier
            && self.database_hash == other.database_hash
            && self.content_hash == other.content_hash
    }
}

impl Eq for BulkChunkAsset {}

impl BulkChunkAsset {
    /// Parses and validates an owned `PBCK` chunk page using default limits.
    pub fn from_bytes(bytes: impl Into<Arc<[u8]>>) -> Result<Self, DatabaseError> {
        Self::from_bytes_with_limits(bytes, DatabaseLimits::default())
    }

    /// Parses and validates an owned `PBCK` chunk page under explicit limits.
    pub fn from_bytes_with_limits(
        bytes: impl Into<Arc<[u8]>>,
        limits: DatabaseLimits,
    ) -> Result<Self, DatabaseError> {
        let bytes = bytes.into();
        let view = BulkChunkView::parse_with_limits(&bytes, limits)?;
        Ok(Self {
            chunk_id: view.chunk_id(),
            tier: view.tier(),
            database_hash: view.database_hash(),
            content_hash: view.content_hash(),
            limits: DatabaseLimits {
                verify_checksum: false,
                ..limits
            },
            bytes,
        })
    }

    /// Borrows a zero-copy validated [`prepose::BulkChunkView`].
    #[inline]
    #[must_use]
    pub fn view(&self) -> BulkChunkView<'_> {
        BulkChunkView::parse_with_limits(&self.bytes, self.limits)
            .expect("BulkChunkAsset bytes were validated on construction")
    }

    #[inline]
    #[must_use]
    pub const fn chunk_id(&self) -> u32 {
        self.chunk_id
    }

    #[inline]
    #[must_use]
    pub const fn tier(&self) -> BulkTier {
        self.tier
    }

    #[inline]
    #[must_use]
    pub const fn database_hash(&self) -> u32 {
        self.database_hash
    }

    #[inline]
    #[must_use]
    pub const fn content_hash(&self) -> u32 {
        self.content_hash
    }

    #[inline]
    #[must_use]
    pub fn as_bytes(&self) -> &[u8] {
        &self.bytes
    }
}

/// Deterministic resident-page table implementing [`prepose::ChunkProvider`].
#[derive(Clone, Debug, Default)]
pub struct MountedChunkProvider {
    chunks: BTreeMap<u32, BulkChunkAsset>,
}

impl MountedChunkProvider {
    /// Creates an empty resident-chunk cache.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            chunks: BTreeMap::new(),
        }
    }

    /// Mounts a validated bulk chunk under its `chunk_id()`.
    pub fn mount(&mut self, chunk: BulkChunkAsset) -> Option<BulkChunkAsset> {
        self.chunks.insert(chunk.chunk_id(), chunk)
    }

    /// Evicts a mounted chunk page (hot anchors remain available for seamless fallback).
    pub fn evict(&mut self, chunk_id: u32) -> Option<BulkChunkAsset> {
        self.chunks.remove(&chunk_id)
    }

    /// Number of currently resident bulk pages.
    #[must_use]
    pub fn len(&self) -> usize {
        self.chunks.len()
    }

    /// Whether no bulk pages are currently mounted.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.chunks.is_empty()
    }
}

impl ChunkProvider for MountedChunkProvider {
    fn get_chunk(&self, chunk_id: u32) -> Option<BulkChunkView<'_>> {
        self.chunks.get(&chunk_id).map(BulkChunkAsset::view)
    }
}

/// Four-byte magic for Nara's cooked pose-database envelope (`NPDB` v1) carrying ordered hot
/// fallback `PCLIP` product references alongside the validated `PDB0` directory payload.
pub const POSE_DATABASE_COOKED_MAGIC: &[u8; 4] = b"NPDB";
/// Current cooked pose-database envelope format version.
pub const POSE_DATABASE_COOKED_VERSION: u16 = 1;

/// Validated `PDB0` streaming pose database directory backed by `prepose 0.3.0`, optionally paired
/// with its ordered cooked hot fallback `PCLIP` product references (`NPDB` v1).
#[derive(Clone, Debug)]
pub struct PoseDatabaseAsset {
    bytes: Arc<[u8]>,
    hot_clips: Arc<[nara_asset::AssetProductRef]>,
    limits: DatabaseLimits,
    clip_count: u32,
    chunk_count: u32,
    content_hash: u32,
}

impl PartialEq for PoseDatabaseAsset {
    fn eq(&self, other: &Self) -> bool {
        self.bytes == other.bytes
            && self.hot_clips == other.hot_clips
            && self.clip_count == other.clip_count
            && self.chunk_count == other.chunk_count
            && self.content_hash == other.content_hash
    }
}

impl Eq for PoseDatabaseAsset {}

impl PoseDatabaseAsset {
    /// Zero-copy validation of either a cooked `NPDB` v1 envelope or a raw `PDB0` directory using
    /// default limits.
    pub fn validate_bytes(bytes: &[u8]) -> Result<(), DatabaseError> {
        Self::validate_bytes_with_limits(bytes, DatabaseLimits::default())
    }

    /// Zero-copy validation of either a cooked `NPDB` v1 envelope or a raw `PDB0` directory under
    /// explicit resource limits.
    pub fn validate_bytes_with_limits(
        bytes: &[u8],
        limits: DatabaseLimits,
    ) -> Result<(), DatabaseError> {
        if bytes.starts_with(POSE_DATABASE_COOKED_MAGIC) {
            Self::decode_cooked_parts(bytes, limits).map(|_| ())
        } else {
            DatabaseView::parse_with_limits(bytes, limits).map(|_| ())
        }
    }

    /// Parses and validates an owned raw `PDB0` directory using default limits.
    pub fn from_bytes(bytes: impl Into<Arc<[u8]>>) -> Result<Self, DatabaseError> {
        Self::from_bytes_with_limits(bytes, DatabaseLimits::default())
    }

    /// Parses and validates an owned raw `PDB0` directory under explicit limits.
    pub fn from_bytes_with_limits(
        bytes: impl Into<Arc<[u8]>>,
        limits: DatabaseLimits,
    ) -> Result<Self, DatabaseError> {
        let bytes = bytes.into();
        let view = DatabaseView::parse_with_limits(&bytes, limits)?;
        Ok(Self {
            clip_count: view.clip_count(),
            chunk_count: view.chunk_count(),
            content_hash: view.content_hash(),
            hot_clips: Arc::from([]),
            limits: DatabaseLimits {
                verify_checksum: false,
                ..limits
            },
            bytes,
        })
    }

    /// Parses a cooked `NPDB` v1 envelope (carrying ordered hot fallback `PCLIP` product
    /// references) using default limits.
    pub fn from_cooked(bytes: &[u8]) -> Result<Self, DatabaseError> {
        Self::from_cooked_with_limits(bytes, DatabaseLimits::default())
    }

    /// Parses a cooked `NPDB` v1 envelope under explicit resource limits.
    ///
    /// Raw `PDB0` payloads must use [`Self::from_bytes`] or [`Self::from_bytes_with_limits`].
    pub fn from_cooked_with_limits(
        bytes: &[u8],
        limits: DatabaseLimits,
    ) -> Result<Self, DatabaseError> {
        let (hot_clips, pdb0_slice) = Self::decode_cooked_parts(bytes, limits)?;
        let db = Self::from_bytes_with_limits(pdb0_slice.to_vec(), limits)?;
        db.with_hot_clips(hot_clips)
    }

    fn decode_cooked_parts(
        bytes: &[u8],
        limits: DatabaseLimits,
    ) -> Result<(Vec<nara_asset::AssetProductRef>, &[u8]), DatabaseError> {
        if bytes.len() > limits.max_bytes {
            return Err(DatabaseError::LimitExceeded);
        }
        // Header: magic (4) + version (2) + hot_clip_count (4) + pdb0_len (4) = 14 bytes minimum.
        if bytes.len() < 14 {
            return Err(DatabaseError::InvalidLength);
        }
        if &bytes[..4] != POSE_DATABASE_COOKED_MAGIC {
            return Err(DatabaseError::InvalidMagic);
        }
        let version = u16::from_le_bytes([bytes[4], bytes[5]]);
        if version != POSE_DATABASE_COOKED_VERSION {
            return Err(DatabaseError::UnsupportedVersion);
        }
        let hot_count = u32::from_le_bytes([bytes[6], bytes[7], bytes[8], bytes[9]]);
        if hot_count > limits.max_clips {
            return Err(DatabaseError::LimitExceeded);
        }
        let hot_bytes_len = (hot_count as usize)
            .checked_mul(32)
            .ok_or(DatabaseError::InvalidLength)?;
        let pdb0_len_offset = 10_usize
            .checked_add(hot_bytes_len)
            .ok_or(DatabaseError::InvalidLength)?;
        let pdb0_offset = pdb0_len_offset
            .checked_add(4)
            .ok_or(DatabaseError::InvalidLength)?;
        if pdb0_offset > bytes.len() {
            return Err(DatabaseError::InvalidLength);
        }
        let mut hot_clips = Vec::with_capacity(hot_count as usize);
        for i in 0..(hot_count as usize) {
            let start = 10 + i * 32;
            let raw: [u8; 32] = bytes[start..start + 32]
                .try_into()
                .map_err(|_| DatabaseError::InvalidLength)?;
            let product = nara_asset::AssetProductRef::from_bytes(raw)
                .map_err(|_| DatabaseError::InvalidLayout)?;
            hot_clips.push(product);
        }
        let pdb0_len = u32::from_le_bytes([
            bytes[pdb0_len_offset],
            bytes[pdb0_len_offset + 1],
            bytes[pdb0_len_offset + 2],
            bytes[pdb0_len_offset + 3],
        ]) as usize;
        let expected_total = pdb0_offset
            .checked_add(pdb0_len)
            .ok_or(DatabaseError::InvalidLength)?;
        if expected_total != bytes.len() {
            return Err(DatabaseError::InvalidLength);
        }
        let pdb0_slice = &bytes[pdb0_offset..expected_total];
        let view = DatabaseView::parse_with_limits(pdb0_slice, limits)?;
        if view.clip_count() != hot_count {
            return Err(DatabaseError::InvalidLayout);
        }
        Ok((hot_clips, pdb0_slice))
    }

    /// Attaches the ordered hot fallback `PCLIP` product references (`0..clip_count()`) to this
    /// pose database. Returns [`DatabaseError::InvalidLayout`] if the count does not match
    /// [`Self::clip_count`].
    pub fn with_hot_clips(
        mut self,
        hot_clips: impl Into<Arc<[nara_asset::AssetProductRef]>>,
    ) -> Result<Self, DatabaseError> {
        let hot_clips = hot_clips.into();
        if hot_clips.len() != self.clip_count as usize {
            return Err(DatabaseError::InvalidLayout);
        }
        self.hot_clips = hot_clips;
        Ok(self)
    }

    /// Encodes this pose database and its ordered hot fallback `PCLIP` product references as an
    /// `NPDB` v1 cooked payload. Requires `self.hot_clips().len() == self.clip_count() as usize`.
    pub fn encode_cooked(&self) -> Result<Vec<u8>, DatabaseError> {
        if self.hot_clips.len() != self.clip_count as usize {
            return Err(DatabaseError::InvalidLayout);
        }
        let pdb0_len = u32::try_from(self.bytes.len()).map_err(|_| DatabaseError::LimitExceeded)?;
        let total = 14_usize
            .checked_add(self.hot_clips.len().saturating_mul(32))
            .and_then(|n| n.checked_add(self.bytes.len()))
            .ok_or(DatabaseError::LimitExceeded)?;
        if total > self.limits.max_bytes {
            return Err(DatabaseError::LimitExceeded);
        }
        let mut out = Vec::with_capacity(total);
        out.extend_from_slice(POSE_DATABASE_COOKED_MAGIC);
        out.extend_from_slice(&POSE_DATABASE_COOKED_VERSION.to_le_bytes());
        out.extend_from_slice(&self.clip_count.to_le_bytes());
        for product in self.hot_clips.iter() {
            out.extend_from_slice(&product.to_bytes());
        }
        out.extend_from_slice(&pdb0_len.to_le_bytes());
        out.extend_from_slice(&self.bytes);
        Ok(out)
    }

    /// Ordered hot fallback `PCLIP` product references indexed by `clip_id` (`0..clip_count()`).
    /// Empty for bare raw `PDB0` assets decoded without an `NPDB` envelope.
    #[inline]
    #[must_use]
    pub fn hot_clips(&self) -> &[nara_asset::AssetProductRef] {
        &self.hot_clips
    }

    /// Expected `PCLIP` header `content_hash` stored in the `PDB0` clip table for `clip_id`.
    #[inline]
    #[must_use]
    pub fn clip_content_hash(&self, clip_id: u32) -> Option<u32> {
        if clip_id >= self.clip_count {
            return None;
        }
        let word_offset = (16 + clip_id as usize * 4) * 4;
        Some(u32::from_le_bytes(
            self.bytes
                .get(word_offset..word_offset + 4)?
                .try_into()
                .ok()?,
        ))
    }

    /// Expected `PCLIP` `segment_count` stored in the `PDB0` clip table for `clip_id`.
    #[inline]
    #[must_use]
    pub fn clip_segment_count(&self, clip_id: u32) -> Option<u32> {
        if clip_id >= self.clip_count {
            return None;
        }
        let word_offset = (16 + clip_id as usize * 4 + 2) * 4;
        Some(u32::from_le_bytes(
            self.bytes
                .get(word_offset..word_offset + 4)?
                .try_into()
                .ok()?,
        ))
    }

    /// Verifies that `hot_clip` matches the `PDB0` directory entry (`content_hash` and
    /// `segment_count`) for `clip_id`, matching `prepose::DatabaseView`'s runtime binding contract.
    pub fn validate_hot_clip(
        &self,
        clip_id: u32,
        hot_clip: &SkeletalClipAsset,
    ) -> Result<(), SampleError> {
        let Some(expected_hash) = self.clip_content_hash(clip_id) else {
            return Err(SampleError::IncompatibleBinding);
        };
        let Some(expected_segments) = self.clip_segment_count(clip_id) else {
            return Err(SampleError::IncompatibleBinding);
        };
        let header = hot_clip.header();
        if header.content_hash != expected_hash || header.segment_count != expected_segments {
            return Err(SampleError::IncompatibleBinding);
        }
        Ok(())
    }

    /// Borrows a zero-copy validated [`prepose::DatabaseView`].
    #[inline]
    #[must_use]
    pub fn view(&self) -> DatabaseView<'_> {
        DatabaseView::parse_with_limits(&self.bytes, self.limits)
            .expect("PoseDatabaseAsset bytes were validated on construction")
    }

    /// Underlying immutable `PDB0` directory bytes.
    #[inline]
    #[must_use]
    pub fn as_bytes(&self) -> &[u8] {
        &self.bytes
    }

    /// Number of hot clips indexed in this database.
    #[inline]
    #[must_use]
    pub const fn clip_count(&self) -> u32 {
        self.clip_count
    }

    /// Number of independently streamable `PBCK` bulk pages.
    #[inline]
    #[must_use]
    pub const fn chunk_count(&self) -> u32 {
        self.chunk_count
    }

    /// Database directory CRC32C checksum referenced by every `PBCK` page.
    #[inline]
    #[must_use]
    pub const fn content_hash(&self) -> u32 {
        self.content_hash
    }

    /// Returns the streaming priority tier for `chunk_id`.
    #[must_use]
    pub fn chunk_tier(&self, chunk_id: u32) -> Option<BulkTier> {
        self.view().chunk_tier(chunk_id)
    }

    /// Returns the padded byte length of `chunk_id` for I/O scheduling.
    #[must_use]
    pub fn chunk_byte_len(&self, chunk_id: u32) -> Option<usize> {
        self.view().chunk_byte_len(chunk_id)
    }

    /// Returns the chunk ID owning `(clip_id, segment)`.
    #[must_use]
    pub fn segment_chunk_id(&self, clip_id: u32, segment: u32) -> Option<u32> {
        self.view().segment_chunk_id(clip_id, segment)
    }

    /// Samples a database clip directly into a contiguous 48-byte `afterpose::Transform` buffer,
    /// seamlessly using resident `PBCK` chunks or falling back to `hot_clip` anchors.
    #[allow(clippy::too_many_arguments)]
    pub fn sample_into_afterpose(
        &self,
        clip_id: u32,
        hot_clip: &SkeletalClipAsset,
        seconds: f64,
        binding: ClipBindingRef<'_>,
        rest: Option<LocalPoseRef<'_>>,
        chunks: &(impl ChunkProvider + ?Sized),
        out: &mut [afterpose::Transform],
    ) -> Result<SampleTier, SampleError> {
        let time = hot_clip.sample_time(seconds)?;
        let mut writer = AfterposePoseWriter(out);
        self.view().sample_pose_writer(
            clip_id,
            hot_clip.view(),
            time,
            binding,
            rest,
            chunks,
            &mut writer,
        )
    }
}

/// Runtime cooked loader for `PCLIP` [`SkeletalClipAsset`] entries (`NpakEntryKind::SkeletalClip`).
#[cfg(feature = "runtime")]
#[derive(Debug, Default, Clone, Copy)]
pub struct SkeletalClipLoader;

#[cfg(feature = "runtime")]
impl SkeletalClipLoader {
    /// Installs the loader when another runtime plugin has not registered one for skeletal clips.
    pub fn register(app: &mut nara_app::App) -> Result<&mut nara_app::App, nara_app::PluginError> {
        use nara_asset::{AssetAppExt, AssetServer, Assets};
        if app
            .world()
            .get_resource::<AssetServer>()
            .is_some_and(|server| server.loader_registry().contains::<SkeletalClipAsset>())
        {
            app.init_resource::<Assets<SkeletalClipAsset>>()?;
            return Ok(app);
        }
        app.register_asset_loader(Self)
    }
}

#[cfg(feature = "runtime")]
impl nara_asset::AssetLoader for SkeletalClipLoader {
    type Asset = SkeletalClipAsset;
    type Error = SkeletalClipLoaderError;

    fn cooked_kind(&self) -> Option<nara_asset::NpakEntryKind> {
        Some(nara_asset::NpakEntryKind::SkeletalClip)
    }

    fn load(
        &self,
        bytes: &[u8],
        context: &mut nara_asset::AssetLoadContext<'_>,
    ) -> Result<Self::Asset, Self::Error> {
        match context.mode() {
            nara_asset::RuntimeAssetMode::Cooked => {
                Ok(SkeletalClipAsset::from_bytes(bytes.to_vec())?)
            }
            nara_asset::RuntimeAssetMode::Source => Err(SkeletalClipLoaderError::SourceUnsupported),
        }
    }

    fn equivalent_on_reload(&self, previous: &Self::Asset, candidate: &Self::Asset) -> bool {
        previous == candidate
    }
}

#[cfg(feature = "runtime")]
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum SkeletalClipLoaderError {
    #[error("skeletal clips are cooked-only PCLIP payloads and cannot be loaded as raw source")]
    SourceUnsupported,
    #[error(transparent)]
    Clip(#[from] ClipError),
}

/// Runtime cooked loader for `PDB0` [`PoseDatabaseAsset`] entries (`NpakEntryKind::PoseDatabase`).
#[cfg(feature = "runtime")]
#[derive(Debug, Default, Clone, Copy)]
pub struct PoseDatabaseLoader;

#[cfg(feature = "runtime")]
impl PoseDatabaseLoader {
    /// Installs the loader when another runtime plugin has not registered one for pose databases.
    pub fn register(app: &mut nara_app::App) -> Result<&mut nara_app::App, nara_app::PluginError> {
        use nara_asset::{AssetAppExt, AssetServer, Assets};
        if app
            .world()
            .get_resource::<AssetServer>()
            .is_some_and(|server| server.loader_registry().contains::<PoseDatabaseAsset>())
        {
            app.init_resource::<Assets<PoseDatabaseAsset>>()?;
            return Ok(app);
        }
        app.register_asset_loader(Self)
    }
}

#[cfg(feature = "runtime")]
impl nara_asset::AssetLoader for PoseDatabaseLoader {
    type Asset = PoseDatabaseAsset;
    type Error = PoseDatabaseLoaderError;

    fn cooked_kind(&self) -> Option<nara_asset::NpakEntryKind> {
        Some(nara_asset::NpakEntryKind::PoseDatabase)
    }

    fn load(
        &self,
        bytes: &[u8],
        context: &mut nara_asset::AssetLoadContext<'_>,
    ) -> Result<Self::Asset, Self::Error> {
        match context.mode() {
            nara_asset::RuntimeAssetMode::Cooked => {
                let db = PoseDatabaseAsset::from_cooked(bytes)?;
                for &hot_clip in db.hot_clips() {
                    context.depend_on_product(hot_clip, nara_asset::NpakEntryKind::SkeletalClip)?;
                }
                Ok(db)
            }
            nara_asset::RuntimeAssetMode::Source => Err(PoseDatabaseLoaderError::SourceUnsupported),
        }
    }

    fn equivalent_on_reload(&self, previous: &Self::Asset, candidate: &Self::Asset) -> bool {
        previous == candidate
    }
}

#[cfg(feature = "runtime")]
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum PoseDatabaseLoaderError {
    #[error("pose databases are cooked-only NPDB payloads and cannot be loaded as raw source")]
    SourceUnsupported,
    #[error(transparent)]
    Database(#[from] DatabaseError),
    #[error(transparent)]
    Dependency(#[from] nara_asset::AssetError),
}

/// Registers both [`SkeletalClipLoader`] (`NpakEntryKind::SkeletalClip`) and [`PoseDatabaseLoader`]
/// (`NpakEntryKind::PoseDatabase`) with `app` if not already registered.
#[cfg(feature = "runtime")]
pub fn register_skeletal_asset_loaders(
    app: &mut nara_app::App,
) -> Result<&mut nara_app::App, nara_app::PluginError> {
    SkeletalClipLoader::register(app)?;
    PoseDatabaseLoader::register(app)
}
