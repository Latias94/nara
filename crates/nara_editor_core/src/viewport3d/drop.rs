use nara_asset::AssetProductRef;
use nara_core::{EntityUuid, Quat, Vec3, vfs::AssetPath};
use nara_reflect::Schema;
use nara_scene::{
    authoring::{
        PrefabInstance, SceneAsset, SceneComponent, SceneComponentError, SceneDocument,
        SceneEntity, prefab::expand_prefabs_for_editor,
    },
    components::ModelScene3dSource,
    spatial::Transform3d,
};
use thiserror::Error;

use super::{GridSnap3D, PanelPoint, ViewportCamera3D, dot, narrow_vec3};
use crate::{EditorCommand, EditorError, EditorSession};

#[cfg(test)]
mod tests;

const MIN_GROUND_SINE: f64 = 0.02;

/// A hit on a surface under the drop cursor, in world coordinates.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PlacementSurface3D {
    pub point: Vec3,
    pub normal: Vec3,
}

/// The pose displayed while dragging an asset over the viewport.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PlacementPreview3D {
    transform: Transform3d,
    normal: Vec3,
}

impl PlacementPreview3D {
    /// Uses the surface hit when supplied. Otherwise, intersects the cursor ray with world Y = 0.
    /// Rejects ground rays almost parallel to the plane. A snapped point is projected back onto
    /// the supporting plane. Surface placement tilts the asset's up axis to the hit normal.
    #[must_use]
    pub fn project(
        camera: ViewportCamera3D,
        cursor: PanelPoint,
        surface: Option<PlacementSurface3D>,
        snap: Option<GridSnap3D>,
    ) -> Option<Self> {
        if !camera.contains(cursor) {
            return None;
        }
        let (point, normal) = match surface {
            Some(surface) => (
                surface.point.as_dvec3().to_array(),
                surface.normal.as_dvec3().try_normalize()?.to_array(),
            ),
            None => {
                let (origin, direction) = camera.panel_ray_f64(cursor)?;
                if direction[1].abs() < MIN_GROUND_SINE {
                    return None;
                }
                let distance = -origin[1] / direction[1];
                if distance < 0.0 {
                    return None;
                }
                (
                    [
                        origin[0] + direction[0] * distance,
                        0.0,
                        origin[2] + direction[2] * distance,
                    ],
                    [0.0, 1.0, 0.0],
                )
            }
        };
        // A hit supplied by the scene must also be visible in this camera's depth range.
        camera.project_f64(point)?;
        let position = if let Some(snap) = snap {
            let snapped = snap.snap_point(narrow_vec3(point))?.as_dvec3().to_array();
            let shift = std::array::from_fn(|axis| snapped[axis] - point[axis]);
            let distance = dot(shift, normal);
            std::array::from_fn(|axis| snapped[axis] - normal[axis] * distance)
        } else {
            point
        };
        let translation = narrow_vec3(position);
        if !translation.is_finite() {
            return None;
        }
        Some(Self {
            transform: Transform3d {
                translation,
                rotation: surface_rotation(normal),
                ..Transform3d::IDENTITY
            },
            normal: narrow_vec3(normal),
        })
    }

    #[must_use]
    pub const fn transform(self) -> Transform3d {
        self.transform
    }

    #[must_use]
    pub const fn position(self) -> Vec3 {
        self.transform.translation
    }

    #[must_use]
    pub const fn normal(self) -> Vec3 {
        self.normal
    }
}

fn surface_rotation([x, y, z]: [f64; 3]) -> Quat {
    let horizontal = x.hypot(z);
    if horizontal == 0.0 {
        return if y < 0.0 {
            Quat::from_xyzw(1.0, 0.0, 0.0, 0.0)
        } else {
            Quat::IDENTITY
        };
    }
    let (sin, cos) = (0.5 * horizontal.atan2(y)).sin_cos();
    Quat::from_xyzw(
        (z / horizontal * sin) as f32,
        0.0,
        (-x / horizontal * sin) as f32,
        cos as f32,
    )
}

