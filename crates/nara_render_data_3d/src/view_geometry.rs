//! Reverse-Z camera geometry and temporal raster sampling.
use crate::TemporalJitter3d;
use nara_core::{Mat3, Mat4, Vec2, Vec3, Vec4, ViewMapping3d, ViewportRect};
/// Expresses an absolute projection in coordinates measured from `origin`.
pub fn rebase_projection(clip: Mat4, origin: Vec3) -> Mat4 {
    let translation = clip.as_dmat4() * origin.as_dvec3().extend(1.0);
    Mat4::from_cols(clip.x_axis, clip.y_axis, clip.z_axis, translation.as_vec4())
}

/// Geometry of a reverse-Z view for depth sorting, projection, and clustered culling.
#[derive(Clone, Copy)]
pub struct CameraGeometry3d {
    pub mapping: ViewMapping3d,
    pub eye: Vec4,
    pub forward: Vec3,
    pub near_center: Vec3,
    pub depth_axis: Vec3,
}

impl CameraGeometry3d {
    /// Derives the camera axes and near-plane center from the extracted mapping.
    pub fn new(mapping: ViewMapping3d) -> Option<Self> {
        let clip_to_world = mapping.clip_to_world_matrix();
        // At eye depth a perspective camera has clip W=0, whereas an orthographic
        // camera has constant clip W and maps this homogeneous point to a direction.
        let origin = clip_to_world.z_axis;
        let direction = mapping.ray(Vec2::ZERO)?;
        let clip = mapping.world_to_clip_matrix();
        let depth_axis = (clip.row(3) - clip.row(2)).truncate().try_normalize()?;
        let eye = if origin.w == 0.0 {
            Vec4::ZERO
        } else if let (Some(camera_pos), Some(rel_clip)) = (
            mapping.camera_world_position(),
            mapping.relative_world_to_clip_matrix(),
        ) {
            let rel_eye = rel_clip.inverse().z_axis;
            if rel_eye.w == 0.0 {
                Vec4::ZERO
            } else {
                (camera_pos + rel_eye.truncate() / rel_eye.w).extend(1.0)
            }
        } else {
            origin / origin.w
        };
        eye.is_finite().then_some(Self {
            mapping,
            eye,
            forward: direction.direction(),
            near_center: direction.origin(),
            depth_axis,
        })
    }

    /// Projects coordinates measured from a supplied world-space origin.
    pub fn relative_clip(self, origin: Vec3) -> Mat4 {
        if self.mapping.camera_world_position() == Some(origin)
            && let Some(relative) = self.mapping.relative_world_to_clip_matrix()
        {
            return relative;
        }
        let mut clip = rebase_projection(self.mapping.world_to_clip_matrix(), origin);
        if self.eye.w != 0.0 && origin == self.eye.truncate() {
            // The eye of a perspective camera is at homogeneous clip (0, 0, z, 0).
            // Recover that relationship after cancellation in the extracted f32 matrix.
            clip.w_axis = Vec4::new(0.0, 0.0, clip.w_axis.z, 0.0);
        }
        clip
    }

    pub fn world_to_view_normal(self) -> Mat3 {
        self.mapping
            .world_to_view_normal_matrix()
            .unwrap_or_else(|| {
                let inverse = self.mapping.clip_to_world_matrix();
                Mat3::from_cols(
                    inverse.x_axis.truncate().normalize_or_zero(),
                    inverse.y_axis.truncate().normalize_or_zero(),
                    -self.forward,
                )
                .transpose()
            })
    }

    /// Signed depth from the near plane, in world units.
    pub fn distance(self, world: Vec3) -> f32 {
        (world - self.near_center).dot(self.depth_axis)
    }

    /// World-space origin used as the camera-relative coordinate basis for this view.
    /// Always prefers the exact captured `ViewMapping3d::camera_world_position` (including shot
    /// overrides and local offsets) so `relative_clip` matches the origin-free projection.
    pub fn relative_origin(self, orthographic_origin: Option<Vec3>) -> Vec3 {
        self.mapping.camera_world_position().unwrap_or_else(|| {
            if self.eye.w != 0.0 {
                self.eye.truncate()
            } else {
                orthographic_origin.unwrap_or(self.near_center)
            }
        })
    }
}

/// Zero-based Halton(2, 3) sample in `[-0.5, 0.5]` pixels, with +Y pointing down.
/// Each cycle starts at Halton index one and repeats after `sample_count.max(1)` samples.
#[must_use]
pub fn halton_2_3(frame_index: u32, sample_count: u32) -> Vec2 {
    fn radical_inverse(mut index: u32, base: u32) -> f32 {
        let mut fraction = 1.0;
        let mut value = 0.0;
        while index != 0 {
            fraction /= base as f32;
            value += (index % base) as f32 * fraction;
            index /= base;
        }
        value
    }

    let index = frame_index % sample_count.max(1) + 1;
    Vec2::new(radical_inverse(index, 2), radical_inverse(index, 3)) - 0.5
}

