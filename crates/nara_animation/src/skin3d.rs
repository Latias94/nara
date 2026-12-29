use std::sync::Arc;

use nara_asset::model::{ModelAsset, ModelNode, SkeletonAsset};
use nara_core::{Affine3A, Mat4};
use nara_ecs::{Component, Entity, World};
use nara_scene_data::spatial::{GlobalTransform, Transform};

use crate::skeletal_clip::{
    SkeletalClipAsset, afterpose_to_nara_transform, afterpose_to_prepose_transform,
    nara_to_afterpose_transform,
};

/// Precompiled `parent < child` DFS scene hierarchy shared across all [`CompiledSkinLayout`]s
/// and scene-level [`SkinPoseBuffer3d`] instances of one [`ModelAsset`].
#[derive(Debug)]
pub struct CompiledSceneSkeleton {
    afterpose_skeleton: afterpose::Skeleton,
    remap: afterpose::SkeletonRemap,
    parents_u16: Box<[u16]>,
    rest_local_pose: prepose::LocalPose,
    #[cfg(feature = "runtime")]
    pub(crate) graph_rest: Arc<[afterpose::Transform]>,
}

impl CompiledSceneSkeleton {
    fn from_builder(builder: afterpose::SkeletonBuilder) -> Option<Self> {
        let (afterpose_skeleton, remap) = builder.build().ok()?;
        let parents_u16: Box<[u16]> = afterpose_skeleton.parents().iter().map(|id| id.0).collect();
        let rest_prepose: Vec<prepose::Transform> = afterpose_skeleton
            .rest_locals()
            .iter()
            .copied()
            .map(afterpose_to_prepose_transform)
            .collect();
        let rest_local_pose = prepose::LocalPose::from_transforms(&rest_prepose);
        Some(Self {
            #[cfg(feature = "runtime")]
            graph_rest: Arc::from(afterpose_skeleton.rest_locals()),
            afterpose_skeleton,
            remap,
            parents_u16,
            rest_local_pose,
        })
    }

    /// Compiles a unified full-scene `parent < child` DFS skeleton once over all `nodes`
    /// (matching `baozi::Scene::nodes_preorder()`, `prepose-baozi`, and `afterpose-baozi`
    /// `NCHR v1` 1-to-1). Returns `None` if `nodes` is empty, exceeds the 65,534-bone limit, or
    /// contains a non-finite / singular transform.
    #[must_use]
    pub fn try_from_scene_nodes(nodes: &[ModelNode]) -> Option<Self> {
        if nodes.is_empty() || nodes.len() >= u16::MAX as usize {
            return None;
        }
        let mut builder = afterpose::SkeletonBuilder::new(afterpose::CoordSystem::RH_Y_UP);
        for node in nodes {
            let local = Transform::try_from_affine(node.local_transform)?;
            let parent = match node.parent {
                Some(p) => Some(u16::try_from(p).ok()?),
                None => None,
            };
            builder.add_bone(parent, nara_to_afterpose_transform(local));
        }
        Self::from_builder(builder)
    }

    /// Compiles a unified full-scene `parent < child` DFS skeleton once for `model`.
    #[must_use]
    pub fn try_from_model(model: &ModelAsset) -> Option<Self> {
        Self::try_from_scene_nodes(model.nodes())
    }

