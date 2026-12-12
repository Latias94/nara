use super::*;

#[test]
fn every_chart_requires_texel_center_coverage() {
    let faces = [
        UvTriangle {
            triangle: 0,
            uv: [Vec2::ZERO, Vec2::X, Vec2::Y],
            chart: 0,
        },
        UvTriangle {
            triangle: 1,
            uv: [
                Vec2::splat(0.95),
                Vec2::new(0.951, 0.95),
                Vec2::new(0.95, 0.951),
            ],
            chart: 1,
        },
    ];
    let Err(error) = rasterize(&faces, 64, &|| false) else {
        panic!("expected an uncovered chart")
    };
    assert!(
        error
            .to_string()
            .contains("chart 1 covers no texel centers")
    );
}

#[test]
fn dilation_keeps_separate_chart_colors_and_a_neutral_boundary() {
    let faces = [
        UvTriangle {
            triangle: 0,
            uv: [Vec2::ZERO; 3],
            chart: 0,
        },
        UvTriangle {
            triangle: 1,
            uv: [Vec2::ZERO; 3],
            chart: 1,
        },
    ];
    let mut texels = vec![None; 25];
    let mut pixels = vec![[0.0; 4]; 25];
    let red = [1.0, 0.0, 0.0, 1.0];
    let blue = [0.0, 0.0, 1.0, 1.0];
    for (face, (index, color)) in [(10, red), (14, blue)].into_iter().enumerate() {
        texels[index] = Some(Texel {
            face,
            bary: Vec2::ZERO,
        });
        pixels[index] = color;
    }
    let dilated = dilate(&faces, 5, &texels, pixels, &|| false).unwrap();
    assert_eq!(&dilated[10..15], &[red, red, [0.0; 4], blue, blue]);
}
