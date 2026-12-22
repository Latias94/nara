use crate::{CameraFollow, PixelArtPreset2d};
use nara_core::{UVec2, Vec2};

#[test]
fn pixel_art_320x180_integer_scale_and_letterbox_rejection_across_odd_sizes_and_dpis() {
    let preset = PixelArtPreset2d::new(UVec2::new(320, 180));
    assert!(preset.integer_scaling);
    assert!(preset.pixel_snap);
    assert!(preset.nearest_sampling);

    let cases = [
        // (window_w, window_h, dpi_scale, expected_integer_scale)
        (641.0_f32, 361.0_f32, 1.0_f32, 2_u32),
        (641.0, 361.0, 1.25, 2),
        (641.0, 361.0, 1.5, 3),
        (1281.0, 721.0, 1.0, 4),
        (1281.0, 721.0, 1.25, 5),
        (1281.0, 721.0, 1.5, 6),
        (1921.0, 1081.0, 1.0, 6),
        (1921.0, 1081.0, 1.25, 7),
        (1921.0, 1081.0, 1.5, 9),
        (1281.0, 721.0, 2.0, 8),
    ];

    let camera_center = Vec2::new(12.3, -7.8);
    let snapped_center = preset.snap_camera_center(camera_center);
    assert_eq!(snapped_center, Vec2::new(12.0, -8.0));

    for (w, h, dpi, expected_scale) in cases {
        let window_size = Vec2::new(w, h);
        let layout = preset
            .layout(window_size, dpi)
            .expect("valid odd window and DPI layout");
        assert_eq!(
            layout.integer_scale, expected_scale,
            "window {w}x{h} @ {dpi}"
        );
        assert_eq!(layout.scale_factor, expected_scale as f32);
        assert!(layout.has_letterbox_bars());
        assert_eq!(
            layout.physical_rect.size(),
            Vec2::new(320.0 * expected_scale as f32, 180.0 * expected_scale as f32)
        );
        assert!(layout.physical_rect.min.x >= 0.0 && layout.physical_rect.min.y >= 0.0);
        assert!(layout.physical_rect.max.x <= layout.physical_window.x as f32);
        assert!(layout.physical_rect.max.y <= layout.physical_window.y as f32);

        let mid_x = (layout.logical_rect.min.x + layout.logical_rect.max.x) * 0.5;
        let mid_y = (layout.logical_rect.min.y + layout.logical_rect.max.y) * 0.5;

        // Points strictly inside the black letterbox/pillarbox bars MUST return None.
        let bar_points = [
            Vec2::new(0.0, 0.0),
            Vec2::new(layout.logical_rect.min.x.next_down(), mid_y),
            Vec2::new(mid_x, layout.logical_rect.min.y.next_down()),
            Vec2::new(layout.logical_rect.max.x, mid_y),
            Vec2::new(mid_x, layout.logical_rect.max.y),
            Vec2::new(w, h),
            Vec2::new(-1.0, mid_y),
        ];
        for bar_pt in bar_points {
            assert!(
                !layout.logical_rect.contains(bar_pt),
                "bar point {bar_pt:?} should not be inside logical_rect {:?} for {w}x{h} @ {dpi}",
                layout.logical_rect
            );
            assert_eq!(
                preset.unproject_to_virtual_pixel(bar_pt, window_size, dpi),
                None,
                "bar point {bar_pt:?} must return None for {w}x{h} @ {dpi}"
            );
            assert_eq!(
                preset.unproject_viewport_point(bar_pt, window_size, dpi, camera_center),
                None,
                "bar point {bar_pt:?} must reject world unprojection for {w}x{h} @ {dpi}"
            );
        }

        // Exact boundary pixels inside the active virtual canvas map strictly inside [0..320, 0..180).
        let top_left = layout.logical_rect.min;
        let bottom_right = Vec2::new(
            layout.logical_rect.max.x.next_down(),
            layout.logical_rect.max.y.next_down(),
        );
        let center = Vec2::new(mid_x, mid_y);
        for (label, pt, expected_px_range) in [
            ("top_left", top_left, (0u32..=0, 0u32..=0)),
            ("bottom_right", bottom_right, (319..=319, 179..=179)),
            ("center", center, (159..=160, 89..=90)),
        ] {
            assert!(layout.logical_rect.contains(pt));
            let vp = preset
                .unproject_to_virtual_pixel(pt, window_size, dpi)
                .unwrap_or_else(|| panic!("{label} must unproject for {w}x{h} @ {dpi}"));
            assert!(
                (0.0..320.0).contains(&vp.x) && (0.0..180.0).contains(&vp.y),
                "{label} mapped outside [0..320, 0..180): {vp:?} for {w}x{h} @ {dpi}"
            );
            let ix = vp.x.floor() as u32;
            let iy = vp.y.floor() as u32;
            assert!(
                expected_px_range.0.contains(&ix) && expected_px_range.1.contains(&iy),
                "{label} pixel ({ix}, {iy}) outside {:?} for {w}x{h} @ {dpi}",
                expected_px_range
            );

            let world = preset
                .unproject_viewport_point(pt, window_size, dpi, camera_center)
                .unwrap();
            assert!(
                (snapped_center.x - 160.0..=snapped_center.x + 160.0).contains(&world.x)
                    && (snapped_center.y - 90.0..=snapped_center.y + 90.0).contains(&world.y),
                "world {world:?} outside snapped camera frustum for {w}x{h} @ {dpi}"
            );
        }

        // Round-trip projection/unprojection at the virtual canvas center.
        let projected_center = preset
            .project_world_point(snapped_center, window_size, dpi, camera_center)
            .unwrap();
        let unprojected_center = preset
            .unproject_viewport_point(projected_center, window_size, dpi, camera_center)
            .unwrap();
        assert!(
            unprojected_center.abs_diff_eq(snapped_center, 1e-3),
            "round-trip drift: {unprojected_center:?} vs {snapped_center:?} for {w}x{h} @ {dpi}"
        );
    }
}