#[derive(Debug, Error)]
pub enum AssetDropError3D {
    #[error("asset '{0}' is not a supported 3D model or prefab source")]
    UnsupportedAsset(AssetPath),
    #[error(transparent)]
    Component(#[from] SceneComponentError),
    #[error(transparent)]
    Edit(#[from] EditorError),
}

/// Spawns a model source or prefab root and declares its asset alias as one Undoable edit.
/// The caller supplies a fresh entity ID. Prefab documents and their dependencies must already
/// be loaded in the session's prefab library.
pub fn commit_asset_drop_3d(
    session: &mut EditorSession,
    entity: EntityUuid,
    asset: SceneAsset,
    preview: PlacementPreview3D,
) -> Result<EntityUuid, AssetDropError3D> {
    if session.gesture_active() {
        return Err(EditorError::GestureActive.into());
    }
    let filename = asset.hint.as_str().rsplit('/').next().unwrap_or_default();
    let lowercase = filename.to_ascii_lowercase();
    let prefab = lowercase.ends_with(".prefab.ron");
    let stem = if prefab {
        &filename[..filename.len() - ".prefab.ron".len()]
    } else {
        match filename.rsplit_once('.') {
            Some((stem, extension))
                if matches!(
                    extension.to_ascii_lowercase().as_str(),
                    "glb" | "gltf" | "obj" | "ply" | "stl"
                ) =>
            {
                stem
            }
            _ => return Err(AssetDropError3D::UnsupportedAsset(asset.hint)),
        }
    };
    let name = if stem.trim().is_empty() {
        if prefab { "Prefab" } else { "Model" }
    } else {
        stem
    };
    let mut instance = SceneEntity::new(entity, name);
    let transform_edit = if prefab {
        instance.prefab = Some(PrefabInstance::new(asset.id));
        let original = inherited_transform(session, &instance)?.unwrap_or_default();
        let placement = preview.transform();
        let transform = Transform3d {
            translation: placement.translation,
            rotation: if placement.rotation == Quat::IDENTITY {
                original.rotation
            } else {
                (placement.rotation * original.orientation()).normalize()
            },
            ..original
        };
        let schema = Transform3d::type_schema().map_err(EditorError::from)?;
        Some(EditorCommand::SetComponent {
            entities: vec![entity],
            component: schema.id().clone(),
            value: SceneComponent::known(
                schema.version(),
                transform.encode_component().map_err(EditorError::from)?,
            ),
        })
    } else {
        instance.set(&preview.transform())?;
        instance.set(&ModelScene3dSource {
            model: AssetProductRef::primary(asset.id),
            material: None,
            enable_cameras: false,
            enable_shadows: false,
            animation_root: None,
            collider: "none".to_owned(),
        })?;
        None
    };
    let mut commands = vec![
        EditorCommand::DeclareAsset(asset),
        EditorCommand::Create(instance),
    ];
    commands.extend(transform_edit);
    session.apply(EditorCommand::Batch(commands))?;
    Ok(entity)
}

fn inherited_transform(
    session: &EditorSession,
    instance: &SceneEntity,
) -> Result<Option<Transform3d>, AssetDropError3D> {
    let mut probe = SceneDocument::new(session.document().scene().id);
    probe.entities.push(instance.clone());
    let expanded = expand_prefabs_for_editor(&probe, session.registry().catalog(), |id| {
        session
            .prefab_sources()
            .get(&id)
            .cloned()
            .ok_or(EditorError::MissingPrefab(id))
    })
    .map_err(EditorError::from)?;
    let entities = &expanded.document.entities;
    let root = entities
        .binary_search_by_key(&instance.id, |row| row.id)
        .map_err(|_| EditorError::MissingEntity(instance.id))?;
    Ok(entities[root].typed()?)
}
