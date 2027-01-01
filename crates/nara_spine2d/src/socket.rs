use crate::{SpineAsset, SpinePlayer};
use nara_core::{Affine2, Vec2};
use nara_ecs::Component;
use nara_scene_data::spatial::GlobalTransform;
use spine2d::SkeletonDataId;

/// Cached bone index scoped to one skeleton export. A socket can be shared
/// across instances and never silently rebinds to a different skeleton.
#[derive(Component, Debug, Clone, Copy)]
pub struct SpineBoneSocket2d {
    data: SkeletonDataId,
    index: usize,
}
impl SpineBoneSocket2d {
    pub fn new(asset: &SpineAsset, name: &str) -> Option<Self> {
        Some(Self {
            data: asset.data().id(),
            index: asset.data().find_bone_index(name)?,
        })
    }
    /// Computed Spine world transform, local to the Nara player entity.
    /// Includes constraints, skeleton translation and axis flips.
    pub fn local(self, player: &SpinePlayer) -> Option<SpineBonePose2d> {
        let skeleton = player.skeleton();
        let bone = skeleton.bones().get(self.index)?;
        if self.data != skeleton.data().id() || !bone.is_active() {
            return None;
        }
        Some(SpineBonePose2d::from_affine(Affine2::from_cols(
            Vec2::new(bone.a(), bone.c()),
            Vec2::new(bone.b(), bone.d()),
            Vec2::new(bone.world_x(), bone.world_y()),
        )))
    }
    /// Scene-space pose using the player's propagated global transform.
    pub fn world(self, player: &SpinePlayer, global: &GlobalTransform) -> Option<SpineBonePose2d> {
        let (position, x, y, _) = global.affine_2d_axes();
        Some(SpineBonePose2d::from_affine(
            Affine2::from_cols(x, y, position) * self.local(player)?.affine,
        ))
    }
}

/// Use the full affine for hit tests. TRS drops the Y axis projection onto
/// X when sheared. Reflections are represented by negative Y scale.
#[derive(Clone, Copy, Debug)]
pub struct SpineBonePose2d {
    pub affine: Affine2,
    pub translation: Vec2,
    pub rotation_radians: f32,
    pub scale: Vec2,
    pub has_shear: bool,
    pub non_uniform_scale: bool,
    pub singular: bool,
}
impl SpineBonePose2d {
    pub fn from_affine(affine: Affine2) -> Self {
        // Products of finite f32 axes can overflow or underflow before normalization.
        let x = affine.matrix2.x_axis.as_dvec2();
        let y = affine.matrix2.y_axis.as_dvec2();
        let (sx, sy) = (x.length(), y.length());
        let axis = x
            .try_normalize()
            .or_else(|| (-y.perp()).try_normalize())
            .unwrap_or(Vec2::X.as_dvec2());
        const EPS: f64 = 1e-5;
        Self {
            affine,
            translation: affine.translation,
            rotation_radians: axis.to_angle() as f32,
            scale: Vec2::new(sx as f32, axis.perp_dot(y) as f32),
            has_shear: x.dot(y).abs() > EPS * sx * sy,
            non_uniform_scale: (sx - sy).abs() > EPS * sx.max(sy),
            singular: x.perp_dot(y).abs() <= EPS * sx * sy,
        }
    }
}
