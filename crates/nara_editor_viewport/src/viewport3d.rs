//! Headless interaction math for a 3D editor viewport.
//!
//! Panel coordinates are logical pixels from the pane's top-left corner. World coordinates are
//! right-handed and Y-up. The camera looks down its local -Z axis and uses reverse-Z clip depth.

mod drop;
mod gizmo;
mod picking;
#[cfg(test)]
mod tests;
#[cfg(feature = "authoring")]
mod transform;

use std::f64::consts::{FRAC_PI_2, TAU};

use nara_core::{Aabb3d, Mat4, Ray3d, Vec2, Vec3};

pub use crate::viewport::{
    PanelPoint, PanelSize, Preview3dCameraStatus, Preview3dCapability, Preview3dLiveObservations,
    Preview3dMissingProduct, Preview3dParityReport, Preview3dProxyEntry, Preview3dSkippedEntry,
    Preview3dSupportLevel, Preview3dViewMode, preview_3d_capabilities, preview_3d_capability,
};
#[cfg(feature = "authoring")]
pub use crate::viewport_common::GizmoTransformError;
pub use crate::viewport_common::{AngleSnap, GizmoSnap, GridSnap, ScaleSnap};
#[cfg(feature = "authoring")]
pub use drop::{AssetDropError3D, commit_asset_drop_3d};
pub use drop::{PlacementPreview3D, PlacementSurface3D};
#[cfg(all(feature = "authoring", any(unix, windows)))]
pub use drop::{commit_project_asset_drop_3d, project_asset_drop_command_3d};
pub use gizmo::{Gizmo3d, GizmoDelta3d, GizmoDrag3d};
pub use nara_dev_protocol::gizmo::{
    GizmoGeometry3d, GizmoHandle3d, GizmoMode3d, GizmoShape3d, GizmoSpace,
};
pub use picking::{PickCandidate3D, PickHit3D, pick_box_3d, pick_ray_3d};
#[cfg(feature = "authoring")]
pub use transform::GizmoSelection3d;

/// A reverse-Z projection for a pane. Perspective has an infinite far plane.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum ViewportProjection3D {
    Perspective {
        fov_y_radians: f32,
        near: f32,
    },
    Orthographic {
        vertical_size: f32,
        near: f32,
        far: f32,
    },
}

impl Default for ViewportProjection3D {
    fn default() -> Self {
        Self::Perspective {
            fov_y_radians: std::f32::consts::FRAC_PI_3,
            near: 0.1,
        }
    }
}

impl ViewportProjection3D {
    fn valid(self) -> bool {
        match self {
            Self::Perspective {
                fov_y_radians,
                near,
            } => {
                fov_y_radians > 0.0
                    && fov_y_radians < std::f32::consts::PI
                    && near.is_finite()
                    && near > 0.0
            }
            Self::Orthographic {
                vertical_size,
                near,
                far,
            } => {
                vertical_size.is_finite()
                    && vertical_size > 0.0
                    && near >= 0.0
                    && far > near
                    && far.is_finite()
            }
        }
    }

    fn half_height(self, depth: f64) -> f64 {
        match self {
            Self::Perspective { fov_y_radians, .. } => {
                (f64::from(fov_y_radians) * 0.5).tan() * depth
            }
            Self::Orthographic { vertical_size, .. } => f64::from(vertical_size) * 0.5,
        }
    }
}

/// A Y-up editor camera with orbit and fly controls.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ViewportCamera3D {
    panel_size: PanelSize,
    position: [f64; 3],
    yaw: f64,
    pitch: f64,
    focus_distance: f64,
    projection: ViewportProjection3D,
}

impl ViewportCamera3D {
    const LOOK_RADIANS_PER_PIXEL: f64 = 0.005;
    const PITCH_LIMIT: f64 = FRAC_PI_2 - 0.001;
    const FRAME_MARGIN: f64 = 1.1;

