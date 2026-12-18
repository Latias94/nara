use super::EditorCommand;
use nara_core::{EntityUuid, Vec2, Vec3};
use nara_scene::{
    authoring::{SceneComponentError, SceneEntity, SpriteSource},
    components::{Camera2dSource, Camera3dSource, Collider3dSource, DirectionalLight, PointLight},
    spatial::{Transform2d, Transform3d},
};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum EntityPreset {
    Empty2d,
    Sprite,
    PointLight2d,
    Camera2d,
    Empty3d,
    Cube,
    Sphere,
    DirectionalLight,
    PointLight,
    Camera3d,
}

impl EntityPreset {
    pub fn is_spatial(self) -> bool {
        !matches!(
            self,
            Self::Empty2d | Self::Sprite | Self::PointLight2d | Self::Camera2d
        )
    }
}

impl EditorCommand {
    /// Build the complete row before admission so creation is one history entry.
    pub fn create_preset(
        id: EntityUuid,
        name: &str,
        preset: EntityPreset,
        center: Vec2,
        focus: Vec3,
    ) -> Result<Self, SceneComponentError> {
        let mut row = SceneEntity::new(id, name);
        if preset.is_spatial() {
            row.set(&Transform3d::from_translation(focus))?;
        } else {
            row.set(&Transform2d::from_translation(center))?;
        }
        match preset {
            EntityPreset::Empty2d | EntityPreset::Empty3d => {}
            EntityPreset::Sprite => row.set(&SpriteSource {
                size: Vec2::splat(64.),
                ..Default::default()
            })?,
            EntityPreset::PointLight2d => row.set(&nara_render_data::PointLight2d::default())?,
            EntityPreset::Camera2d => row.set(&Camera2dSource::default())?,
            // Mesh3d and StandardMaterial require asset products. The shaded
            // viewport derives procedural preview meshes from collider shapes.
            EntityPreset::Cube | EntityPreset::Sphere => row.set(&Collider3dSource {
                shape: if preset == EntityPreset::Sphere {
                    "sphere"
                } else {
                    "cuboid"
                }
                .into(),
                ..Default::default()
            })?,
            EntityPreset::DirectionalLight => row.set(&DirectionalLight::default())?,
            EntityPreset::PointLight => row.set(&PointLight::default())?,
            EntityPreset::Camera3d => row.set(&Camera3dSource::default())?,
        }
        Ok(Self::Create(row))
    }
}