    /// Number of bones in the compiled DFS skeleton.
    #[inline]
    #[must_use]
    pub fn bone_count(&self) -> usize {
        self.afterpose_skeleton.len()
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

    /// Rest local pose in compiled DFS order for `prepose` sampling fallbacks.
    #[inline]
    #[must_use]
    pub fn rest_local_pose(&self) -> &prepose::LocalPose {
        &self.rest_local_pose
    }

    /// Converts an authored scene/source node index (`0..bone_count()`) to its DFS `BoneId`.
    #[inline]
    #[must_use]
    pub fn scene_node_to_dfs(&self, node_index: usize) -> Option<afterpose::BoneId> {
        self.remap
            .old_to_new
            .get(node_index)
            .copied()
            .filter(|id| id.is_some())
    }

    /// Converts a DFS `BoneId` back to its authored scene/source node index.
    #[inline]
    #[must_use]
    pub fn dfs_to_scene_node(&self, bone: afterpose::BoneId) -> Option<usize> {
        self.remap.new_to_old.get(bone.index()).map(|&i| i as usize)
    }
}

/// Precompiled `parent < child` DFS skeleton layout bridging either a standalone
/// [`SkeletonAsset`] or a unified full-scene [`ModelAsset`] hierarchy (`baozi::Scene::nodes_preorder`)
/// to `prepose` and `afterpose` flat pose buffers and GPU skin palettes.
#[derive(Debug)]
pub struct CompiledSkinLayout {
    scene: Arc<CompiledSceneSkeleton>,
    palette_bones_u16: Box<[u16]>,
    palette_bones_id: Box<[afterpose::BoneId]>,
    dfs_to_palette: Box<[Option<usize>]>,
    inverse_bind: Box<[Affine3A]>,
    clip_binding: Option<prepose::ClipBinding>,
}

impl CompiledSkinLayout {
    /// Compiles a standalone `SkeletonAsset` (which may store joints in arbitrary palette order)
    /// into strict DFS pre-order (`parent < child`) for `prepose` and `afterpose`. Returns `None`
    /// if any bind transform is singular/non-finite or exceeds the 65,534-bone limit.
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
        let scene = Arc::new(CompiledSceneSkeleton::from_builder(builder)?);
        let palette_bones_id: Box<[afterpose::BoneId]> = scene.remap.old_to_new.clone();
        let palette_bones_u16: Box<[u16]> = palette_bones_id.iter().map(|id| id.0).collect();
        let dfs_to_palette: Box<[Option<usize>]> = scene
            .remap
            .new_to_old
            .iter()
            .map(|&old| Some(old as usize))
            .collect();
        let inverse_bind: Box<[Affine3A]> = joints.iter().map(|joint| joint.inverse_bind).collect();
        Some(Self {
            scene,
            palette_bones_u16,
            palette_bones_id,
            dfs_to_palette,
            inverse_bind,
            clip_binding: None,
        })
    }

    /// Binds one skin palette (`skin_joint_nodes` + `skeleton`'s inverse binds) against an
    /// already-compiled shared [`CompiledSceneSkeleton`], avoiding redundant `O(S * N)` skeleton
    /// compilations across multi-skin models.
    #[must_use]
    pub fn from_shared_scene_skeleton(
        scene: Arc<CompiledSceneSkeleton>,
        skin_joint_nodes: &[u32],
        skeleton: &SkeletonAsset,
    ) -> Option<Self> {
        let joints = skeleton.joints();
        if skin_joint_nodes.len() != joints.len() {
            return None;
        }
        let bone_count = scene.bone_count();
        let mut palette_bones_id = Vec::with_capacity(skin_joint_nodes.len());
        let mut palette_bones_u16 = Vec::with_capacity(skin_joint_nodes.len());
        let mut dfs_to_palette = vec![None; bone_count];
        for (palette_slot, &node_index) in skin_joint_nodes.iter().enumerate() {
            let bone_id = *scene.remap.old_to_new.get(node_index as usize)?;
            if !bone_id.is_some() || bone_id.index() >= bone_count {
                return None;
            }
            if dfs_to_palette[bone_id.index()].is_some() {
                return None;
            }
            dfs_to_palette[bone_id.index()] = Some(palette_slot);
            palette_bones_id.push(bone_id);
            palette_bones_u16.push(bone_id.0);
        }
        let inverse_bind: Box<[Affine3A]> = joints.iter().map(|joint| joint.inverse_bind).collect();
        Some(Self {
            scene,
            palette_bones_u16: palette_bones_u16.into_boxed_slice(),
            palette_bones_id: palette_bones_id.into_boxed_slice(),
            dfs_to_palette: dfs_to_palette.into_boxed_slice(),
            inverse_bind,
            clip_binding: None,
        })
    }

