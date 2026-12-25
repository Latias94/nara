use std::sync::Arc;

use nara_asset::model::SkeletonAsset;
use nara_core::{Affine3A, Mat4};
use nara_ecs::{Component, Entity, World};
use nara_scene_data::spatial::{GlobalTransform, Transform};

use crate::skeletal_clip::{
    SkeletalClipAsset, afterpose_to_nara_transform, afterpose_to_prepose_transform,
    nara_to_afterpose_transform,
};

/// Precompiled `parent < child` DFS skeleton layout bridging `SkeletonAsset` palette order
/// to `prepose` and `afterpose` flat pose buffers.
#[derive(Debug)]
pub struct CompiledSkinLayout {
    afterpose_skeleton: afterpose::Skeleton,
    remap: afterpose::SkeletonRemap,
    parents_u16: Box<[u16]>,
    rest_local_pose: prepose::LocalPose,
    palette_bones_u16: Box<[u16]>,
    palette_bones_id: Box<[afterpose::BoneId]>,
    inverse_bind: Box<[Affine3A]>,
}

impl CompiledSkinLayout {
    /// Compiles a `SkeletonAsset` (which may store joints in arbitrary palette order) into strict
    /// DFS pre-order (`parent < child`) for `prepose` and `afterpose`. Returns `None` if any bind
    /// transform is singular/non-finite or exceeds the 65,534-bone limit.
    #[must_use]
    pub fn try_from_skeleton(skeleton: &SkeletonAsset) -> Option<Self> {
        let joints = skeleton.joints();
        if joints.len() >= u16::MAX as usize {
            return None;
        }
        let mut builder = afterpose::SkeletonBuilder::new(afterpose::CoordSystem::RH_Y_UP);
        for joint in joints {
            let local = Transform::try_from_affine(joint.local_transform)?;
            let parent = match joint.parent {
                Some(p) => Some(u16::try_from(p).ok()?),
                None => None,
            };
            builder.add_bone(parent, nara_to_afterpose_transform(local));
        }
        let (afterpose_skeleton, remap) = builder.build().ok()?;
        let parents_u16: Box<[u16]> = afterpose_skeleton.parents().iter().map(|id| id.0).collect();
        let rest_prepose: Vec<prepose::Transform> = afterpose_skeleton
            .rest_locals()
            .iter()
            .copied()
            .map(afterpose_to_prepose_transform)
            .collect();
        let rest_local_pose = prepose::LocalPose::from_transforms(&rest_prepose);
        let palette_bones_id: Box<[afterpose::BoneId]> = remap.old_to_new.clone();
        let palette_bones_u16: Box<[u16]> = palette_bones_id.iter().map(|id| id.0).collect();
        let inverse_bind: Box<[Affine3A]> = joints.iter().map(|joint| joint.inverse_bind).collect();
        Some(Self {
            afterpose_skeleton,
            remap,
            parents_u16,
            rest_local_pose,
            palette_bones_u16,
            palette_bones_id,
            inverse_bind,
        })
    }

    #[inline]
    #[must_use]
    pub fn afterpose_skeleton(&self) -> &afterpose::Skeleton {
        &self.afterpose_skeleton
    }

    #[inline]
    #[must_use]
    pub fn remap(&self) -> &afterpose::SkeletonRemap {
        &self.remap
    }

    /// Strict `parent < child` parent index array (`prepose::NO_PARENT` for roots).
    #[inline]
    #[must_use]
    pub fn parents_u16(&self) -> &[u16] {
        &self.parents_u16
    }