    /// Looks from `position` towards `focus` with no roll. At a pole, screen right is world +X.
    #[must_use]
    pub fn new(
        panel_size: PanelSize,
        position: Vec3,
        focus: Vec3,
        projection: ViewportProjection3D,
    ) -> Option<Self> {
        let offset = focus.as_dvec3() - position.as_dvec3();
        let horizontal = offset.x.hypot(offset.z);
        let camera = Self {
            panel_size,
            position: position.as_dvec3().to_array(),
            yaw: if horizontal == 0.0 {
                0.0
            } else {
                offset.x.atan2(-offset.z)
            },
            pitch: offset.y.atan2(horizontal),
            focus_distance: offset.length(),
            projection,
        };
        camera.is_valid().then_some(camera)
    }

    #[must_use]
    pub const fn panel_size(self) -> PanelSize {
        self.panel_size
    }

    #[must_use]
    pub const fn projection(self) -> ViewportProjection3D {
        self.projection
    }

    #[must_use]
    pub fn position(self) -> Vec3 {
        narrow_vec3(self.position)
    }

    #[must_use]
    pub fn focus(self) -> Vec3 {
        narrow_vec3(self.focus_f64())
    }

    #[must_use]
    pub fn forward(self) -> Vec3 {
        narrow_vec3(self.basis()[2])
    }

    #[must_use]
    pub fn right(self) -> Vec3 {
        narrow_vec3(self.basis()[0])
    }

    #[must_use]
    pub fn up(self) -> Vec3 {
        narrow_vec3(self.basis()[1])
    }

    /// Changes the logical pane size, retaining the camera pose and vertical field of view.
    pub fn resize(&mut self, panel_size: PanelSize) -> Option<()> {
        self.apply(Self {
            panel_size,
            ..*self
        })
    }

    /// Tests the half-open pane bounds. Projection also supports captured off-pane drags.
    #[must_use]
    pub fn contains(self, point: PanelPoint) -> bool {
        point.0.cmpge(Vec2::ZERO).all() && point.0.cmplt(self.panel_size.as_vec2()).all()
    }

    /// Rotates around the focus point while preserving its distance from the camera.
    pub fn orbit(&mut self, delta_logical: Vec2) -> Option<()> {
        let mut next = self.with_look_delta(delta_logical)?;
        next.place_at_focus(self.focus_f64(), self.focus_distance);
        self.apply(next)
    }

    /// Moves the scene by a logical drag delta at the focus depth.
    pub fn pan(&mut self, delta_logical: Vec2) -> Option<()> {
        if !delta_logical.is_finite() {
            return None;
        }
        let units = self.units_per_pixel(self.focus_distance);
        let offset = [
            -f64::from(delta_logical.x) * units,
            f64::from(delta_logical.y) * units,
            0.0,
        ];
        self.apply(Self {
            position: offset_in_basis(self.position, self.basis(), offset),
            ..*self
        })
    }

    /// Multiplies magnification around the focus point. Perspective zoom dollies the camera.
    pub fn zoom(&mut self, factor: f32) -> Option<()> {
        if !factor.is_finite() || factor <= 0.0 {
            return None;
        }
        if factor == 1.0 {
            return Some(());
        }
        let mut next = *self;
        match self.projection {
            ViewportProjection3D::Perspective { near, .. } => {
                let distance =
                    (self.focus_distance / f64::from(factor)).max(f64::from(near) * 1.01);
                next.place_at_focus(self.focus_f64(), distance);
            }
            ViewportProjection3D::Orthographic {
                vertical_size,
                near,
                far,
            } => {
                next.projection = ViewportProjection3D::Orthographic {
                    vertical_size: (f64::from(vertical_size) / f64::from(factor)) as f32,
                    near,
                    far,
                };
            }
        }
        self.apply(next)
    }

    /// Turns the camera in place. Dragging right and down looks right and down, respectively.
    pub fn fly_look(&mut self, delta_logical: Vec2) -> Option<()> {
        self.apply(self.with_look_delta(delta_logical)?)
    }