    /// Creates a scene-level layout with no GPU skinning palette, sharing `scene` for whole-model
    /// [`SkinPoseBuffer3d`] writeback on an animation root entity.
    #[must_use]
    pub fn from_scene_skeleton_only(scene: Arc<CompiledSceneSkeleton>) -> Self {
        let bone_count = scene.bone_count();
        Self {
            scene,
            palette_bones_u16: Box::new([]),
            palette_bones_id: Box::new([]),
            dfs_to_palette: vec![None; bone_count].into_boxed_slice(),
            inverse_bind: Box::new([]),
            clip_binding: None,
        }
    }

    /// Shared compiled DFS scene hierarchy underlying this layout.
    #[inline]
    #[must_use]
    pub fn scene_skeleton(&self) -> &Arc<CompiledSceneSkeleton> {
        &self.scene
    }

    /// Compiles a unified full-scene `parent < child` DFS layout over all nodes in `nodes`
    /// (matching `baozi::Scene::nodes_preorder()`, `prepose-baozi`, and `afterpose-baozi` `NCHR v1`
    /// 1-to-1) and binds each skin palette slot `0..M` in `skin_joint_nodes` to its exact DFS
    /// `afterpose::BoneId` while retaining `skeleton`'s `M` inverse-bind matrices.
    ///
    /// Non-joint scene ancestors (such as an animated `Avatar` or `Armature` root) remain part of
    /// the unified DFS skeleton so `PCLIP` tracks drive them directly with `Identity` binding and
    /// their motion propagates cleanly through FK into all descendant skin joints.
    #[must_use]
    pub fn try_from_scene_nodes(
        nodes: &[ModelNode],
        skin_joint_nodes: &[u32],
        skeleton: &SkeletonAsset,
    ) -> Option<Self> {
        if skin_joint_nodes.len() != skeleton.joints().len() {
            return None;
        }
        let scene = Arc::new(CompiledSceneSkeleton::try_from_scene_nodes(nodes)?);
        Self::from_shared_scene_skeleton(scene, skin_joint_nodes, skeleton)
    }

    /// Compiles a unified full-scene DFS layout from `model` for the `skin_index`-th skinned node
    /// in node order, pairing `model.nodes()`'s DFS hierarchy with `skeleton`'s inverse binds.
    #[must_use]
    pub fn try_from_model_skin(
        model: &ModelAsset,
        skin_index: usize,
        skeleton: &SkeletonAsset,
    ) -> Option<Self> {
        let skin = model
            .nodes()
            .iter()
            .filter_map(|node| node.skin.as_ref())
            .nth(skin_index)?;
        Self::try_from_scene_nodes(model.nodes(), &skin.joints, skeleton)
    }

    /// Compiles a unified full-scene DFS layout from `model` for the skin attached to `node_index`.
    #[must_use]
    pub fn try_from_model_node_skin(
        model: &ModelAsset,
        node_index: usize,
        skeleton: &SkeletonAsset,
    ) -> Option<Self> {
        let skin = model.nodes().get(node_index)?.skin.as_ref()?;
        Self::try_from_scene_nodes(model.nodes(), &skin.joints, skeleton)
    }

    /// Attaches an explicit [`prepose::ClipBinding`] remap (e.g. for partial or reordered clips
    /// targeting this layout's DFS skeleton). Returns `None` if the binding targets a different
    /// bone count or contains any out-of-bounds joint index.
    #[must_use]
    pub fn with_clip_binding(mut self, binding: prepose::ClipBinding) -> Option<Self> {
        let expected = self.scene.afterpose_skeleton.len();
        match &binding {
            prepose::ClipBinding::Identity { joint_count } if *joint_count == expected => {}
            prepose::ClipBinding::Mapped {
                target_joint_count,
                track_to_joint,
                ..
            } if *target_joint_count == expected
                && track_to_joint.iter().all(|&j| (j as usize) < expected) => {}
            _ => return None,
        }
        self.clip_binding = Some(binding);
        Some(self)
    }