    /// `prepose::SkeletonView` over this compiled topology and rest pose.
    #[inline]
    #[must_use]
    pub fn prepose_skeleton_view(&self, skeleton_hash: u64) -> prepose::SkeletonView<'_> {
        prepose::SkeletonView {
            parents: &self.parents_u16,
            rest_pose: self.rest_local_pose.as_ref(),
            skeleton_hash,
        }
    }

    /// Maps each palette slot to its DFS `afterpose::BoneId`.
    #[inline]
    #[must_use]
    pub fn palette_bones(&self) -> &[afterpose::BoneId] {
        &self.palette_bones_id
    }

    /// Maps each palette slot to its DFS `u16` bone index for `prepose` FK helpers.
    #[inline]
    #[must_use]
    pub fn palette_bones_u16(&self) -> &[u16] {
        &self.palette_bones_u16
    }

    /// Palette-order inverse bind affines.
    #[inline]
    #[must_use]
    pub fn inverse_bind(&self) -> &[Affine3A] {
        &self.inverse_bind
    }

    /// Converts a skeleton palette index to its DFS `BoneId`.
    #[inline]
    #[must_use]
    pub fn palette_to_dfs(&self, palette_index: usize) -> Option<afterpose::BoneId> {
        self.remap.old_to_new.get(palette_index).copied()
    }

    /// Converts a DFS `BoneId` back to its skeleton palette index.
    #[inline]
    #[must_use]
    pub fn dfs_to_palette(&self, bone: afterpose::BoneId) -> Option<usize> {
        self.remap.new_to_old.get(bone.index()).map(|&i| i as usize)
    }
}

/// Flat contiguous `parent < child` skeletal pose buffer attached alongside [`MeshSkin3d`].
/// Allows `prepose` / `afterpose` pipelines to skin directly into GPU palettes and optionally
/// restrict ECS `Transform` writeback to the ancestor closure of joints that host `BoneSocket`,
/// ragdoll, or external ECS constraints.
///
/// Defaults to full ECS joint writeback (`sync_all_ecs = true`) so renderers reading ECS
/// `GlobalTransform` palettes stay synchronized out of the box; calling
/// [`Self::with_ecs_sync_palette_joints`] or [`Self::mark_ecs_sync_palette_joint`] switches to
/// selective writeback over the requested joints and all of their ancestors so world-space
/// sockets and constraints always receive exact parent transforms.
#[derive(Clone, Debug, Component)]
pub struct SkinPoseBuffer3d {
    layout: Arc<CompiledSkinLayout>,
    pose: afterpose::Pose,
    /// When `true` (the default), every joint in the skeleton is written back to ECS `Transform`
    /// so renderers consuming ECS `GlobalTransform` palettes never stall.
    sync_all_ecs: bool,
    /// Sorted unique DFS bone indices (closed under parent ancestors) mirrored into ECS
    /// `Transform` when `sync_all_ecs` is `false`.
    ecs_sync_bones: Vec<afterpose::BoneId>,
}

impl PartialEq for SkinPoseBuffer3d {
    fn eq(&self, other: &Self) -> bool {
        let same_layout = Arc::ptr_eq(&self.layout, &other.layout)
            || (self.layout.parents_u16 == other.layout.parents_u16
                && self.layout.palette_bones_u16 == other.layout.palette_bones_u16
                && self.layout.afterpose_skeleton.rest_locals()
                    == other.layout.afterpose_skeleton.rest_locals()
                && self.layout.inverse_bind == other.layout.inverse_bind);
        same_layout
            && self.sync_all_ecs == other.sync_all_ecs
            && self.pose.root() == other.pose.root()
            && self.pose.locals() == other.pose.locals()
            && self.ecs_sync_bones == other.ecs_sync_bones
    }
}

impl SkinPoseBuffer3d {
    /// Allocates a flat `parent < child` pose buffer initialized to `skin`'s rest pose.
    /// Defaults to full ECS `Transform` writeback so existing ECS skinning consumers stay live.
    /// Returns `None` if the skin's skeleton cannot be compiled into a finite DFS layout.
    #[must_use]
    pub fn from_skin(skin: &MeshSkin3d) -> Option<Self> {
        let layout = Arc::clone(skin.compiled.as_ref()?);
        let pose = afterpose::Pose::from_rest(layout.afterpose_skeleton());
        Some(Self {
            layout,
            pose,
            sync_all_ecs: true,
            ecs_sync_bones: Vec::new(),
        })
    }

