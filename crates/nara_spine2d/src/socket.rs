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
        SpineBonePose2d::from_affine(Affine2::from_cols(
            Vec2::new(bone.a(), bone.c()),
            Vec2::new(bone.b(), bone.d()),
            Vec2::new(bone.world_x(), bone.world_y()),
        ))
    }
    /// Scene-space pose using the player's propagated global transform.
    pub fn world(self, player: &SpinePlayer, global: &GlobalTransform) -> Option<SpineBonePose2d> {
        let (position, x, y, _) = global.affine_2d_axes();
        SpineBonePose2d::from_affine(
            Affine2::from_cols(x, y, position) * self.local(player)?.affine,
        )
    }
}

/// Finite socket geometry. Use the full affine for hit tests and exact transforms.
#[derive(Clone, Copy, Debug)]
pub struct SpineBonePose2d {
    pub affine: Affine2,
    pub translation: Vec2,
    /// Absent when a nonzero component rounds to zero or overflows in f32.
    /// Representability is independent of geometric singularity.
    pub trs: Option<SpineBoneTrs2d>,
    pub has_shear: bool,
    pub non_uniform_scale: bool,
    pub singular: bool,
}

/// Projection that drops the Y axis component along X and puts reflection on Y.
#[derive(Clone, Copy, Debug)]
pub struct SpineBoneTrs2d {
    pub translation: Vec2,
    pub rotation_radians: f32,
    pub scale: Vec2,
}

impl SpineBoneTrs2d {
    fn checked(translation: Vec2, angle: f64, sx: f64, sy: f64) -> Option<Self> {
        fn component(value: f64) -> Option<f32> {
            let rounded = value as f32;
            (rounded.is_finite() && (value == 0.0 || rounded != 0.0)).then_some(rounded)
        }
        Some(Self {
            translation,
            rotation_radians: component(angle)?,
            scale: Vec2::new(component(sx)?, component(sy)?),
        })
    }
}

impl SpineBonePose2d {
    /// Rejects non-finite axes or translation. All finite affines retain their geometry.
    pub fn from_affine(affine: Affine2) -> Option<Self> {
        if !affine.is_finite() {
            return None;
        }
        // Products of finite f32 axes can overflow or underflow before normalization.
        let x = affine.matrix2.x_axis.as_dvec2();
        let y = affine.matrix2.y_axis.as_dvec2();
        let (sx, sy) = (x.length(), y.length());
        let det = x.perp_dot(y);
        // Compute the determinant before dividing to preserve exact collinearity.
        let (axis, projected_y) = if sx != 0.0 {
            (x, det / sx)
        } else if sy != 0.0 {
            (-y.perp(), sy)
        } else {
            (Vec2::X.as_dvec2(), 0.0)
        };
        const EPS: f64 = 1e-5;
        Some(Self {
            affine,
            translation: affine.translation,
            trs: SpineBoneTrs2d::checked(affine.translation, axis.to_angle(), sx, projected_y),
            has_shear: x.dot(y).abs() > EPS * sx * sy,
            non_uniform_scale: (sx - sy).abs() > EPS * sx.max(sy),
            singular: det.abs() <= EPS * sx * sy,
        })
    }
}
