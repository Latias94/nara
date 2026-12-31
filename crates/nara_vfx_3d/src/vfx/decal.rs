use nara_asset::{AssetSlot, image::ImageAsset};
use nara_core::{Color, Vec3, Vec4};
use nara_render_data_3d::{
    DecalAffectMask3d, DecalAngleFade3d, DecalDistanceFade3d, DecalFlipbook3d, DecalMode3d,
};
#[derive(Clone, Debug, Component)]
#[component(on_discard = crate::authored::release::<nara_scene::components::Decal3dSource,crate::authored::DecalPbrMarker>)]
pub struct DecalPbrMaterial3d {
    pub albedo_texture: Option<AssetSlot<ImageAsset>>,
    pub normal_texture: Option<AssetSlot<ImageAsset>>,
    /// Reconstruct positive Z for a two-channel normal map. BC5 implies this automatically.
    pub normal_rg: bool,
    pub orm_texture: Option<AssetSlot<ImageAsset>>,
    pub roughness: f32,
    pub metallic: f32,
    pub normal_strength: f32,
    pub emissive_strength: f32,
    pub affect_mask: DecalAffectMask3d,
}
impl Default for DecalPbrMaterial3d {
    fn default() -> Self {
        Self {
            albedo_texture: None,
            normal_texture: None,
            normal_rg: false,
            orm_texture: None,
            roughness: 1.,
            metallic: 0.,
            normal_strength: 1.,
            emissive_strength: 0.,
            affect_mask: Default::default(),
        }
    }
}

use nara_ecs::Component;
use nara_scene::spatial::Transform;

pub use nara_render_data_3d::DecalCoverage3d;

/// Projects a tint onto opaque and alpha-masked geometry inside a world-space box.
/// Add [`DecalMaterial3d`] to tint a texture projected onto the same geometry.
/// The entity's [`Transform`] orients and scales the box. Local XY defines the footprint,
/// and local Z defines the projection depth. Coverage fades near the ends of the projection
/// depth and on surfaces perpendicular to the footprint. Rotate the local XY plane to align it
/// with the receiver, and use a shallow Z extent to limit projection onto nearby geometry.
#[derive(Clone, Copy, Debug, Component)]
#[require(Transform)]
#[component(on_discard = crate::authored::release::<nara_scene::components::Decal3dSource,()>)]
pub struct Decal3d {
    /// Positive half extents of the projector in local units before applying the transform.
    pub half_extents: Vec3,
    /// Linear tint with straight alpha.
    pub color: Color,
    pub coverage: DecalCoverage3d,
    /// Larger values composite over smaller ones. Entity identity breaks ties.
    pub order: i32,
    pub mode: DecalMode3d,
    pub uv_rect: Vec4,
    pub flipbook: Option<DecalFlipbook3d>,
    pub angle_fade: Option<DecalAngleFade3d>,
    pub distance_fade: Option<DecalDistanceFade3d>,
}

impl Decal3d {
    /// Maximum decals rendered per 3D view. Among eligible projectors for that view, lower
    /// `order` values are kept first, using entity identity to break ties.
    /// The storage array uses 128 bytes per projector (256 KiB at capacity).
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
            mode: Default::default(),
            uv_rect: Vec4::new(0., 0., 1., 1.),
            flipbook: None,
            angle_fade: None,
            distance_fade: None,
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
