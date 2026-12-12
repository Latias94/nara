//! GPU-free 3D gizmo geometry shared by interaction and overlay rendering.

use nara_core::{Quat, Vec3};

/// A basis axis in the gizmo's coordinate space.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GizmoAxis3d {
    X,
    Y,
    Z,
}

impl GizmoAxis3d {
    pub const ALL: [Self; 3] = [Self::X, Self::Y, Self::Z];

    #[must_use]
    pub const fn unit_vector(self) -> Vec3 {
        match self {
            Self::X => Vec3::X,
            Self::Y => Vec3::Y,
            Self::Z => Vec3::Z,
        }
    }
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum GizmoSpace {
    #[default]
    World,
    Local,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum GizmoMode3d {
    #[default]
    Translate,
    Rotate,
    Scale,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GizmoHandle3d {
    TranslateX,
    TranslateY,
    TranslateZ,
    TranslateXY,
    TranslateXZ,
    TranslateYZ,
    TranslateView,
    RotateX,
    RotateY,
    RotateZ,
    RotateView,
    ScaleX,
    ScaleY,
    ScaleZ,
    ScaleUniform,
}

impl GizmoHandle3d {
    #[must_use]
    pub const fn mode(self) -> GizmoMode3d {
        match self {
            Self::TranslateX
            | Self::TranslateY
            | Self::TranslateZ
            | Self::TranslateXY
            | Self::TranslateXZ
            | Self::TranslateYZ
            | Self::TranslateView => GizmoMode3d::Translate,
            Self::RotateX | Self::RotateY | Self::RotateZ | Self::RotateView => GizmoMode3d::Rotate,
            Self::ScaleX | Self::ScaleY | Self::ScaleZ | Self::ScaleUniform => GizmoMode3d::Scale,
        }
    }

    /// Whether the handle occupies the center of the gizmo.
    #[must_use]
    pub const fn is_center(self) -> bool {
        matches!(self, Self::TranslateView | Self::ScaleUniform)
    }
}

/// World-space handle geometry sized in logical pixels at the pivot. The same shapes drive hits.
#[derive(Debug, Clone, PartialEq)]
pub struct GizmoGeometry3d {
    pub world_radius: f32,
    pub handles: Vec<GizmoHandleGeometry3d>,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct GizmoHandleGeometry3d {
    pub handle: GizmoHandle3d,
    pub state: GizmoHandleState3d,
    pub shape: GizmoShape3d,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum GizmoHandleState3d {
    #[default]
    Idle,
    Hovered,
    Active,
}

/// World-space shape shared by hit testing and overlay rendering.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum GizmoShape3d {
    Arrow {
        origin: Vec3,
        direction: Vec3,
        length: f32,
        head_length: f32,
        head_radius: f32,
    },
    Quad {
        corners: [Vec3; 4],
    },
    Ring {
        center: Vec3,
        normal: Vec3,
        radius: f32,
    },
    Cube {
        center: Vec3,
        half_extent: f32,
        rotation: Quat,
        /// Axis shaft from the pivot to the cube center. The uniform handle has no shaft.
        shaft_origin: Option<Vec3>,
    },
}
