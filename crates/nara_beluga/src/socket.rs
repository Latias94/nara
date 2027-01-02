use beluga_core::{Affine2d, RigInstance, SocketPose2d};
use nara_core::{Affine2, Vec2};
use nara_scene_data::spatial::GlobalTransform;

/// Decomposed 2D socket pose in Nara math types, converted from [`SocketPose2d`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct BelugaSocket2d {
    pub world_affine: Affine2,
    pub translation: Vec2,
    pub rotation_rad: f32,
    pub scale: Vec2,
    pub has_shear: bool,
    pub is_singular: bool,
}

impl From<SocketPose2d> for BelugaSocket2d {
    fn from(pose: SocketPose2d) -> Self {
        Self::from_pose(pose)
    }
}

impl BelugaSocket2d {
    const SINGULAR_FALLBACK: Self = Self {
        world_affine: Affine2::ZERO,
        translation: Vec2::ZERO,
        rotation_rad: 0.0,
        scale: Vec2::ZERO,
        has_shear: false,
        is_singular: true,
    };

    /// Converts a [`SocketPose2d`] into Nara's `Affine2` / `Vec2` socket representation,
    /// using `f64` relative singularity/shear tolerances and guarding non-finite transforms.
    pub fn from_pose(pose: SocketPose2d) -> Self {
        let world_affine = Affine2::from_cols(
            Vec2::new(pose.world_affine.a, pose.world_affine.c),
            Vec2::new(pose.world_affine.b, pose.world_affine.d),
            Vec2::new(pose.world_affine.tx, pose.world_affine.ty),
        );
        if !world_affine.is_finite() {
            return Self::SINGULAR_FALLBACK;
        }
        let x = world_affine.matrix2.x_axis.as_dvec2();
        let y = world_affine.matrix2.y_axis.as_dvec2();
        let sx = x.length();
        let sy = y.length();
        let det = x.perp_dot(y);
        const EPS: f64 = 1e-5;
        let is_singular = !det.is_finite()
            || !sx.is_finite()
            || !sy.is_finite()
            || sx == 0.0
            || sy == 0.0
            || det.abs() <= EPS * sx * sy;
        let has_shear = sx > 0.0 && sy > 0.0 && x.dot(y).abs() > EPS * sx * sy;
        let translation = Vec2::from_array(pose.translation);
        let scale = Vec2::from_array(pose.scale);
        Self {
            world_affine,
            translation: if translation.is_finite() {
                translation
            } else {
                world_affine.translation
            },
            rotation_rad: if pose.rotation_rad.is_finite() {
                pose.rotation_rad
            } else {
                0.0
            },
            scale: if scale.is_finite() { scale } else { Vec2::ZERO },
            has_shear,
            is_singular,
        }
    }

    /// Extracts a bone socket pose in rig-local space by bone index.
    /// Returns `None` if the bone does not exist or is deactivated by the active skin.
    pub fn from_bone(rig: &RigInstance, bone: u16) -> Option<Self> {
        if !rig
            .active_bones
            .get(bone as usize)
            .copied()
            .unwrap_or(false)
        {
            return None;
        }
        rig.socket_pose(bone).map(Self::from_pose)
    }

    /// Extracts a bone socket pose in rig-local space by bone name.
    pub fn from_bone_name(rig: &RigInstance, name: &str) -> Option<Self> {
        let bone = rig
            .data
            .bones
            .iter()
            .position(|b| b.name == name)
            .and_then(|idx| u16::try_from(idx).ok())?;
        Self::from_bone(rig, bone)
    }

    /// Extracts an active `Point` attachment socket pose in rig-local space by slot index.
    pub fn from_point_attachment(rig: &RigInstance, slot: u16) -> Option<Self> {
        rig.point_attachment_pose(slot).map(Self::from_pose)
    }

    /// Extracts an active `Point` attachment socket pose in rig-local space by slot name.
    pub fn from_point_slot_name(rig: &RigInstance, slot_name: &str) -> Option<Self> {
        let slot = rig
            .data
            .slots
            .iter()
            .position(|s| s.name == slot_name)
            .and_then(|idx| u16::try_from(idx).ok())?;
        Self::from_point_attachment(rig, slot)
    }

    /// Transforms this rig-local socket into scene world space using the entity's [`GlobalTransform`].
    pub fn in_world(self, global: &GlobalTransform) -> Self {
        let (position, x, y, _) = global.affine_2d_axes();
        let combined = Affine2::from_cols(x, y, position) * self.world_affine;
        if !combined.is_finite() {
            return Self::SINGULAR_FALLBACK;
        }
        let affine_2d = Affine2d {
            a: combined.matrix2.x_axis.x,
            b: combined.matrix2.y_axis.x,
            c: combined.matrix2.x_axis.y,
            d: combined.matrix2.y_axis.y,
            tx: combined.translation.x,
            ty: combined.translation.y,
        };
        Self::from_pose(SocketPose2d::from_affine(affine_2d))
    }
}
