//! Compressed skeletal animation (`PCLIP`) and streaming pose database (`PDB0`/`PBCK`) runtime
//! backed by `prepose`, with zero-staging handoff into `afterpose`.

use std::{collections::BTreeMap, sync::Arc, time::Duration};

use nara_core::{Affine3A, Mat4, Quat, Vec3};
use nara_scene_data::spatial::Transform as NaraTransform;
use prepose::{
    BulkChunkView, BulkTier, ChunkProvider, ClipBindingRef, ClipError, ClipHeader, ClipView,
    CompiledLodMask, DatabaseError, DatabaseLimits, DatabaseView, FkError, JointVelocity,
    LocalPose, LocalPoseRef, PoseWriter, RootMotionDelta, RootTime, SampleError, SampleTier,
    SampleTime, ScaleInheritance, SkeletonView, ValidationLimits, VelocityWriter,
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
        if let Some(slot) = self.0.get_mut(joint) {
            slot.rotation = rotation;
        }
    }

    #[inline]
    fn write_translation(&mut self, joint: usize, translation: Vec3) {
        if let Some(slot) = self.0.get_mut(joint) {
            slot.translation = translation;
        }
    }

    #[inline]
    fn write_scale(&mut self, joint: usize, scale: Vec3) {
        if let Some(slot) = self.0.get_mut(joint) {
            slot.scale = scale;
        }
    }

    #[inline]
    fn write_transform(&mut self, joint: usize, transform: prepose::Transform) {
        if let Some(slot) = self.0.get_mut(joint) {
            *slot = prepose_to_afterpose_transform(transform);
        }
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
        let Some(slot) = self.0.get_mut(joint) else {
            return;
        };
        *slot = afterpose::JointVelocity {
            linear: velocity.linear,
            angular: velocity.angular,
        };
    }
}

