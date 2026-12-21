use glam::{Mat3, Mat4, UVec2, Vec2, Vec3};

use crate::Ray3d;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct Extent2d {
    pub width: u32,
    pub height: u32,
}

impl Extent2d {
    #[must_use]
    pub const fn new(width: u32, height: u32) -> Option<Self> {
        if width == 0 || height == 0 {
            None
        } else {
            Some(Self { width, height })
        }
    }

    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.width == 0 || self.height == 0
    }

    #[must_use]
    pub fn as_vec2(self) -> Vec2 {
        self.as_uvec2().as_vec2()
    }

    #[must_use]
    pub const fn as_uvec2(self) -> UVec2 {
        UVec2::new(self.width, self.height)
    }

    /// Returns width divided by height for a nonempty extent.
    #[must_use]
    pub fn aspect_ratio(self) -> Option<f32> {
        (!self.is_empty()).then(|| self.width as f32 / self.height as f32)
    }
}

#[cfg(test)]
mod extent_tests {
    use super::*;

    #[test]
    fn extents_convert_dimensions_and_handle_empty_aspect_ratios() {
        let extent = Extent2d::new(1920, 1080).unwrap();
        assert_eq!(extent.as_uvec2(), UVec2::new(1920, 1080));
        assert_eq!(extent.as_vec2(), Vec2::new(1920.0, 1080.0));
        assert_eq!(extent.aspect_ratio(), Some(16.0 / 9.0));
        assert!(std::collections::HashSet::from([extent]).contains(&extent));
        assert!(Extent2d::default().is_empty());
        assert_eq!(
            Extent2d {
                width: 1920,
                height: 0
            }
            .aspect_ratio(),
            None
        );
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct ViewportRect {
    pub physical_x: u32,
    pub physical_y: u32,
    pub physical_width: u32,
    pub physical_height: u32,
}

impl ViewportRect {
    #[must_use]
    pub const fn new(
        physical_x: u32,
        physical_y: u32,
        physical_width: u32,
        physical_height: u32,
    ) -> Option<Self> {
        if physical_width == 0 || physical_height == 0 {
            None
        } else {
            Some(Self {
                physical_x,
                physical_y,
                physical_width,
                physical_height,
            })
        }
    }

    #[must_use]
    pub const fn from_extent(extent: Extent2d) -> Option<Self> {
        Self::new(0, 0, extent.width, extent.height)
    }

    #[must_use]
    pub const fn extent(&self) -> Extent2d {
        Extent2d {
            width: self.physical_width,
            height: self.physical_height,
        }
    }
}

pub fn orthographic_half_extents(viewport_height: f32, viewport: ViewportRect) -> Option<Vec2> {
    if !viewport_height.is_finite() || viewport_height <= 0.0 || viewport.extent().is_empty() {
        return None;
    }
    let half_height = f64::from(viewport_height) * 0.5;
    let half_width =
        half_height * f64::from(viewport.physical_width) / f64::from(viewport.physical_height);
    let extents = Vec2::new(half_width as f32, half_height as f32);
    (extents.is_finite() && extents.min_element() > 0.0).then_some(extents)
}

/// Invertible projective mapping using WGPU's reverse-Z depth range from one to zero.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ViewMapping3d {
    world_to_clip: Mat4,
    clip_to_world: Mat4,
    world_to_view_normal: Option<Mat3>,
    camera_world_position: Option<Vec3>,
    relative_world_to_clip: Option<Mat4>,
    relative_clip_to_world: Option<Mat4>,
    view_to_clip: Option<Mat4>,
}

impl ViewMapping3d {
    /// Constructs a 3D mapping from a combined `world_to_clip` matrix.
    ///
    /// Callers changing projection parameters while moving the camera should prefer
    /// [`Self::from_camera`] or attach the projection matrix via [`Self::with_projection`]
    /// (or bump `CameraCut3d`) so temporal effects reset history cleanly.
    #[must_use]
    pub fn new(world_to_clip: Mat4) -> Option<Self> {
        let determinant = world_to_clip.determinant();
        if !world_to_clip.is_finite() || !determinant.is_finite() || determinant == 0.0 {
            return None;
        }
        let clip_to_world = world_to_clip.inverse();
        clip_to_world.is_finite().then_some(Self {
            world_to_clip,
            clip_to_world,
            world_to_view_normal: None,
            camera_world_position: None,
            relative_world_to_clip: None,
            relative_clip_to_world: None,
            view_to_clip: None,
        })
    }

    /// Attaches the explicit pure view-to-clip projection matrix to a manually constructed
    /// mapping so temporal reprojection detects FOV/projection changes across moving frames.
    #[must_use]
    pub fn with_projection(mut self, projection: Mat4) -> Option<Self> {
        if !projection.is_finite() {
            return None;
        }
        self.view_to_clip = Some(projection);
        Some(self)
    }

