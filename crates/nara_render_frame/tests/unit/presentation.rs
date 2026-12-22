use super::*;

#[test]
fn integer_canvas_letterboxes_in_physical_pixels_and_inverse_rejects_bars() {
    assert_eq!(
        DisplayScale::IntegerFit.sampling(),
        DisplaySampling::Nearest
    );
    assert_eq!(DisplayScale::Fit.sampling(), DisplaySampling::Linear);
    let mapping = DisplayMapping2d::fit(
        Extent2d::new(320, 180).unwrap(),
        DisplayRect {
            min: [10.0, 20.0],
            max: [510.0, 320.0],
        },
        2.0,
        DisplayScale::IntegerFit,
    )
    .unwrap();
    assert_eq!(
        mapping.content_rect(),
        DisplayRect {
            min: [20.0, 35.0],
            max: [500.0, 305.0]
        }
    );
    assert_eq!(mapping.panel_to_target([260.0, 170.0]), Some([160.0, 90.0]));
    assert_eq!(mapping.panel_to_uv([15.0, 170.0]), None);
    assert_eq!(mapping.panel_to_uv([f32::NAN, 170.0]), None);
}

#[test]
fn undersized_integer_canvas_downscales_and_crop_round_trips() {
    let mapping = DisplayMapping2d::fit(
        Extent2d::new(320, 180).unwrap(),
        DisplayRect {
            min: [0.0, 0.0],
            max: [80.0, 60.0],
        },
        2.0,
        DisplayScale::IntegerFit,
    )
    .unwrap()
    .with_uv(DisplayRect {
        min: [0.25, 0.25],
        max: [0.75, 0.75],
    })
    .unwrap();
    assert_eq!(
        mapping.content_rect(),
        DisplayRect {
            min: [0.0, 7.5],
            max: [80.0, 52.5]
        }
    );
    let panel = mapping.uv_to_panel([0.5, 0.5]).unwrap();
    assert_eq!(mapping.panel_to_uv(panel), Some([0.5, 0.5]));
    assert!(
        DisplayMapping2d::fit(
            Extent2d {
                width: 0,
                height: 1
            },
            DisplayRect::UNIT,
            1.0,
            DisplayScale::Fit
        )
        .is_none()
    );
}

#[test]
fn fractional_dpi_uv_is_half_open_and_clamps_rounded_edges() {
    let m = DisplayMapping2d::fit(
        Extent2d::new(320, 180).unwrap(),
        DisplayRect {
            min: [0.; 2],
            max: [801., 600.],
        },
        1.25,
        DisplayScale::IntegerFit,
    )
    .unwrap();
    for x in [0., 1_f32.next_down()] {
        let p = m.uv_to_panel([x, 0.5]).unwrap();
        assert!((m.panel_to_target(p).unwrap()[0] - 320. * x).abs() < 0.001);
    }
    assert!(m.uv_to_panel([1., 0.]).is_none());
    assert!(m.with_uv(DisplayRect::UNIT).is_some());
}
