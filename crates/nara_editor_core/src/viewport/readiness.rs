//! Advisory checks for the authored scene. A game can also spawn its own camera or lighting.
use nara_core::{Color, EntityUuid, Vec2, Vec3};
use nara_reflect::Schema as _;
use nara_scene::authoring::SceneComponentError;
use nara_scene::spatial::Transform;
use nara_scene::{
    authoring::{SceneDocument, SceneEntity, SpriteSource},
    components::{
        AmbientLight, CameraKind, CameraSource, Collider3dSource, DirectionalLight,
        ModelScene3dSource, PointLight, RigidBody3d, Sensor3d, SpotLight, TilemapSource,
        TilemapTerrainIntent,
    },
};

use super::preview_3d::entities_with_visibility;
use crate::{EditorCommand, EntityPreset};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SceneIssue {
    MissingCamera2d,
    MissingSprite,
    MissingCamera3d,
    MissingLighting,
    MissingGround,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct SceneReadinessReport {
    pub issues: Vec<SceneIssue>,
}

impl SceneReadinessReport {
    pub fn inspect(document: &SceneDocument, spatial: bool) -> Self {
        Self::inspect_with_model_camera(document, spatial, None)
    }

    /// A model's camera import flag alone says nothing about the loaded nodes.
    pub fn inspect_with_model_camera(
        document: &SceneDocument,
        spatial: bool,
        resolved_model: Option<EntityUuid>,
    ) -> Self {
        let mut camera = false;
        let mut light = false;
        let mut content = false;
        for (row, visible) in entities_with_visibility(document) {
            if spatial && !content {
                content = static_floor(row);
            }
            if !visible {
                continue;
            }
            if spatial {
                camera |= row
                    .typed::<CameraSource>()
                    .ok()
                    .flatten()
                    .is_some_and(|c| c.enabled && c.pipeline == CameraKind::Pbr3d)
                    || (resolved_model == Some(row.id)
                        && row
                            .typed::<ModelScene3dSource>()
                            .ok()
                            .flatten()
                            .is_some_and(|m| m.enable_cameras));
                light |= emits_light(row);
            } else {
                camera |= row
                    .typed::<CameraSource>()
                    .ok()
                    .flatten()
                    .is_some_and(|c| c.enabled && c.pipeline == CameraKind::Flat2d);
                content |= row
                    .components
                    .keys()
                    .any(|key| key.as_str() == SpriteSource::COMPONENT_ID)
                    || painted_map(row);
            }
            if camera && content && (!spatial || light) {
                break;
            }
        }
        let mut issues = Vec::new();
        if !camera {
            issues.push(if spatial {
                SceneIssue::MissingCamera3d
            } else {
                SceneIssue::MissingCamera2d
            });
        }
        if spatial && !light {
            issues.push(SceneIssue::MissingLighting);
        }
        if !content {
            issues.push(if spatial {
                SceneIssue::MissingGround
            } else {
                SceneIssue::MissingSprite
            });
        }
        Self { issues }
    }
}

fn painted_map(row: &SceneEntity) -> bool {
    let Ok(Some(map)) = row.typed::<TilemapSource>() else {
        return false;
    };
    map.validate().is_ok()
        && (map.cells.0.iter().any(|&id| id != 0)
            || row
                .typed::<TilemapTerrainIntent>()
                .ok()
                .flatten()
                .is_some_and(|plane| {
                    plane.validate_for(&map).is_ok() && plane.cells.0.iter().any(|&id| id != 0)
                }))
}

fn static_floor(row: &SceneEntity) -> bool {
    let Ok(Some(collider)) = row.typed::<Collider3dSource>() else {
        return false;
    };
    !row.components
        .keys()
        .any(|key| key.as_str() == Sensor3d::COMPONENT_ID)
        && matches!(
            row.typed::<RigidBody3d>(),
            Ok(None | Some(RigidBody3d::Static))
        )
        && collider.validate().is_ok()
        && (matches!(
            collider.shape.as_str(),
            "heightfield" | "trimesh" | "mesh_trimesh"
        ) || (collider.shape == "cuboid"
            && collider.half_extents.y < collider.half_extents.x.min(collider.half_extents.z)))
}

fn radiates(color: Color, intensity: f32) -> bool {
    let rgb = Vec3::new(color.r, color.g, color.b).max(Vec3::ZERO) * intensity;
    intensity.is_finite() && intensity > 0. && rgb.is_finite() && rgb.max_element() > 0.
}

fn emits_light(row: &SceneEntity) -> bool {
    row.typed::<DirectionalLight>()
        .ok()
        .flatten()
        .is_some_and(|l| radiates(l.color, l.intensity))
        || row
            .typed::<AmbientLight>()
            .ok()
            .flatten()
            .is_some_and(|l| radiates(l.color, l.intensity))
        || row
            .typed::<PointLight>()
            .ok()
            .flatten()
            .is_some_and(|l| l.range.is_finite() && l.range > 0. && radiates(l.color, l.intensity))
        || row.typed::<SpotLight>().ok().flatten().is_some_and(|l| {
            l.range.is_finite()
                && l.range > 0.
                && (0.0..=l.outer_angle).contains(&l.inner_angle)
                && (0.0..=std::f32::consts::FRAC_PI_2).contains(&l.outer_angle)
                && radiates(l.color, l.intensity)
        })
}

impl SceneIssue {
    /// Construct a single undoable edit. The floor is a collision surface with its top at y = 0.
    pub fn quick_fix(self, id: EntityUuid) -> Result<EditorCommand, SceneComponentError> {
        let mut row = SceneEntity::new(id, "Ground Floor");
        match self {
            Self::MissingCamera2d => {
                return EditorCommand::create_preset(
                    id,
                    "Camera",
                    EntityPreset::FlatCamera,
                    Vec2::ZERO,
                    Vec3::ZERO,
                );
            }
            Self::MissingSprite => {
                return EditorCommand::create_preset(
                    id,
                    "Sprite",
                    EntityPreset::Sprite,
                    Vec2::ZERO,
                    Vec3::ZERO,
                );
            }
            Self::MissingCamera3d => {
                row.name = "Camera".into();
                row.set(
                    &Transform::from_translation(Vec3::new(0., 4., 8.))
                        .looking_at(Vec3::ZERO, Vec3::Y),
                )?;
                row.set(&CameraSource::pbr_3d())?;
            }
            Self::MissingLighting => {
                row.name = "Sun Light".into();
                row.set(
                    &Transform::from_translation(Vec3::new(4., 8., 3.))
                        .looking_at(Vec3::ZERO, Vec3::Y),
                )?;
                row.set(&DirectionalLight::default())?;
            }
            Self::MissingGround => {
                row.set(&Transform::from_translation(Vec3::new(0., -0.1, 0.)))?;
                row.set(&Collider3dSource {
                    half_extents: Vec3::new(6., 0.1, 6.),
                    ..Default::default()
                })?;
            }
        }
        Ok(EditorCommand::Create(row))
    }
}

#[cfg(test)]
#[path = "../../tests/unit/viewport/readiness.rs"]
mod tests;