    /// Moves at the supplied velocity in scene units per second. +X moves camera-right, +Y moves
    /// world-up, and -Z moves camera-forward.
    pub fn fly_move(&mut self, local_input: Vec3, dt: f32) -> Option<()> {
        if !local_input.is_finite() || !dt.is_finite() || dt < 0.0 {
            return None;
        }
        let [right, _, forward] = self.basis();
        let [x, y, z] = (local_input.as_dvec3() * f64::from(dt)).to_array();
        self.apply(Self {
            position: offset_in_basis(self.position, [right, [0.0, 1.0, 0.0], forward], [x, y, -z]),
            ..*self
        })
    }

    /// Updates projection parameters. Switching projection kinds preserves framing at the focus.
    /// When switching to orthographic, the vertical size is derived from the perspective lens.
    /// A perspective near plane that would clip the focus after switching rejects the change.
    pub fn set_projection(&mut self, projection: ViewportProjection3D) -> Option<()> {
        if !projection.valid() {
            return None;
        }
        let focus = self.focus_f64();
        let height = self.projection.half_height(self.focus_distance);
        let mut next = Self {
            projection,
            ..*self
        };
        match (self.projection, projection) {
            (
                ViewportProjection3D::Orthographic { .. },
                ViewportProjection3D::Perspective { near, .. },
            ) => {
                let distance = height / projection.half_height(1.0);
                if distance < f64::from(near) {
                    return None;
                }
                next.place_at_focus(focus, distance);
            }
            (
                ViewportProjection3D::Perspective { .. },
                ViewportProjection3D::Orthographic { near, far, .. },
            ) => {
                next.projection = ViewportProjection3D::Orthographic {
                    vertical_size: (2.0 * height) as f32,
                    near,
                    far,
                };
                if !next.contains_depth(self.focus_distance) {
                    next.place_at_focus(focus, f64::from(near).midpoint(f64::from(far)));
                }
            }
            _ => {}
        }
        self.apply(next)
    }

    /// Centers and fits the bounds, including in a portrait pane, while retaining the view
    /// orientation. Returns `None` if an orthographic depth range is too short for the bounds.
    pub fn frame_bounds(&mut self, bounds: Aabb3d) -> Option<()> {
        let center = bounds.min().as_dvec3().midpoint(bounds.max().as_dvec3());
        let basis = self.basis();
        let corners = bounds_corners(bounds).map(|corner| {
            let offset = (corner.as_dvec3() - center).to_array();
            basis.map(|axis| dot(offset, axis))
        });
        let aspect = self.aspect();
        let mut next = *self;
        let distance = match self.projection {
            ViewportProjection3D::Perspective { near, .. } => {
                let slope = self.projection.half_height(1.0);
                let near = f64::from(near);
                corners.into_iter().fold(2.0 * near, |distance, [x, y, z]| {
                    let height = (x.abs() / aspect).max(y.abs());
                    let required = (height * Self::FRAME_MARGIN / slope).max(near * 1.01) - z;
                    distance.max(required)
                })
            }
            ViewportProjection3D::Orthographic {
                vertical_size,
                near,
                far,
            } => {
                let half_height = corners.into_iter().fold(0.0_f64, |height, [x, y, _]| {
                    height.max((x.abs() / aspect).max(y.abs()))
                });
                let (first, last) = corners
                    .into_iter()
                    .fold((0.0_f64, 0.0_f64), |(first, last), [_, _, z]| {
                        (first.min(z), last.max(z))
                    });
                let closest = f64::from(near) - first;
                let farthest = f64::from(far) - last;
                if closest > farthest {
                    return None;
                }
                if half_height > 0.0 {
                    next.projection = ViewportProjection3D::Orthographic {
                        vertical_size: (2.0 * half_height * Self::FRAME_MARGIN) as f32,
                        near,
                        far,
                    };
                } else {
                    next.projection = ViewportProjection3D::Orthographic {
                        vertical_size,
                        near,
                        far,
                    };
                }
                if self.focus_distance > closest && self.focus_distance < farthest {
                    self.focus_distance
                } else {
                    closest.midpoint(farthest)
                }
            }
        };
        next.place_at_focus(center.to_array(), distance);
        self.apply(next)
    }