    /// Optional explicit clip-to-skeleton remap configured on this layout.
    #[inline]
    #[must_use]
    pub fn clip_binding(&self) -> Option<&prepose::ClipBinding> {
        self.clip_binding.as_ref()
    }

    /// Resolves a validated [`prepose::ClipBindingRef`] for sampling a clip with `clip_joint_count`
    /// tracks into this layout's DFS skeleton.
    #[inline]
    #[must_use]
    pub fn resolve_clip_binding(
        &self,
        clip_joint_count: usize,
    ) -> Option<prepose::ClipBindingRef<'_>> {
        if let Some(binding) = &self.clip_binding {
            match binding {
                prepose::ClipBinding::Identity { joint_count }
                    if *joint_count == clip_joint_count =>
                {
                    return Some(binding.as_ref());
                }
                prepose::ClipBinding::Mapped { track_to_joint, .. }
                    if track_to_joint.len() == clip_joint_count =>
                {
                    return Some(binding.as_ref());
                }
                _ => return None,
            }
        }
        (clip_joint_count == self.scene.afterpose_skeleton.len()).then_some(
            prepose::ClipBindingRef::Identity {
                joint_count: clip_joint_count,
            },
        )
    }

    /// Number of bones in the compiled DFS skeleton (all reachable scene nodes for full-scene
    /// layouts, or palette joint count for standalone skeleton layouts).
    #[inline]
    #[must_use]
    pub fn bone_count(&self) -> usize {
        self.scene.afterpose_skeleton.len()
    }

    /// Number of GPU skinning palette slots bound to this layout.
    #[inline]
    #[must_use]
    pub fn palette_len(&self) -> usize {
        self.palette_bones_id.len()
    }

    #[inline]
    #[must_use]
    pub fn afterpose_skeleton(&self) -> &afterpose::Skeleton {
        &self.scene.afterpose_skeleton
    }

    #[inline]
    #[must_use]
    pub fn remap(&self) -> &afterpose::SkeletonRemap {
        &self.scene.remap
    }

    /// Strict `parent < child` parent index array (`prepose::NO_PARENT` for roots).
    #[inline]
    #[must_use]
    pub fn parents_u16(&self) -> &[u16] {
        &self.scene.parents_u16
    }

    /// `prepose::SkeletonView` over this compiled topology and rest pose.
    #[inline]
    #[must_use]
    pub fn prepose_skeleton_view(&self, skeleton_hash: u64) -> prepose::SkeletonView<'_> {
        prepose::SkeletonView {
            parents: &self.scene.parents_u16,
            rest_pose: self.scene.rest_local_pose.as_ref(),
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

    /// Converts a skeleton palette index (`0..palette_len()`) to its DFS `BoneId`.
    #[inline]
    #[must_use]
    pub fn palette_to_dfs(&self, palette_index: usize) -> Option<afterpose::BoneId> {
        self.palette_bones_id.get(palette_index).copied()
    }

    /// Converts a DFS `BoneId` back to its skeleton palette index, returning `None` for non-joint
    /// scene nodes (such as an `Avatar` or `Armature` ancestor, or joints belonging to another skin).
    #[inline]
    #[must_use]
    pub fn dfs_to_palette(&self, bone: afterpose::BoneId) -> Option<usize> {
        self.dfs_to_palette.get(bone.index()).copied().flatten()
    }

    /// Converts an authored scene/source node index (`0..bone_count()`) to its DFS `BoneId`.
    #[inline]
    #[must_use]
    pub fn scene_node_to_dfs(&self, node_index: usize) -> Option<afterpose::BoneId> {
        self.scene.scene_node_to_dfs(node_index)
    }

    /// Converts a DFS `BoneId` back to its authored scene/source node index.
    #[inline]
    #[must_use]
    pub fn dfs_to_scene_node(&self, bone: afterpose::BoneId) -> Option<usize> {
        self.scene.dfs_to_scene_node(bone)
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
    /// When `true` (the default), every bound joint (and any mapped scene entity) is written back
    /// to ECS `Transform` so renderers consuming ECS `GlobalTransform` palettes never stall.
    sync_all_ecs: bool,
    /// Sorted unique DFS bone indices (closed under parent ancestors) mirrored into ECS
    /// `Transform` when `sync_all_ecs` is `false`.
    ecs_sync_bones: Vec<afterpose::BoneId>,
    /// Optional ECS entity table indexed by DFS `BoneId` (`0..layout.bone_count()`), allowing
    /// full-scene layouts to mirror non-joint animated ancestors (like `Avatar`/`Armature`) back
    /// into ECS `Transform` alongside skin palette joints.
    scene_entities: Option<Arc<[Option<Entity>]>>,
}

impl PartialEq for SkinPoseBuffer3d {
    fn eq(&self, other: &Self) -> bool {
        let same_scene = Arc::ptr_eq(&self.layout.scene, &other.layout.scene)
            || (self.layout.scene.parents_u16 == other.layout.scene.parents_u16
                && self.layout.scene.afterpose_skeleton.rest_locals()
                    == other.layout.scene.afterpose_skeleton.rest_locals());
        let same_layout = Arc::ptr_eq(&self.layout, &other.layout)
            || (same_scene
                && self.layout.palette_bones_u16 == other.layout.palette_bones_u16
                && self.layout.dfs_to_palette == other.layout.dfs_to_palette
                && self.layout.inverse_bind == other.layout.inverse_bind
                && clip_bindings_eq(
                    self.layout.clip_binding.as_ref(),
                    other.layout.clip_binding.as_ref(),
                ));
        same_layout
            && self.sync_all_ecs == other.sync_all_ecs
            && self.pose.root() == other.pose.root()
            && self.pose.locals() == other.pose.locals()
            && self.ecs_sync_bones == other.ecs_sync_bones
            && self.scene_entities == other.scene_entities
    }
}

fn clip_bindings_eq(a: Option<&prepose::ClipBinding>, b: Option<&prepose::ClipBinding>) -> bool {
    match (a, b) {
        (None, None) => true,
        (
            Some(prepose::ClipBinding::Identity { joint_count: ja }),
            Some(prepose::ClipBinding::Identity { joint_count: jb }),
        ) => ja == jb,
        (
            Some(prepose::ClipBinding::Mapped {
                target_joint_count: ta,
                track_to_joint: ma,
                missing_policy: pa,
                coverage_mask: ca,
            }),
            Some(prepose::ClipBinding::Mapped {
                target_joint_count: tb,
                track_to_joint: mb,
                missing_policy: pb,
                coverage_mask: cb,
            }),
        ) => ta == tb && ma == mb && pa == pb && ca == cb,
        _ => false,
    }
}

impl SkinPoseBuffer3d {
    /// Allocates a flat `parent < child` pose buffer initialized to `skin`'s rest pose.
    /// Defaults to full ECS `Transform` writeback so existing ECS skinning consumers stay live.
    /// Returns `None` if the skin's skeleton cannot be compiled into a finite DFS layout.
    #[must_use]
    pub fn from_skin(skin: &MeshSkin3d) -> Option<Self> {
        let layout = Arc::clone(skin.compiled.as_ref()?);
        Some(Self::from_layout(layout))
    }

    /// Allocates a flat `parent < child` pose buffer directly from a precompiled
    /// [`CompiledSkinLayout`] (such as a unified full-scene layout shared across multiple skins).
    #[must_use]
    pub fn from_layout(layout: Arc<CompiledSkinLayout>) -> Self {
        let pose = afterpose::Pose::from_rest(layout.afterpose_skeleton());
        Self {
            layout,
            pose,
            sync_all_ecs: true,
            ecs_sync_bones: Vec::new(),
            scene_entities: None,
        }
    }

    /// Binds live ECS entities indexed by authored [`ModelAsset::nodes`] order so non-joint
    /// animated scene nodes (such as `Avatar` / `Armature`) also sync back to ECS `Transform`s.
    #[must_use]
    pub fn with_scene_entities(mut self, entities_by_node_index: &[Entity]) -> Self {
        let mut by_dfs = vec![None; self.layout.bone_count()];
        for (node_index, &entity) in entities_by_node_index.iter().enumerate() {
            if let Some(bone) = self.layout.scene_node_to_dfs(node_index) {
                by_dfs[bone.index()] = Some(entity);
            }
        }
        self.scene_entities = Some(by_dfs.into());
        self
    }

    /// Optional ECS entity bindings in DFS bone order (`0..layout.bone_count()`).
    #[inline]
    #[must_use]
    pub fn scene_entities(&self) -> Option<&[Option<Entity>]> {
        self.scene_entities.as_deref()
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

    /// Compiled DFS layout shared with the owning [`MeshSkin3d`] or scene animation root.
    #[inline]
    #[must_use]
    pub fn layout(&self) -> &CompiledSkinLayout {
        &self.layout
    }

    /// Shared [`Arc`] handle to the compiled DFS layout (useful for ownership checks).
    #[inline]
    #[must_use]
    pub fn layout_arc(&self) -> &Arc<CompiledSkinLayout> {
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
            Some(self.layout.scene.rest_local_pose.as_ref()),
            &mut self.pose,
        )
    }

    /// Samples a `prepose` `PDB0` pose database clip directly into this flat pose buffer using
    /// `chunks` when resident and falling back seamlessly to `hot_clip` anchors.
    pub fn sample_pose_database(
        &mut self,
        database: &crate::skeletal_clip::PoseDatabaseAsset,
        clip_id: u32,
        hot_clip: &SkeletalClipAsset,
        seconds: f64,
        binding: prepose::ClipBindingRef<'_>,
        chunks: &(impl prepose::ChunkProvider + ?Sized),
    ) -> Result<prepose::SampleTier, prepose::SampleError> {
        let rest = Some(self.layout.scene.rest_local_pose.as_ref());
        let mut tier = prepose::SampleTier::HotFallback;
        let mut err = None;
        self.pose.mutate_locals_all(|locals| {
            match database
                .sample_into_afterpose(clip_id, hot_clip, seconds, binding, rest, chunks, locals)
            {
                Ok(t) => tier = t,
                Err(e) => err = Some(e),
            }
        });
        match err {
            Some(e) => Err(e),
            None => Ok(tier),
        }
    }

    /// Writes either all joints/mapped scene entities (when `sync_all_ecs` is `true`) or the
    /// ancestor-closed `ecs_sync_bones` subset back into their live ECS `Transform` components.
    /// Non-joint scene nodes (where `dfs_to_palette` returns `None`) are written via
    /// `scene_entities` when bound and cleanly skipped otherwise.
    pub fn sync_selected_ecs_transforms(&self, skin: &MeshSkin3d, world: &mut World) {
        let joints = skin.joints();
        let entity_for_bone = |bone: afterpose::BoneId| -> Option<Entity> {
            self.scene_entities
                .as_deref()
                .and_then(|entities| entities.get(bone.index()).copied().flatten())
                .or_else(|| {
                    self.layout
                        .dfs_to_palette(bone)
                        .and_then(|palette_index| joints.get(palette_index).copied())
                })
        };
        if self.sync_all_ecs {
            for bone_index in 0..self.layout.bone_count() {
                let bone = afterpose::BoneId(bone_index as u16);
                if let Some(entity) = entity_for_bone(bone)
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
            if let Some(entity) = entity_for_bone(bone)
                && let Some(mut local) = world.get_mut::<Transform>(entity)
            {
                let sampled = afterpose_to_nara_transform(self.pose.local(bone));
                if *local != sampled {
                    *local = sampled;
                }
            }
        }
    }

    /// Writes bound `scene_entities` back into ECS `Transform` when no [`MeshSkin3d`] lives on the
    /// same entity (for example, a shared model root driving multiple skinned child meshes).
    pub fn sync_scene_entities_only(&self, world: &mut World) {
        let Some(entities) = self.scene_entities.as_deref() else {
            return;
        };
        if self.sync_all_ecs {
            for (bone_index, slot) in entities.iter().enumerate() {
                if let Some(entity) = *slot
                    && let Some(mut local) = world.get_mut::<Transform>(entity)
                {
                    let sampled = afterpose_to_nara_transform(
                        self.pose.local(afterpose::BoneId(bone_index as u16)),
                    );
                    if *local != sampled {
                        *local = sampled;
                    }
                }
            }
            return;
        }
        for &bone in &self.ecs_sync_bones {
            if let Some(entity) = entities.get(bone.index()).copied().flatten()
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
        out.option(self.scene_entities.as_deref(), |out, entities| {
            out.len_prefix(entities.len());
            for &entity in entities {
                out.option(entity, |out, e| out.entity(e));
            }
        });
        out.len_prefix(self.layout.scene.parents_u16.len());
        for &p in &self.layout.scene.parents_u16 {
            out.u64(u64::from(p));
        }
        out.len_prefix(self.layout.palette_bones_u16.len());
        for &b in &self.layout.palette_bones_u16 {
            out.u64(u64::from(b));
        }
        out.option(
            self.layout.clip_binding.as_ref(),
            |out, binding| match binding {
                prepose::ClipBinding::Identity { joint_count } => {
                    out.tag(0);
                    out.len_prefix(*joint_count);
                }
                prepose::ClipBinding::Mapped {
                    target_joint_count,
                    track_to_joint,
                    missing_policy,
                    ..
                } => {
                    out.tag(1);
                    out.len_prefix(*target_joint_count);
                    out.tag(*missing_policy as u8);
                    out.len_prefix(track_to_joint.len());
                    for &j in track_to_joint {
                        out.u64(u64::from(j));
                    }
                }
            },
        );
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

    /// Replaces the compiled DFS layout with a custom or unified full-scene layout (such as one
    /// built via [`CompiledSkinLayout::try_from_model_skin`]). Returns [`MeshSkinError::JointCount`]
    /// if the layout's palette size does not match `self.joints().len()`.
    pub fn with_compiled_layout(
        mut self,
        layout: Arc<CompiledSkinLayout>,
    ) -> Result<Self, MeshSkinError> {
        let expected = self.joints.len();
        let actual = layout.palette_len();
        if actual != expected {
            return Err(MeshSkinError::JointCount { expected, actual });
        }
        self.compiled = Some(layout);
        Ok(self)
    }

    /// Rebinds this skin's compiled DFS layout against the unified full-scene DFS skeleton of
    /// `model` for its `skin_index`-th skinned node. Returns `None` if the model skin cannot be
    /// resolved or does not match `self.skeleton()`.
    #[must_use]
    pub fn try_with_model_skin(mut self, model: &ModelAsset, skin_index: usize) -> Option<Self> {
        let layout = CompiledSkinLayout::try_from_model_skin(model, skin_index, &self.skeleton)?;
        if layout.palette_len() != self.joints.len() {
            return None;
        }
        self.compiled = Some(Arc::new(layout));
        Some(self)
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