    /// Enables or disables full ECS `Transform` writeback for all joints in this buffer.
    pub fn set_full_ecs_sync(&mut self, enabled: bool) {
        self.sync_all_ecs = enabled;
    }

    /// Whether all joints (rather than only `ecs_sync_bones`) are written back to ECS `Transform`.
    #[inline]
    #[must_use]
    pub const fn is_full_ecs_sync(&self) -> bool {
        self.sync_all_ecs
    }

    /// Switches to selective ECS `Transform` writeback covering the given palette joint indices
    /// and their full ancestor chains (so world-space `BoneSocket`s and constraints stay exact
    /// even when shoulder/elbow/spine ancestors rotate).
    #[must_use]
    pub fn with_ecs_sync_palette_joints(
        mut self,
        palette_indices: impl IntoIterator<Item = usize>,
    ) -> Self {
        self.sync_all_ecs = false;
        for index in palette_indices {
            self.mark_ecs_sync_palette_joint(index);
        }
        self
    }

    /// Switches to selective ECS `Transform` writeback and registers `palette_index` along with
    /// every ancestor bone up to the root so world transforms remain accurate.
    pub fn mark_ecs_sync_palette_joint(&mut self, palette_index: usize) {
        self.sync_all_ecs = false;
        let skeleton = self.layout.afterpose_skeleton();
        let mut cursor = self.layout.palette_to_dfs(palette_index);
        while let Some(bone) = cursor {
            if let Err(pos) = self.ecs_sync_bones.binary_search(&bone) {
                self.ecs_sync_bones.insert(pos, bone);
            }
            cursor = skeleton.parent(bone);
        }
    }

    /// Clears the selective ECS sync list and disables full ECS writeback (pure GPU buffer mode).
    pub fn clear_ecs_sync_joints(&mut self) {
        self.sync_all_ecs = false;
        self.ecs_sync_bones.clear();
    }

    /// DFS bone indices currently synced back to ECS `Transform` components.
    #[inline]
    #[must_use]
    pub fn ecs_sync_bones(&self) -> &[afterpose::BoneId] {
        &self.ecs_sync_bones
    }

    /// Compiled DFS layout shared with the owning [`MeshSkin3d`].
    #[inline]
    #[must_use]
    pub fn layout(&self) -> &CompiledSkinLayout {
        &self.layout
    }

    /// Immutable view of the flat `afterpose::Pose`.
    #[inline]
    #[must_use]
    pub fn pose(&self) -> &afterpose::Pose {
        &self.pose
    }

    /// Mutable access to the flat `afterpose::Pose`.
    #[inline]
    #[must_use]
    pub fn pose_mut(&mut self) -> &mut afterpose::Pose {
        &mut self.pose
    }

    /// Samples a `prepose` `PCLIP` directly into this flat pose buffer with zero staging.
    pub fn sample_pclip(
        &mut self,
        clip: &SkeletalClipAsset,
        seconds: f64,
        binding: prepose::ClipBindingRef<'_>,
    ) -> Result<(), prepose::SampleError> {
        clip.sample_into_pose(
            seconds,
            binding,
            Some(self.layout.rest_local_pose.as_ref()),
            &mut self.pose,
        )
    }