    /// Unprojects a logical pixel to a ray starting on the near plane.
    #[must_use]
    pub fn panel_to_ray(self, point: PanelPoint) -> Option<Ray3d> {
        let (origin, direction) = self.panel_ray_f64(point)?;
        Ray3d::new(narrow_vec3(origin), narrow_vec3(direction))
    }

    /// Pick from the exact near-plane origin. No narrow world point is reprojected.
    pub fn pick(self, point: PanelPoint, candidates: &[PickCandidate3D]) -> Option<PickHit3D> {
        if !self.contains(point) {
            return None;
        }
        let (origin, direction) = self.panel_ray_f64(point)?;
        let (near, far) = self.depth_range();
        picking::pick_wide(origin, direction, far.map(|far| far - near), candidates)
    }

    /// Returns a pane-local point and its positive-forward depth in world units. Points outside
    /// the near/far range are rejected. Points outside the pane may still project.
    #[must_use]
    pub fn world_to_panel(self, point: Vec3) -> Option<(PanelPoint, f32)> {
        let (panel, depth) = self.project_f64(point.as_dvec3().to_array())?;
        let panel = Vec2::from_array(panel.map(|value| value as f32));
        let depth = depth as f32;
        (panel.is_finite() && depth.is_finite()).then_some((PanelPoint(panel), depth))
    }

    /// The world length of a logical pixel in the plane facing the camera at `point`.
    #[must_use]
    pub fn world_units_per_pixel(self, point: Vec3) -> Option<f32> {
        let [_, _, depth] = self.world_to_view_f64(point.as_dvec3().to_array());
        let units = self.units_per_pixel(depth) as f32;
        (self.contains_depth(depth) && units.is_finite() && units > 0.0).then_some(units)
    }

    /// Transforms world coordinates into right-handed view coordinates, with forward along -Z.
    #[must_use]
    pub fn view_matrix(self) -> Option<Mat4> {
        narrow_matrix(self.view_columns())
    }

    /// The reverse-Z projection from right-handed view coordinates to clip coordinates.
    #[must_use]
    pub fn projection_matrix(self) -> Option<Mat4> {
        self.clip_matrix(
            Mat4::IDENTITY
                .to_cols_array_2d()
                .map(|column| column.map(f64::from)),
        )
    }

    /// Maps the near plane to depth one and the far plane to depth zero, matching Nara's
    /// `camera::rh::proj::directx` projection conventions.
    #[must_use]
    pub fn world_to_clip_matrix(self) -> Option<Mat4> {
        self.clip_matrix(self.view_columns())
    }

    fn clip_matrix(self, columns: [[f64; 4]; 4]) -> Option<Mat4> {
        let scale_y = self.projection.half_height(1.0).recip();
        let scale_x = scale_y / self.aspect();
        if [scale_x, scale_y].into_iter().any(|scale| {
            let scale = scale as f32;
            !scale.is_finite() || scale <= 0.0
        }) {
            return None;
        }
        let clip = match self.projection {
            ViewportProjection3D::Perspective { near, .. } => {
                columns.map(|[x, y, z, w]| [scale_x * x, scale_y * y, f64::from(near) * w, -z])
            }
            ViewportProjection3D::Orthographic { near, far, .. } => {
                let far = f64::from(far);
                let range = far - f64::from(near);
                columns.map(|[x, y, z, w]| [scale_x * x, scale_y * y, (z + far * w) / range, w])
            }
        };
        narrow_matrix(clip)
    }

