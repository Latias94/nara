//! Advisory checks for the authored scene. A game can also spawn its own camera or lighting.
#[cfg(any(feature = "authoring", test))]
use nara_core::Vec2;
use nara_core::{Color, EntityUuid, Vec3};
use nara_reflect::Schema as _;
#[cfg(feature = "authoring")]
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
#[cfg(feature = "authoring")]
use nara_editor_core::{EditorCommand, EntityPreset};
#[cfg(feature = "authoring")]
use nara_scene::authoring::SceneComponentError;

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

#[cfg(feature = "authoring")]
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
mod tests {
    use super::*;
    use nara_scene::spatial::Visibility;

    fn scene() -> SceneDocument {
        let mut scene = SceneDocument::new("4a66a71f-f13a-4d5b-8c0c-b561f7838399".parse().unwrap());
        scene.entities.push(SceneEntity::new(
            "90b87da8-b82a-4a5f-90d0-ab6ea3781234".parse().unwrap(),
            "Test",
        ));
        scene
    }

    #[test]
    fn enabled_model_import_requires_a_resolved_camera_node() {
        let mut scene = scene();
        scene.entities[0]
            .set(&ModelScene3dSource {
                model: nara_asset::AssetProductRef::primary(
                    "ac46193e-2e80-4a44-934a-000000000011".parse().unwrap(),
                ),
                enable_cameras: true,
                enable_shadows: false,
                material: None,
                animation_root: None,
                collider: "none".into(),
            })
            .unwrap();
        let missing = SceneIssue::MissingCamera3d;
        assert!(
            SceneReadinessReport::inspect(&scene, true)
                .issues
                .contains(&missing)
        );
        assert!(
            !SceneReadinessReport::inspect_with_model_camera(
                &scene,
                true,
                Some(scene.entities[0].id)
            )
            .issues
            .contains(&missing)
        );
    }

    #[test]
    fn only_visible_lights_with_valid_nonzero_radiance_count() {
        let mut scene = scene();
        let lit = |s: &SceneDocument| {
            !SceneReadinessReport::inspect(s, true)
                .issues
                .contains(&SceneIssue::MissingLighting)
        };
        scene.entities[0]
            .set(&DirectionalLight {
                color: Color::BLACK,
                ..Default::default()
            })
            .unwrap();
        scene.entities[0]
            .set(&AmbientLight {
                intensity: 0.,
                ..Default::default()
            })
            .unwrap();
        assert!(!lit(&scene));
        scene.entities[0].set(&PointLight::default()).unwrap();
        assert!(lit(&scene));
        scene.entities[0]
            .set(&PointLight {
                intensity: 0.,
                ..Default::default()
            })
            .unwrap();
        scene.entities[0]
            .set(&SpotLight {
                inner_angle: 1.5,
                outer_angle: 1.,
                ..Default::default()
            })
            .unwrap();
        assert!(!lit(&scene));
        scene.entities[0].set(&SpotLight::default()).unwrap();
        assert!(lit(&scene));
        scene.entities[0].set(&Visibility::Hidden).unwrap();
        assert!(!lit(&scene));
        let mut ambient = self::scene();
        ambient.entities[0].set(&AmbientLight::default()).unwrap();
        assert!(lit(&ambient));
    }

    #[test]
    fn static_ground_ignores_render_visibility_but_excludes_sensors_and_moving_bodies() {
        let mut scene = scene();
        let ground = |s: &SceneDocument| {
            !SceneReadinessReport::inspect(s, true)
                .issues
                .contains(&SceneIssue::MissingGround)
        };
        scene.entities[0]
            .set(&Collider3dSource {
                half_extents: Vec3::new(3., 0.1, 3.),
                ..Default::default()
            })
            .unwrap();
        scene.entities[0].set(&Visibility::Hidden).unwrap();
        assert!(ground(&scene));
        for body in [
            RigidBody3d::Dynamic,
            RigidBody3d::KinematicPosition,
            RigidBody3d::KinematicVelocity,
        ] {
            scene.entities[0].set(&body).unwrap();
            assert!(!ground(&scene));
        }
        scene.entities[0].set(&RigidBody3d::Static).unwrap();
        assert!(ground(&scene));
        scene.entities[0].set(&Sensor3d).unwrap();
        assert!(!ground(&scene));
    }

    #[test]
    fn blank_tilemap_needs_painted_cells_or_terrain_intent() {
        let mut scene = scene();
        let painted = |s: &SceneDocument| {
            !SceneReadinessReport::inspect(s, false)
                .issues
                .contains(&SceneIssue::MissingSprite)
        };
        let mut map = TilemapSource {
            tileset: "ac46193e-2e80-4a44-934a-000000000011".parse().unwrap(),
            tile_size: Vec2::ONE,
            width: 2,
            height: 1,
            origin_x: 0,
            origin_y: 0,
            layer: 0,
            cells: nara_reflect::PackedU16(vec![0, 0]),
        };
        scene.entities[0].set(&map).unwrap();
        assert!(!painted(&scene));
        map.cells.0[1] = 1;
        scene.entities[0].set(&map).unwrap();
        assert!(painted(&scene));
        map.cells.0[1] = 0;
        scene.entities[0].set(&map).unwrap();
        scene.entities[0]
            .set(&TilemapTerrainIntent {
                seed: 1,
                cells: nara_reflect::PackedU16(vec![1, 0]),
            })
            .unwrap();
        assert!(painted(&scene));
    }

    #[cfg(feature = "authoring")]
    #[test]
    fn fixes_converge_and_hidden_or_inactive_cameras_do_not_count() {
        for spatial in [false, true] {
            let mut scene =
                SceneDocument::new("4a66a71f-f13a-4d5b-8c0c-b561f7838399".parse().unwrap());
            let issues = SceneReadinessReport::inspect(&scene, spatial).issues;
            assert_eq!(issues.len(), if spatial { 3 } else { 2 });
            for (i, issue) in issues.iter().enumerate() {
                let id = format!("90b87da8-b82a-4a5f-90d0-ab6ea378{i:04x}")
                    .parse()
                    .unwrap();
                let EditorCommand::Create(row) = issue.quick_fix(id).unwrap() else {
                    panic!()
                };
                scene.entities.push(row);
                assert_eq!(
                    SceneReadinessReport::inspect(&scene, spatial).issues,
                    issues[i + 1..]
                );
            }
            let opposite = if spatial {
                SceneIssue::MissingCamera2d
            } else {
                SceneIssue::MissingCamera3d
            };
            assert!(
                SceneReadinessReport::inspect(&scene, !spatial)
                    .issues
                    .contains(&opposite)
            );
            if spatial {
                scene.entities[0].set(&Visibility::Hidden).unwrap();
            } else {
                scene.entities[0]
                    .set(&CameraSource {
                        enabled: false,
                        ..Default::default()
                    })
                    .unwrap();
            }
            assert_eq!(
                SceneReadinessReport::inspect(&scene, spatial).issues,
                [issues[0]]
            );
        }
    }
}
