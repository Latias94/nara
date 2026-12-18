use nara_asset::{AssetSlot, image::ImageAsset};
use nara_core::{Color, Vec3};
use nara_ecs::Component;
use nara_scene::spatial::Transform3d;

/// The shape and edge softness of a decal on its local XY plane.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum DecalCoverage3d {
    /// A rectangular footprint that fills the projector box.
    Box {
        /// Fraction of each half extent over which opacity falls to zero, clamped to `0..=1`.
        feather: f32,
    },
    /// An ellipse inscribed in the projector box.
    Ellipse {
        /// Fraction of the ellipse radius over which opacity falls to zero, clamped to `0..=1`.
        feather: f32,
    },
}

impl Default for DecalCoverage3d {
    fn default() -> Self {
        Self::Ellipse { feather: 0.2 }
    }
}

/// Projects a tint onto opaque and alpha-masked geometry inside a world-space box.
/// Add [`DecalMaterial3d`] to tint a texture projected onto the same geometry.
/// The entity's [`Transform3d`] orients and scales the box. Local XY defines the footprint,
/// and local Z defines the projection depth. Coverage fades near the ends of the projection
/// depth and on surfaces perpendicular to the footprint. Rotate the local XY plane to align it
/// with the receiver, and use a shallow Z extent to limit projection onto nearby geometry.
#[derive(Clone, Copy, Debug, Component)]
#[require(Transform3d)]
pub struct Decal3d {
    /// Positive half extents of the projector in local units before applying the transform.
    pub half_extents: Vec3,
    /// Linear tint with straight alpha.
    pub color: Color,
    pub coverage: DecalCoverage3d,
    /// Larger values composite over smaller ones. Entity identity breaks ties.
    pub order: i32,
}

impl Decal3d {
    /// Maximum decals rendered per 3D view. Among eligible projectors for that view, lower
    /// `order` values are kept first, using entity identity to break ties.
    /// The storage array uses 96 bytes per projector (192 KiB at capacity).
    pub const MAX_PER_FRAME: usize = 2_048;

    /// Creates a projector with positive local half extents, including depth along Z.
    #[must_use]
    pub fn new(half_extents: Vec3) -> Self {
        Self {
            half_extents,
            ..Self::default()
        }
    }

    #[must_use]
    pub const fn with_color(mut self, color: Color) -> Self {
        self.color = color;
        self
    }

    #[must_use]
    pub const fn with_coverage(mut self, coverage: DecalCoverage3d) -> Self {
        self.coverage = coverage;
        self
    }

    #[must_use]
    pub const fn with_sort_order(mut self, order: i32) -> Self {
        self.order = order;
        self
    }
}

impl Default for Decal3d {
    fn default() -> Self {
        Self {
            half_extents: Vec3::new(0.5, 0.5, 0.1),
            color: Color::WHITE,
            coverage: DecalCoverage3d::default(),
            order: 0,
        }
    }
}

/// Optional texture on a [`Decal3d`] entity. The decal's color tints the texels.
#[derive(Clone, Debug, Default, Component)]
pub struct DecalMaterial3d {
    /// A resident image sampled across the projector's local XY plane. U increases with X and
    /// V increases toward local -Y. An absent or unavailable image uses a white texel.
    pub texture: Option<AssetSlot<ImageAsset>>,
}

impl DecalMaterial3d {
    #[must_use]
    pub fn from_image(image: impl Into<AssetSlot<ImageAsset>>) -> Self {
        Self {
            texture: Some(image.into()),
        }
    }
}