    pub(super) fn panel_ray_f64(self, point: PanelPoint) -> Option<([f64; 3], [f64; 3])> {
        if !point.0.is_finite() {
            return None;
        }
        let [x, y] = (point.0.as_dvec2() - self.panel_size.as_vec2().as_dvec2() * 0.5).to_array();
        let (near, _) = self.depth_range();
        let units = self.units_per_pixel(near);
        let basis = self.basis();
        let offset = offset_in_basis([0.0; 3], basis, [x * units, -y * units, near]);
        let origin = std::array::from_fn(|axis| self.position[axis] + offset[axis]);
        let direction = match self.projection {
            ViewportProjection3D::Perspective { .. } => {
                let length = dot(offset, offset).sqrt();
                offset.map(|value| value / length)
            }
            ViewportProjection3D::Orthographic { .. } => basis[2],
        };
        Some((origin, direction))
    }

    pub(super) fn project_f64(self, point: [f64; 3]) -> Option<([f64; 2], f64)> {
        let view = self.world_to_view_f64(point);
        let depth = view[2];
        self.contains_depth(depth).then_some(())?;
        Some((self.project_view_f64(view)?, depth))
    }

    // Uses +Z for the unsigned view depth used by projection and clipping.
    fn world_to_view_f64(self, point: [f64; 3]) -> [f64; 3] {
        let offset = std::array::from_fn(|axis| point[axis] - self.position[axis]);
        self.basis().map(|axis| dot(offset, axis))
    }

    fn view_direction_at(self, point: Vec3) -> Option<[f64; 3]> {
        match self.projection {
            ViewportProjection3D::Perspective { .. } => {
                let offset =
                    std::array::from_fn(|axis| f64::from(point[axis]) - self.position[axis]);
                let length = dot(offset, offset).sqrt();
                (length.is_finite() && length > 0.0).then(|| offset.map(|value| value / length))
            }
            ViewportProjection3D::Orthographic { .. } => Some(self.basis()[2]),
        }
    }

    fn project_view_f64(self, [x, y, depth]: [f64; 3]) -> Option<[f64; 2]> {
        let units = self.units_per_pixel(depth);
        let [width, height] = self.panel_size.as_vec2().as_dvec2().to_array();
        let panel = [width * 0.5 + x / units, height * 0.5 - y / units];
        panel.into_iter().all(f64::is_finite).then_some(panel)
    }

    fn depth_range(self) -> (f64, Option<f64>) {
        match self.projection {
            ViewportProjection3D::Perspective { near, .. } => (f64::from(near), None),
            ViewportProjection3D::Orthographic { near, far, .. } => {
                (f64::from(near), Some(f64::from(far)))
            }
        }
    }

    fn contains_depth(self, depth: f64) -> bool {
        let (near, far) = self.depth_range();
        depth.is_finite() && depth >= near && far.is_none_or(|far| depth <= far)
    }

    fn units_per_pixel(self, depth: f64) -> f64 {
        2.0 * self.projection.half_height(depth) / f64::from(self.panel_size.as_vec2().y)
    }

    fn aspect(self) -> f64 {
        let size = self.panel_size.as_vec2().as_dvec2();
        size.x / size.y
    }

    fn basis(self) -> [[f64; 3]; 3] {
        let (sy, cy) = self.yaw.sin_cos();
        let (sp, cp) = if self.pitch.abs() == FRAC_PI_2 {
            (self.pitch.signum(), 0.0)
        } else {
            self.pitch.sin_cos()
        };
        [
            [cy, 0.0, sy],
            [-sy * sp, cp, cy * sp],
            [sy * cp, sp, -cy * cp],
        ]
    }

    fn focus_f64(self) -> [f64; 3] {
        offset_in_basis(self.position, self.basis(), [0.0, 0.0, self.focus_distance])
    }

    fn place_at_focus(&mut self, focus: [f64; 3], distance: f64) {
        self.position = offset_in_basis(focus, self.basis(), [0.0, 0.0, -distance]);
        self.focus_distance = distance;
    }