    /// Combines the camera's world transform and projection, retaining its normal transform,
    /// pure projection, and origin-free camera-relative clip matrix.
    #[must_use]
    pub fn from_camera(world_from_camera: Mat4, projection: Mat4) -> Option<Self> {
        let linear = Mat3::from_mat4(world_from_camera);
        let determinant = linear.determinant();
        if !world_from_camera.is_finite()
            || !projection.is_finite()
            || !determinant.is_finite()
            || determinant == 0.0
        {
            return None;
        }
        let linear_inv = Mat4::from_mat3(linear.inverse());
        let relative_world_to_clip = projection * linear_inv;
        let rel_det = relative_world_to_clip.determinant();
        if !relative_world_to_clip.is_finite() || !rel_det.is_finite() || rel_det == 0.0 {
            return None;
        }
        let relative_clip_to_world = relative_world_to_clip.inverse();
        if !relative_clip_to_world.is_finite() {
            return None;
        }
        let origin = world_from_camera.w_axis.truncate();
        let mut mapping = Self::new(projection * world_from_camera.inverse())?;
        mapping.world_to_view_normal = Some(linear.transpose());
        mapping.camera_world_position = Some(origin);
        mapping.relative_world_to_clip = Some(relative_world_to_clip);
        mapping.relative_clip_to_world = Some(relative_clip_to_world);
        mapping.view_to_clip = Some(projection);
        Some(mapping)
    }

    /// The world-space origin of the captured camera affine, when supplied to `from_camera`.
    #[must_use]
    pub const fn camera_world_position(self) -> Option<Vec3> {
        self.camera_world_position
    }

    /// Camera-relative `world_to_clip` built directly from `projection * linear_inv` without
    /// introducing large-coordinate translation cancellation, when supplied to `from_camera`.
    #[must_use]
    pub const fn relative_world_to_clip_matrix(self) -> Option<Mat4> {
        self.relative_world_to_clip
    }

    /// Pure view-to-clip projection matrix, when supplied to `from_camera`.
    #[must_use]
    pub const fn view_to_clip_matrix(self) -> Option<Mat4> {
        self.view_to_clip
    }

    /// The inverse transpose of the world-to-view linear transform, when the mapping
    /// was built from its separate camera and projection matrices.
    #[must_use]
    pub const fn world_to_view_normal_matrix(self) -> Option<Mat3> {
        self.world_to_view_normal
    }

    #[must_use]
    pub const fn world_to_clip_matrix(self) -> Mat4 {
        self.world_to_clip
    }

    #[must_use]
    pub const fn clip_to_world_matrix(self) -> Mat4 {
        self.clip_to_world
    }

    /// Returns normalized device coordinates for a point in front of the camera.
    #[must_use]
    pub fn project(self, point: Vec3) -> Option<Vec3> {
        let clip = match (self.relative_world_to_clip, self.camera_world_position) {
            (Some(relative), Some(origin)) => relative * (point - origin).extend(1.0),
            _ => self.world_to_clip * point.extend(1.0),
        };
        if clip.w <= 0.0 || !clip.is_finite() {
            return None;
        }
        let ndc = clip.truncate() / clip.w;
        ndc.is_finite().then_some(ndc)
    }

    /// Starts at the first visible point and supports both bounded and unbounded rays.
    #[must_use]
    pub fn ray(self, clip: Vec2) -> Option<Ray3d> {
        self.ray_range(clip).map(|(ray, _)| ray)
    }

    /// Returns the visible world-space ray interval at the given NDC coordinates.
    ///
    /// The ray starts at the first point with reverse-Z depth in `[0, 1]` and positive clip W.
    /// A finite interval gives its length, capped at `f32::MAX`. An unbounded interval gives
    /// `None` for the distance.
    #[must_use]
    pub fn ray_range(self, clip: Vec2) -> Option<(Ray3d, Option<f32>)> {
        if !clip.is_finite() {
            return None;
        }
        // When built via `from_camera`, unproject in camera-relative space before adding the
        // world-space camera origin so large coordinates (e.g. Z = 2^26 orthographic near/far)
        // never suffer f32 endpoint cancellation.
        let (clip_to_space, origin_offset) =
            match (self.relative_clip_to_world, self.camera_world_position) {
                (Some(rel_c2w), Some(cam_origin)) => (rel_c2w, cam_origin),
                _ => (self.clip_to_world, Vec3::ZERO),
            };
        let depth = clip_to_space.z_axis.as_dvec4();
        let far = clip_to_space.as_dmat4() * clip.as_dvec2().extend(0.0).extend(1.0);
        let near = far + depth;
        // The inverse maps the depth range to a homogeneous segment. Its w varies linearly,
        // and only the positive-w portion projects in front of the eye. A zero crossing at
        // or before the opposite endpoint sends the visible ray to infinity.
        let (start, step, end_w) = if near.w > 0.0 {
            (near, -depth, far.w)
        } else if far.w > 0.0 {
            (far, depth, near.w)
        } else {
            return None;
        };
        // Dividing start + t * step by its w gives origin + t * direction / w(t).
        let origin = start.truncate() / start.w;
        let direction = step.truncate() - origin * step.w;
        let length = direction.length();
        let ray = Ray3d::new(
            (origin + origin_offset.as_dvec3()).as_vec3(),
            (direction / length).as_vec3(),
        )?;
        let distance = (end_w > 0.0).then(|| (length / end_w).min(f64::from(f32::MAX)) as f32);
        Some((ray, distance))
    }
}

#[cfg(test)]
#[path = "viewport/tests.rs"]
mod view_mapping_tests;
