use nara_core::{Quat, Vec3};
use nara_scene::spatial::Transform3d;

use super::{GridSnap, PanelPoint, ViewportCamera3D, dot, narrow_vec3};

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
        snap: Option<GridSnap>,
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
            let snapped = snap
                .snap_point_3d(narrow_vec3(point))?
                .as_dvec3()
                .to_array();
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

#[cfg(feature = "authoring")]
mod authoring;
#[cfg(feature = "authoring")]
pub use authoring::{AssetDropError3D, commit_asset_drop_3d};
#[cfg(all(feature = "authoring", any(unix, windows)))]
pub use authoring::{commit_project_asset_drop_3d, project_asset_drop_command_3d};
