use super::*;

#[test]
#[ignore = "requires a native WGPU adapter"]
fn mask_animation_reuses_one_pipeline_and_preserves_exact_coverage() {
    const DRAWS: usize = 200;
    let gpu = nara_render_host::OffscreenRunner::request_gpu(
        Some(if cfg!(target_os = "macos") {
            wgpu::Backends::METAL
        } else {
            wgpu::Backends::VULKAN
        }),
        None,
    )
    .unwrap();
    let mut harness = NativeSceneTest::with_width(gpu, DRAWS as u32);
    let mut view = view(
        harness.logical_target(),
        0,
        0,
        ViewLoadOp::Clear(Color::TRANSPARENT),
    );
    view.viewport = ViewportRect::new(0, 0, DRAWS as u32, 4).unwrap();
    view.mapping = ViewMapping2d::orthographic(Mat3::IDENTITY, 2.0, view.viewport)
        .unwrap()
        .into();
    // Each column is one draw. Probe equality, just below the threshold, and
    // fixed alpha so even a one-slot shift changes the observed coverage.
    let cutoff = |frame: usize, column: usize| ((column + frame) % DRAWS + 1) as f32 / 256.0;
    let batches = |frame| {
        (0..DRAWS)
            .map(|column| {
                let mut sprite = batch(&view, 0, Color::WHITE, None);
                let cutoff = cutoff(frame, column);
                sprite.material.alpha_mode = AlphaMode::Mask { cutoff };
                let x = (column as f32 + 0.5) * 2.0 / DRAWS as f32 - 1.0;
                sprite.instances = [(0.75, cutoff), (0.25, cutoff - 1.0 / 512.0), (-0.25, 0.5)]
                    .map(|(y, alpha)| {
                        SpriteInstance::axis_aligned(
                            Vec2::new(x, y),
                            Vec2::new(1.0 / DRAWS as f32, 0.25),
                            Color::rgba(1.0, 0.0, 0.0, alpha),
                        )
                    })
                    .to_vec()
                    .into();
                sprite
            })
            .collect()
    };
    let warm = harness.input(&[view], batches(DRAWS - 1));
    harness.render(&warm);
    assert_eq!(
        promotion::scene(&mut harness).pipelines.counts(),
        [1, 0, 0, 0]
    );
    harness
        .renderer
        .passes_mut()
        .view_pass_mut::<SpriteTilePass>(nara_render_core::ViewPipelineId::RENDER_2D)
        .unwrap()
        .inspect_draws = Some(|_, prepared, _, _| {
        for column in [0, DRAWS / 2, DRAWS - 1] {
            // The initial four bytes are reserved for unmasked draws on native primary backends.
            assert_eq!(
                prepared[0].draws[column].cutoff_offset,
                (column as u64 + 1) * 4,
                "draw {column}"
            );
        }
    });
    for frame in 0..300 {
        let input = harness.input(&[view], batches(frame));
        let report = harness.render(&input);
        assert_eq!(
            report.draw_calls(input.input.packet().target()),
            DRAWS,
            "frame {frame}"
        );
        assert_eq!(report.work.created_pipeline_calls, 0, "frame {frame}");
        let pixels =
            nara_render_core::gpu::readback_rgba8(harness.renderer.context(), &harness.target)
                .unwrap();
        let pixels: &[[u8; 4]] = bytemuck::cast_slice(&pixels);
        for column in 0..DRAWS {
            let fixed = if cutoff(frame, column) <= 0.5 {
                RED
            } else {
                [0; 4]
            };
            let actual: [_; 4] = std::array::from_fn(|row| pixels[row * DRAWS + column]);
            assert_eq!(
                actual,
                [RED, [0; 4], fixed, [0; 4]],
                "frame {frame}, draw {column}"
            );
        }
    }
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn mask_boundaries_and_non_finite_cutoffs_preserve_coverage() {
    let mut harness = NativeSceneTest::new();
    let view = view(
        harness.logical_target(),
        0,
        0,
        ViewLoadOp::Clear(Color::TRANSPARENT),
    );
    let draw = |cutoff, x, alpha| {
        let mut sprite = batch(&view, 0, Color::WHITE, None);
        sprite.material.alpha_mode = AlphaMode::Mask { cutoff };
        sprite.instances[0] = SpriteInstance::axis_aligned(
            Vec2::new(x, 0.0),
            Vec2::new(0.5, 1.0),
            Color::rgba(1.0, 0.0, 0.0, alpha),
        );
        sprite
    };
    let warm = harness.input(&[view], vec![draw(0.25, -0.5, 0.5), draw(0.75, 0.5, 0.5)]);
    let (pixels, _) = harness.draw(&warm);
    assert_eq!(pixels[0], [RED, RED, [0; 4], [0; 4]]);
    assert_eq!(
        promotion::scene(&mut harness).pipelines.counts(),
        [1, 0, 0, 0]
    );
    for (raw, threshold) in [
        (0.0, 0.0),
        (1.0, 1.0),
        (f32::NAN, 0.5),
        (f32::INFINITY, 1.0),
        (f32::NEG_INFINITY, 0.0),
    ] {
        let input = harness.input(
            &[view],
            vec![draw(raw, -0.5, 0.25), draw(raw, 0.5, threshold)],
        );
        let (pixels, work) = harness.draw(&input);
        let left = if threshold <= 0.25 { RED } else { [0; 4] };
        assert_eq!(pixels[0], [left, left, RED, RED], "cutoff {raw}");
        assert_eq!(work.created_pipeline_calls, 0);
    }
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn static_tile_cutoff_changes_without_geometry_writes() {
    let mut harness = NativeSceneTest::new();
    let view = view(
        harness.logical_target(),
        0,
        0,
        ViewLoadOp::Clear(Color::BLUE),
    );
    let color = Color::rgba(1.0, 0.0, 0.0, 0.5);
    let quad = SpriteInstance::axis_aligned(Vec2::ZERO, Vec2::ONE, color);
    let mut tile = batch(&view, 0, color, Some(tile_chunk(&view, 0, 1, [quad])));
    for (i, cutoff) in [0.25, 0.75, 0.5].into_iter().enumerate() {
        tile.material.alpha_mode = AlphaMode::Mask { cutoff };
        let input = harness.input(&[view], vec![tile.clone()]);
        let (pixels, work) = harness.draw(&input);
        assert_eq!(pixels[0], [if cutoff <= 0.5 { RED } else { BLUE }; 4]);
        if i > 0 {
            let uniform = promotion::scene(&mut harness).tile_projection == Projection::TileUniform;
            assert_eq!(work.issued_buffer_write_calls, 1 + u64::from(uniform));
            assert_no_native_creates(work);
        }
    }
}