#[test]
fn slow_camera_pan_produces_monotonic_jitter_free_snapped_steps() {
    let preset = PixelArtPreset2d::new(UVec2::new(320, 180));
    let mut previous = preset.snap_camera_center(Vec2::ZERO);
    let mut steps = 0_u32;

    // Advance by 0.07 virtual pixels per frame over 200 frames (14.0 total world units).
    for frame in 1..=200 {
        let raw = Vec2::new(frame as f32 * 0.07, -(frame as f32) * 0.035);
        let snapped = preset.snap_camera_center(raw);
        let remainder = preset.subpixel_remainder(raw);

        // Snapped coordinates are always exact integers, and remainder stays within [-0.5, 0.5].
        assert_eq!(snapped.x, snapped.x.round());
        assert_eq!(snapped.y, snapped.y.round());
        assert!(remainder.x.abs() <= 0.5001 && remainder.y.abs() <= 0.5001);

        // Monotonicity with zero backward jitter and step size strictly 0 or 1 virtual pixel.
        let dx = snapped.x - previous.x;
        let dy = snapped.y - previous.y;
        assert!(
            dx == 0.0 || dx == 1.0,
            "unexpected X step {dx} at frame {frame}"
        );
        assert!(
            dy == 0.0 || dy == -1.0,
            "unexpected Y step {dy} at frame {frame}"
        );
        if dx != 0.0 {
            steps += 1;
        }
        previous = snapped;
    }
    assert_eq!(steps, 14);
    assert_eq!(CameraFollow::pixel_art(preset).pixel_snap, Some(1.0));
}

#[test]
fn downscale_and_invalid_inputs_behave_safely() {
    let preset = PixelArtPreset2d::new(UVec2::new(320, 180));
    // Window smaller than virtual resolution falls back cleanly to fractional aspect fit with bars.
    let small = preset.layout(Vec2::new(200.0, 150.0), 1.0).unwrap();
    assert_eq!(small.integer_scale, 0);
    assert!((small.scale_factor - 0.625).abs() < 1e-6);
    assert!(small.has_letterbox_bars());
    // Click inside top letterbox bar (y = 0) returns None.
    assert_eq!(
        preset.unproject_to_virtual_pixel(Vec2::new(100.0, 0.0), Vec2::new(200.0, 150.0), 1.0),
        None
    );

    assert!(preset.layout(Vec2::ZERO, 1.0).is_none());
    assert!(preset.layout(Vec2::new(320.0, 180.0), 0.0).is_none());
    assert!(preset.layout(Vec2::new(f32::NAN, 180.0), 1.0).is_none());
    assert!(
        PixelArtPreset2d::new(UVec2::ZERO)
            .layout(Vec2::new(640.0, 360.0), 1.0)
            .is_none()
    );
}

#[test]
fn preset_coordinates_display_mapping_sampling_and_camera_height() {
    let preset = PixelArtPreset2d::new(UVec2::new(320, 180));
    assert_eq!(
        preset.display_scale(),
        nara_render_frame::DisplayScale::IntegerFit
    );
    assert_eq!(
        preset.display_sampling(),
        nara_render_frame::DisplaySampling::Nearest
    );
    assert!(matches!(
        crate::Camera::pixel_art(preset).unwrap().projection,
        crate::CameraProjection::Orthographic { height: 180., .. }
    ));
    let mapping = preset
        .display_mapping(Vec2::new(1281.0, 721.0), 1.5)
        .unwrap();
    assert_eq!(
        mapping.target(),
        nara_render_frame::Extent2d::new(320, 180).unwrap()
    );
}

#[test]
fn fractional_dpi_projection_stays_inside_both_half_open_edges() {
    let layout = PixelArtPreset2d::default()
        .layout(Vec2::new(220., 120.), 1.5)
        .unwrap();
    assert_eq!(layout.physical_rect.min.x, 5.0);
    for point in [
        Vec2::ZERO,
        Vec2::new(320_f32.next_down(), 180_f32.next_down()),
    ] {
        let window = layout.virtual_pixel_to_window(point).unwrap();
        assert!(layout.logical_rect.contains(window));
        assert!(
            layout
                .unproject_to_virtual_pixel(window)
                .unwrap()
                .distance(point)
                < 0.0001
        );
    }
    assert!(
        layout
            .unproject_to_virtual_pixel(Vec2::new(layout.logical_rect.min.x.next_down(), 0.))
            .is_none()
    );
}

#[test]
fn rounded_physical_window_selects_same_integer_fit_as_display_mapping() {
    let preset = PixelArtPreset2d::default();
    let size = Vec2::new(533., 300.);
    let layout = preset.layout(size, 1.2).unwrap();
    assert_eq!(layout.physical_window, UVec2::new(640, 360));
    assert_eq!(layout.integer_scale, 2);
    let rect = preset.display_mapping(size, 1.2).unwrap().content_rect();
    assert_eq!(rect.min, layout.logical_rect.min.to_array());
    assert_eq!(rect.max, layout.logical_rect.max.to_array());
}