    /// Writes either all joints (when `sync_all_ecs` is `true`) or the ancestor-closed
    /// `ecs_sync_bones` subset back into their live ECS `Transform` components.
    pub fn sync_selected_ecs_transforms(&self, skin: &MeshSkin3d, world: &mut World) {
        let joints = skin.joints();
        if self.sync_all_ecs {
            for (palette_index, &entity) in joints.iter().enumerate() {
                if let Some(bone) = self.layout.palette_to_dfs(palette_index)
                    && let Some(mut local) = world.get_mut::<Transform>(entity)
                {
                    let sampled = afterpose_to_nara_transform(self.pose.local(bone));
                    if *local != sampled {
                        *local = sampled;
                    }
                }
            }
            return;
        }
        for &bone in &self.ecs_sync_bones {
            if let Some(palette_index) = self.layout.dfs_to_palette(bone)
                && let Some(&entity) = joints.get(palette_index)
                && let Some(mut local) = world.get_mut::<Transform>(entity)
            {
                let sampled = afterpose_to_nara_transform(self.pose.local(bone));
                if *local != sampled {
                    *local = sampled;
                }
            }
        }
    }

    /// Deterministically encodes this buffer's fixed simulation state for `FixedCheckpoint`.
    #[cfg(feature = "runtime")]
    pub(crate) fn encode_fixed(&self, out: &mut nara_app::FixedBytes<'_>) {
        out.flag(self.sync_all_ecs);
        out.len_prefix(self.ecs_sync_bones.len());
        for &bone in &self.ecs_sync_bones {
            out.u64(u64::from(bone.0));
        }
        out.len_prefix(self.layout.parents_u16.len());
        for &p in &self.layout.parents_u16 {
            out.u64(u64::from(p));
        }
        out.len_prefix(self.layout.palette_bones_u16.len());
        for &b in &self.layout.palette_bones_u16 {
            out.u64(u64::from(b));
        }
        for affine in &self.layout.inverse_bind {
            for x in affine.to_cols_array() {
                out.f32(x);
            }
        }
        for x in self.pose.root().to_cols_array() {
            out.f32(x);
        }
        out.len_prefix(self.pose.locals().len());
        for tr in self.pose.locals() {
            for x in tr
                .translation
                .to_array()
                .into_iter()
                .chain(tr.rotation.to_array())
                .chain(tr.scale.to_array())
            {
                out.f32(x);
            }
        }
    }
}

/// Connects a mesh to the joint entities corresponding to its skeleton's palette order.
/// The renderer captures the joint globals in the host entity's completed local space.
/// Instances on the same host share this pose and apply their own placement afterward.
/// A missing joint leaves the entire mesh in its bind pose until the joint is available.
#[derive(Debug, Clone, Component)]
pub struct MeshSkin3d {
    skeleton: Arc<SkeletonAsset>,
    joints: Arc<[Entity]>,
    compiled: Option<Arc<CompiledSkinLayout>>,
}

impl MeshSkin3d {
    pub fn new(
        skeleton: Arc<SkeletonAsset>,
        joints: impl Into<Arc<[Entity]>>,
    ) -> Result<Self, MeshSkinError> {
        let joints = joints.into();
        let expected = skeleton.joints().len();
        if joints.len() != expected {
            return Err(MeshSkinError::JointCount {
                expected,
                actual: joints.len(),
            });
        }
        Ok(Self::from_validated(skeleton, joints))
    }

    fn from_validated(skeleton: Arc<SkeletonAsset>, joints: Arc<[Entity]>) -> Self {
        let compiled = CompiledSkinLayout::try_from_skeleton(&skeleton).map(Arc::new);
        Self {
            skeleton,
            joints,
            compiled,
        }
    }

    #[must_use]
    pub fn joints(&self) -> &[Entity] {
        &self.joints
    }

    /// The authored skeleton whose palette order is shared by [`Self::joints`].
    #[must_use]
    pub fn skeleton(&self) -> &SkeletonAsset {
        &self.skeleton
    }

    /// Compiled `parent < child` DFS layout for flat `prepose`/`afterpose` fast-path skinning.
    #[must_use]
    pub fn compiled_layout(&self) -> Option<&CompiledSkinLayout> {
        self.compiled.as_deref()
    }

    pub fn joints_named<'a>(&'a self, name: &'a str) -> impl Iterator<Item = Entity> + 'a {
        self.skeleton
            .joints()
            .iter()
            .zip(self.joints.iter().copied())
            .filter_map(move |(joint, entity)| (joint.name == name).then_some(entity))
    }

