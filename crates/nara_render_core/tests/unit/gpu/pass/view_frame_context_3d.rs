use super::*;
use crate::{ViewMapping3d, gpu::ViewTemporalContext};

fn build(inputs: ViewFrameInputs3d, reset: bool) -> ViewFrameContext3d {
    let projection =
        nara_core::camera::rh::proj::directx::perspective_infinite_reverse(1.0, 2.0, 0.1);
    let pose = Mat4::from_translation(Vec3::new(3.0, 1.0, 0.0)) * Mat4::from_rotation_y(0.3);
    let mapping = ViewMapping3d::from_camera(pose, projection).unwrap();
    let viewport = ViewportRect::new(10, 5, 100, 50).unwrap();
    let extent = Extent2d::new(200, 100).unwrap();
    ViewFrameContext3d::from_mapping(mapping, viewport, extent, inputs, |camera| {
        assert_eq!(camera.projection, Some(projection));
        assert_eq!(camera.world_to_clip, mapping.world_to_clip_matrix());
        ViewTemporalContext {
            prev_world_to_clip: projection * Mat4::from_translation(-Vec3::X),
            prev_relative_world_to_clip: projection,
            prev_origin: Vec3::X,
            prev_forward: Vec3::NEG_Z,
            world_origin_offset: [0.0; 3],
            time_seconds: 0.0,
            delta_seconds: 0.0,
            frame_index: 1,
            reset_geometry: reset,
            reset_lighting: true,
            target: Default::default(),
            target_sequence: 2,
        }
    })
    .unwrap()
}

#[test]
fn raster_jitter_preserves_inverse_stable_lens_and_previous_pose() {
    let stable = build(Default::default(), false);
    let inputs = ViewFrameInputs3d {
        jitter_pixels: Vec2::new(0.5, 0.25),
        previous_jitter_pixels: Vec2::new(-0.25, 0.25),
        ..Default::default()
    };
    let frame = build(inputs, false);
    let shift = Mat4::from_translation(Vec3::new(0.01, -0.01, 0.0));
    assert!(
        frame
            .projection
            .abs_diff_eq(shift * stable.projection, 1e-6)
    );
    assert!(frame.view_proj.abs_diff_eq(shift * stable.view_proj, 1e-6));
    assert!((frame.view_proj * frame.inv_view_proj).abs_diff_eq(Mat4::IDENTITY, 1e-5));
    let expected = Mat4::from_translation(Vec3::new(-0.005, -0.01, 0.0))
        * stable.projection
        * Mat4::from_translation(Vec3::new(2.0, 1.0, 0.0))
        * Mat4::from_rotation_y(0.3);
    assert!(frame.view_to_prev_clip.abs_diff_eq(expected, 1e-5));
    assert_eq!(frame.previous_jitter_pixels, inputs.previous_jitter_pixels);
    assert_eq!(
        frame.scene_color_bounds,
        Vec4::new(0.0525, 0.055, 0.5475, 0.545)
    );
}

#[test]
fn geometry_cut_reprojects_to_current_jittered_raster() {
    let frame = build(
        ViewFrameInputs3d {
            jitter_pixels: Vec2::splat(0.25),
            ..Default::default()
        },
        true,
    );
    assert_eq!(frame.previous_jitter_pixels, frame.jitter_pixels);
    assert_eq!(frame.view_to_prev_clip, frame.projection);
}