/// Automatic reconstruction uses the accepted history ordinal, independent of update ticks.
pub fn temporal_sampling_point(
    resolution: nara_render_frame::ViewResolution,
    accepted_ordinal: u64,
) -> nara_render_frame::SamplingPoint {
    use nara_render_frame::{SamplingPoint, temporal_mip_lod_bias, temporal_phase_count};
    let r = resolution.render_rect.physical_width;
    let d = resolution.display_rect.physical_width;
    let phase_count = temporal_phase_count(r, d);
    let phase_index = (accepted_ordinal % u64::from(phase_count)) as u32;
    SamplingPoint {
        resolution,
        phase_index,
        phase_count,
        jitter_pixels: halton_2_3(phase_index, phase_count),
        mip_lod_bias: temporal_mip_lod_bias(r, d),
    }
}

#[test]
fn halton_extended_cycle_matches_quantized_view() {
    use nara_render_frame::{Extent2d, ImageRegion, ViewResolution};
    let region = |width| ImageRegion::full(Extent2d::new(width, width).unwrap()).unwrap();
    let resolution = ViewResolution::new(region(512), region(128)).unwrap();
    let settings = TemporalJitter3d {
        sample_count: 128,
        ..Default::default()
    };
    for ordinal in 0..=128 {
        let sampling = temporal_sampling_point(resolution, u64::from(ordinal));
        let jitter = ViewJitter3d::sample(Some(settings), ordinal, resolution.render_rect);
        assert_eq!(sampling.phase_count, 128);
        assert_eq!(jitter.sample_index, ordinal % 128);
        assert_eq!(jitter.current_pixels, sampling.jitter_pixels);
    }
    assert_ne!(halton_2_3(0, 128), halton_2_3(16, 128));
}

/// The jitter applied to a view's raster projection and its last submitted projection.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct ViewJitter3d {
    pub current_ndc: Vec2,
    pub previous_ndc: Vec2,
    pub current_pixels: Vec2,
    pub previous_pixels: Vec2,
    /// Zero-based index within the current Halton cycle.
    pub sample_index: u32,
}

impl ViewJitter3d {
    pub fn sample(
        settings: Option<TemporalJitter3d>,
        frame_index: u32,
        viewport: ViewportRect,
    ) -> Self {
        let Some(settings) = settings.filter(|settings| settings.enabled) else {
            return Self::default();
        };
        if viewport.physical_width == 0 || viewport.physical_height == 0 {
            return Self::default();
        }
        let count = settings.sample_count.max(1);
        let scale = settings.finite_scale();
        let current_pixels = halton_2_3(frame_index, count) * scale;
        let current_ndc = current_pixels
            * Vec2::new(
                2.0 / viewport.physical_width as f32,
                -2.0 / viewport.physical_height as f32,
            );
        Self {
            current_ndc,
            current_pixels,
            sample_index: frame_index % count,
            ..Self::default()
        }
    }

    pub fn raster_clip(self, unjittered: Mat4) -> Mat4 {
        if self.current_ndc == Vec2::ZERO {
            return unjittered;
        }
        Mat4::from_translation(self.current_ndc.extend(0.0)) * unjittered
    }

    pub fn raster_clip_inverse(self, unjittered_inverse: Mat4) -> Mat4 {
        if self.current_ndc == Vec2::ZERO {
            return unjittered_inverse;
        }
        unjittered_inverse * Mat4::from_translation((-self.current_ndc).extend(0.0))
    }
}

#[test]
fn relative_clip_preserves_non_eye_translation() {
    let mut off_axis = Mat4::from_cols(Vec4::X, Vec4::Y, -Vec4::W, Vec4::Z * 0.1);
    off_axis.z_axis.x = 0.125;
    let ortho = Mat4::from_cols(
        Vec4::X * 0.25,
        Vec4::Y * 0.5,
        Vec4::Z * 0.01,
        Vec4::W + Vec4::Z,
    );
    for projection in [off_axis, ortho] {
        for eye in [Vec3::ZERO, Vec3::new(1048576.0, 0.0, -32768.0)] {
            let clip = projection * Mat4::from_translation(-eye);
            let geometry = CameraGeometry3d::new(ViewMapping3d::new(clip).unwrap()).unwrap();
            let origin = eye + Vec3::new(2.0, -1.0, -5.0);
            let local = Vec3::new(0.5, 0.25, -1.0);
            let expected = clip.as_dmat4() * (origin + local).as_dvec3().extend(1.0);
            let actual = geometry.relative_clip(origin) * local.extend(1.0);
            assert!(actual.abs_diff_eq(expected.as_vec4(), 1e-5));
        }
    }
}

#[test]
fn large_origin_perspective_eye_matches_camera_world_position_exactly() {
    let mut off_axis = Mat4::from_cols(Vec4::X, Vec4::Y, -Vec4::W, Vec4::Z * 0.1);
    off_axis.z_axis.x = 0.125;
    for pos in [
        Vec3::new(100_000.0, 0.0, 100_000.0),
        Vec3::new(100_000.0 + 0.0078125, -250.25, 100_000.0),
    ] {
        let mapping = ViewMapping3d::from_camera(Mat4::from_translation(pos), off_axis).unwrap();
        let geometry = CameraGeometry3d::new(mapping).unwrap();
        assert_eq!(geometry.eye.w, 1.0);
        assert_eq!(
            geometry.eye.truncate().to_array().map(f32::to_bits),
            pos.to_array().map(f32::to_bits)
        );
        assert_eq!(geometry.relative_origin(None), pos);
    }
}