/// Validated `PCLIP` v0.1 compressed skeletal clip asset backed by `prepose`.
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
    #[must_use]
    pub fn as_bytes(&self) -> &[u8] {
        &self.bytes
    }

    /// Parsed `pclip` v0.1 header.
    #[must_use]
    pub const fn header(&self) -> &ClipHeader {
        &self.header
    }

    /// Number of skeletal joints stored in this clip.
    #[must_use]
    pub const fn joint_count(&self) -> usize {
        self.header.joint_count as usize
    }

    /// Number of scalar / morph / IK curves stored in Section `[6]`.
    #[must_use]
    pub const fn scalar_count(&self) -> usize {
        self.header.scalar_track_count as usize
    }

    /// Number of logical uniform-grid frames.
    #[must_use]
    pub const fn logical_frames(&self) -> u32 {
        self.header.logical_frames
    }

    /// Whether the clip loops across its seam (`N - 1 -> 0`).
    #[must_use]
    pub const fn is_looping(&self) -> bool {
        self.header.is_loop_wrap()
    }

    /// Whether a Section `[5]` root motion track is present.
    #[must_use]
    pub const fn has_root_motion(&self) -> bool {
        self.header.has_root_motion()
    }

    /// Authored joint names, if provided.
    #[must_use]
    pub fn joint_names(&self) -> &[String] {
        &self.joint_names
    }

    /// Authored scalar / morph curve names, if provided.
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

    // The nanosecond playback clock can round the authored endpoint down by a
    // fraction of a frame. Preserve the exact last frame for every graph channel.
    #[cfg(feature = "runtime")]
    pub(crate) fn phase_time(&self, phase: Duration) -> Result<SampleTime, SampleError> {
        if !self.is_looping() && self.logical_frames() > 0 && phase >= self.duration() {
            return Ok(SampleTime::new(self.logical_frames() - 1, 0));
        }
        self.sample_time(phase.as_secs_f64())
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
    #[error("nonfinite skinning matrix")]
    NonFiniteMatrix,
    #[error(transparent)]
    Pose(#[from] prepose::BlendError),
    #[error("LOD skinning output length {actual} does not match palette length {expected}")]
    OutputLength { expected: usize, actual: usize },
}

/// Precompiled far-LOD skeletal fast lane (typically 16 core joints) that evaluates partial
/// `prepose::local_to_model_lod` FK and exports GPU skinning matrices without touching ECS transforms.
#[derive(Clone, Debug)]
pub struct SkeletalLodFastLane {
    plan: Arc<LodPlan>,
    local_scratch: LocalPose,
    model_scratch: Vec<Affine3A>,
}

#[derive(Debug)]
struct LodPlan {
    parents: Box<[u16]>,
    rest_pose: LocalPose,
    skeleton_hash: u64,
    lod_mask: CompiledLodMask,
    fk_mask: CompiledLodMask,
    inactive_fk: Box<[u16]>,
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
        let inactive_fk = fk_mask
            .active_joints()
            .iter()
            .copied()
            .filter(|&j| !active_flags[j as usize])
            .collect();
        let rest_pose = LocalPose::from_transforms(rest_transforms);
        Ok(Self {
            plan: Arc::new(LodPlan {
                fk_mask,
                parents: parents.into(),
                rest_pose,
                skeleton_hash,
                lod_mask,
                inactive_fk,
                palette_bones: palette_bones.into(),
                inverse_bind: inverse_bind.into(),
            }),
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
        let count = max_bones.min(parents.len()).min(u16::MAX as usize);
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

        let rest = self.plan.rest_pose.as_ref();
        let mut locals = self.local_scratch.as_mut();
        if full || !self.plan.lod_mask.active_joints().is_empty() {
            // Only Preserve can leave a target unwritten by the decoder.
            if matches!(
                binding,
                ClipBindingRef::Mapped {
                    missing_policy: prepose::MissingJointPolicy::Preserve,
                    ..
                }
            ) {
                locals.copy_from(rest)?;
            }
            view.sample_pose(time, binding, Some(rest), &mut locals)?;
            if !full {
                for &bone in &self.plan.inactive_fk {
                    let joint = usize::from(bone);
                    locals.try_write_transform(joint, rest.transform(joint))?;
                }
            }
        } else {
            locals.copy_from(rest)?;
        }
        let skeleton = SkeletonView {
            parents: &self.plan.parents,
            rest_pose: self.plan.rest_pose.as_ref(),
            skeleton_hash: self.plan.skeleton_hash,
        };
        if full {
            // Same mapped FK kernel as MeshSkin3d. Crowd always uses identity mesh space.
            prepose::local_to_skinning_matrices_mapped(
                &skeleton,
                self.local_scratch.as_ref(),
                character_root,
                space_from_world,
                scale_inheritance,
                &self.plan.palette_bones,
                &self.plan.inverse_bind,
                &mut self.model_scratch,
                out,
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
            for ((dst, &bone), &inverse) in out
                .iter_mut()
                .zip(&self.plan.palette_bones)
                .zip(&self.plan.inverse_bind)
            {
                *dst =
                    Mat4::from(space_from_world * self.model_scratch[usize::from(bone)] * inverse);
            }
        }
        if out.iter().any(|m| !m.is_finite()) {
            return Err(SkeletalLodError::NonFiniteMatrix);
        }
        Ok(())
    }
}

mod database;
pub use database::*;

/// Runtime cooked loader for `PCLIP` [`SkeletalClipAsset`] entries (`NpakEntryKind::SkeletalClip`).
#[cfg(feature = "runtime")]
#[derive(Debug, Default, Clone, Copy)]
pub struct SkeletalClipLoader;

#[cfg(feature = "runtime")]
macro_rules! cooked_loader {
    ($loader:ident, $asset:ty, $error:ident, $kind:ident, |$bytes:ident,$context:ident| $decode:block) => {
        impl $loader {
            /// Registers this loader unless the application already supplies one.
            pub fn register(
                app: &mut nara_app::App,
            ) -> Result<&mut nara_app::App, nara_app::PluginError> {
                use nara_asset::{AssetAppExt, AssetServer, Assets};
                if app
                    .world()
                    .get_resource::<AssetServer>()
                    .is_some_and(|s| s.loader_registry().contains::<$asset>())
                {
                    app.init_resource::<Assets<$asset>>()?;
                    return Ok(app);
                }
                app.register_asset_loader(Self)
            }
        }

        impl nara_asset::AssetLoader for $loader {
            type Asset = $asset;
            type Error = $error;

            fn cooked_kind(&self) -> Option<nara_asset::NpakEntryKind> {
                Some(nara_asset::NpakEntryKind::$kind)
            }

            fn load(
                &self,
                $bytes: &[u8],
                $context: &mut nara_asset::AssetLoadContext<'_>,
            ) -> Result<Self::Asset, Self::Error> {
                match $context.mode() {
                    nara_asset::RuntimeAssetMode::Cooked => $decode,
                    nara_asset::RuntimeAssetMode::Source => Err($error::SourceUnsupported),
                }
            }

            fn equivalent_on_reload(&self, previous: &$asset, candidate: &$asset) -> bool {
                previous == candidate
            }
        }
    };
}

#[cfg(feature = "runtime")]
cooked_loader!(
    SkeletalClipLoader,
    SkeletalClipAsset,
    SkeletalClipLoaderError,
    SkeletalClip,
    |bytes, context| { Ok(SkeletalClipAsset::from_bytes(bytes)?) }
);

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
cooked_loader!(
    PoseDatabaseLoader,
    PoseDatabaseAsset,
    PoseDatabaseLoaderError,
    PoseDatabase,
    |bytes, context| {
        let db = PoseDatabaseAsset::from_cooked(bytes)?;
        for &hot_clip in db.hot_clips() {
            context.depend_on_product(hot_clip, nara_asset::NpakEntryKind::SkeletalClip)?;
        }
        Ok(db)
    }
);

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