    fn view_columns(self) -> [[f64; 4]; 4] {
        let [right, up, forward] = self.basis();
        [
            [right[0], up[0], -forward[0], 0.0],
            [right[1], up[1], -forward[1], 0.0],
            [right[2], up[2], -forward[2], 0.0],
            [
                -dot(right, self.position),
                -dot(up, self.position),
                dot(forward, self.position),
                1.0,
            ],
        ]
    }

    fn with_look_delta(self, delta_logical: Vec2) -> Option<Self> {
        if !delta_logical.is_finite() {
            return None;
        }
        let delta = delta_logical.as_dvec2() * Self::LOOK_RADIANS_PER_PIXEL;
        let pitch = if delta.y == 0.0 {
            self.pitch
        } else {
            (self.pitch - delta.y).clamp(-Self::PITCH_LIMIT, Self::PITCH_LIMIT)
        };
        Some(Self {
            yaw: (self.yaw + delta.x) % TAU,
            pitch,
            ..self
        })
    }

    fn is_valid(self) -> bool {
        self.focus_distance.is_finite()
            && self.focus_distance > 0.0
            && self.projection.valid()
            && self.position().is_finite()
            && self.focus().is_finite()
            && self.view_matrix().is_some()
            && self.projection_matrix().is_some()
            && self.world_to_clip_matrix().is_some()
    }

    fn apply(&mut self, next: Self) -> Option<()> {
        if !next.is_valid() {
            return None;
        }
        *self = next;
        Some(())
    }
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum ViewportShadingMode {
    #[default]
    Lit,
    Unlit,
    Wireframe,
    Normals,
    AmbientOcclusion,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ViewportOverlayToggles {
    pub grid: bool,
    pub colliders: bool,
    pub skeletons: bool,
    pub navmesh: bool,
    pub light_frustums: bool,
    pub selection_outline: bool,
}

impl Default for ViewportOverlayToggles {
    fn default() -> Self {
        Self {
            grid: true,
            colliders: false,
            skeletons: false,
            navmesh: false,
            light_frustums: false,
            selection_outline: true,
        }
    }
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Viewport3DSettings {
    pub shading: ViewportShadingMode,
    pub overlays: ViewportOverlayToggles,
}

fn bounds_corners(bounds: Aabb3d) -> [Vec3; 8] {
    let min = bounds.min().to_array();
    let max = bounds.max().to_array();
    std::array::from_fn(|index| {
        Vec3::from_array(std::array::from_fn(|axis| {
            if (index & (1 << axis)) == 0 {
                min[axis]
            } else {
                max[axis]
            }
        }))
    })
}

// The edge endpoints bracket the depth plane. Pin the result's depth exactly to the plane.
fn intersect_view_depth(a: [f64; 3], b: [f64; 3], depth: f64) -> [f64; 3] {
    let (near, far) = if a[2] <= b[2] { (a, b) } else { (b, a) };
    let span = far[2] - near[2];
    let near_weight = (far[2] - depth) / span;
    let far_weight = (depth - near[2]) / span;
    [
        near[0] * near_weight + far[0] * far_weight,
        near[1] * near_weight + far[1] * far_weight,
        depth,
    ]
}

fn dot([ax, ay, az]: [f64; 3], [bx, by, bz]: [f64; 3]) -> f64 {
    ax * bx + ay * by + az * bz
}

fn offset_in_basis(
    origin: [f64; 3],
    [right, up, forward]: [[f64; 3]; 3],
    [x, y, z]: [f64; 3],
) -> [f64; 3] {
    std::array::from_fn(|axis| origin[axis] + (right[axis] * x + up[axis] * y + forward[axis] * z))
}

fn narrow_vec3(wide: [f64; 3]) -> Vec3 {
    Vec3::from_array(wide.map(|value| value as f32))
}

fn narrow_matrix(columns: [[f64; 4]; 4]) -> Option<Mat4> {
    let matrix = Mat4::from_cols_array_2d(&columns.map(|column| column.map(|value| value as f32)));
    matrix.is_finite().then_some(matrix)
}