    /// Fast-path palette writer directly from a flat `parent < child` [`afterpose::Pose`],
    /// bypassing ECS `GlobalTransform` lookups completely. Returns `false` and clears `matrices`
    /// if the compiled layout is unavailable or any matrix is non-finite.
    pub fn write_palette_from_afterpose(
        &self,
        pose: &mut afterpose::Pose,
        mesh_from_world: Affine3A,
        matrices: &mut Vec<Mat4>,
    ) -> bool {
        matrices.clear();
        if !mesh_from_world.is_finite() {
            return false;
        }
        let Some(layout) = self.compiled.as_deref() else {
            return false;
        };
        matrices.resize(self.joints.len(), Mat4::IDENTITY);
        if pose
            .write_skin_matrices_mapped(
                layout.afterpose_skeleton(),
                mesh_from_world,
                layout.palette_bones(),
                layout.inverse_bind(),
                matrices,
            )
            .is_err()
            || matrices.iter().any(|m| !m.is_finite())
        {
            matrices.clear();
            return false;
        }
        true
    }

    /// Fast-path palette writer directly from a `prepose::LocalPoseRef` without ECS lookups.
    #[allow(clippy::too_many_arguments)]
    pub fn write_palette_from_prepose(
        &self,
        locals: prepose::LocalPoseRef<'_>,
        character_root: Affine3A,
        mesh_from_world: Affine3A,
        scale_inheritance: prepose::ScaleInheritance,
        model_scratch: &mut Vec<Affine3A>,
        matrices: &mut Vec<Mat4>,
    ) -> bool {
        matrices.clear();
        if !character_root.is_finite() || !mesh_from_world.is_finite() {
            return false;
        }
        let Some(layout) = self.compiled.as_deref() else {
            return false;
        };
        let n = layout.parents_u16().len();
        model_scratch.resize(n, Affine3A::IDENTITY);
        matrices.resize(self.joints.len(), Mat4::IDENTITY);
        let sk = layout.prepose_skeleton_view(0);
        if prepose::local_to_skinning_matrices_mapped(
            &sk,
            locals,
            character_root,
            mesh_from_world,
            scale_inheritance,
            layout.palette_bones_u16(),
            layout.inverse_bind(),
            model_scratch,
            matrices,
        )
        .is_err()
            || matrices.iter().any(|m| !m.is_finite())
        {
            matrices.clear();
            return false;
        }
        true
    }

    /// Fast-path palette writer directly from a [`SkinPoseBuffer3d`].
    pub fn write_palette_from_buffer(
        &self,
        buffer: &mut SkinPoseBuffer3d,
        mesh_from_world: Affine3A,
        matrices: &mut Vec<Mat4>,
    ) -> bool {
        self.write_palette_from_afterpose(&mut buffer.pose, mesh_from_world, matrices)
    }

    /// Writes the palette in mesh space using the inverse of the host's completed world transform.
    /// Clears the palette if a joint is missing or the pose is nonfinite.
    pub fn write_palette(&self, world: &World, mesh_from_world: Mat4, matrices: &mut Vec<Mat4>) {
        matrices.clear();
        if !mesh_from_world.is_finite() {
            return;
        }
        matrices.reserve(self.joints.len());
        for (&entity, joint) in self.joints.iter().zip(self.skeleton.joints()) {
            let Some(pose) = world.get::<GlobalTransform>(entity) else {
                matrices.clear();
                return;
            };
            let skin = mesh_from_world * pose.matrix() * Mat4::from(joint.inverse_bind);
            if !skin.is_finite() {
                matrices.clear();
                return;
            }
            matrices.push(skin);
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum MeshSkinError {
    #[error("the skeleton requires {expected} joint entities, received {actual}")]
    JointCount { expected: usize, actual: usize },
}
