use nara_asset::{AssetProductRef, Handle, image::ImageAsset};
use nara_core::{Affine2, EntityUuid, Vec2};
use nara_ecs::{Component, Entity};
use nara_reflect::{Schema, SchemaValue};
use nara_scene::spatial::Transform2d;

/// An authored scene-local UUID or a live entity binding supplied by game code.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, SchemaValue)]
pub struct SkeletonEntity2d {
    pub scene: Option<EntityUuid>,
    /// Runtime bindings are omitted from scene serialization.
    #[schema(skip)]
    pub live: Option<Entity>,
}

impl From<EntityUuid> for SkeletonEntity2d {
    fn from(scene: EntityUuid) -> Self {
        Self {
            scene: Some(scene),
            live: None,
        }
    }
}

impl From<Entity> for SkeletonEntity2d {
    fn from(live: Entity) -> Self {
        Self {
            scene: None,
            live: Some(live),
        }
    }
}

/// Ordered joints of a 2D rig. Vertex joint indices address this list.
#[derive(Debug, Default, Clone, PartialEq, Component, Schema)]
#[schema(
    id = "nara.Skeleton2d",
    version = 1,
    group = "Rendering",
    default,
    authoring_initial
)]
#[require(Transform2d)]
pub struct Skeleton2d {
    #[schema(default)]
    pub joints: Vec<SkeletonEntity2d>,
}

/// A joint's inverse bind transform from mesh-local bind space to joint space.
/// Animate the joint's ordinary [`Transform2d`] to pose the rig.
#[derive(Debug, Clone, Copy, PartialEq, Component, Schema)]
#[schema(
    id = "nara.Bone2d",
    version = 1,
    group = "Rendering",
    default,
    authoring_initial
)]
#[require(Transform2d)]
pub struct Bone2d {
    #[schema(default = Vec2::X)]
    pub inverse_bind_x: Vec2,
    #[schema(default = Vec2::Y)]
    pub inverse_bind_y: Vec2,
    #[schema(default)]
    pub inverse_bind_translation: Vec2,
}

impl Bone2d {
    pub fn new(inverse_bind: Affine2) -> Self {
        Self {
            inverse_bind_x: inverse_bind.matrix2.x_axis,
            inverse_bind_y: inverse_bind.matrix2.y_axis,
            inverse_bind_translation: inverse_bind.translation,
        }
    }

    pub fn inverse_bind(self) -> Affine2 {
        Affine2::from_cols(
            self.inverse_bind_x,
            self.inverse_bind_y,
            self.inverse_bind_translation,
        )
    }
}

impl Default for Bone2d {
    fn default() -> Self {
        Self::new(Affine2::IDENTITY)
    }
}

/// Binds a weighted mesh to a rig. With no reference the rig is on the mesh entity.
#[derive(Debug, Clone, Copy, PartialEq, Component, Schema)]
#[schema(
    id = "nara.MeshSkin2d",
    version = 1,
    group = "Rendering",
    default,
    authoring_initial
)]
#[require(Transform2d)]
pub struct MeshSkin2d {
    pub skeleton: Option<SkeletonEntity2d>,
    /// Durable scene reference used when there is no explicit normal map handle.
    pub normal_map_source: Option<AssetProductRef>,
    #[schema(skip)]
    pub normal_map: Option<Handle<ImageAsset>>,
    #[schema(default = 1.0)]
    pub normal_scale: f32,
}

impl Default for MeshSkin2d {
    fn default() -> Self {
        Self {
            skeleton: None,
            normal_map_source: None,
            normal_map: None,
            normal_scale: 1.0,
        }
    }
}

/// Four influences of a mesh vertex. Lanes with zero weight may use any joint index.
#[derive(Debug, Clone, Copy, PartialEq)]
#[cfg_attr(
    feature = "authoring",
    derive(serde::Deserialize),
    serde(deny_unknown_fields)
)]
pub struct SkinWeight2d {
    pub joints: [u16; 4],
    pub weights: [f32; 4],
}

impl SkinWeight2d {
    pub const fn rigid(joint: u16) -> Self {
        Self {
            joints: [joint, 0, 0, 0],
            weights: [1.0, 0.0, 0.0, 0.0],
        }
    }
}
