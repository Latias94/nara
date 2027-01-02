use super::*;
use nara_post_process_3d::{InkCreaseSettings3d, PainterlySettings3d};
use nara_render_3d::DirectionalLight;
use nara_render_core::gpu::post_process::{ColorGradingLut, ColorGradingSettings, LutDomain};

const CAPTURE: Extent2d = Extent2d {
    width: 641,
    height: 449,
};

fn ochre_workshop() -> (OffscreenRunner, RenderImagePacket, nara_ecs::Entity) {
    let mut builder = fixture();
    let world = builder.app_mut().world_mut().unwrap();
    let target = image(world, CAPTURE);
    let camera = world
        .spawn((
            Camera {
                clear_color: Some(Color::srgb(0.34, 0.54, 0.68)),
                viewport_clear: false,
                ..camera(
                    target,
                    CameraProjection::Orthographic {
                        zoom: 1.0,
                        height: 4.4,
                        near: 0.1,
                        far: 50.0,
                    },
                )
            },
            Transform::from_translation(Vec3::new(5.0, 3.5, 7.5))
                .try_looking_at(Vec3::new(0.0, 1.15, 0.0), Vec3::Y)
                .unwrap(),
            HdrSettings::default(),
            TaaSettings {
                sharpen_strength: 0.0,
                ..Default::default()
            },
            PainterlySettings3d {
                enabled: false,
                ..Default::default()
            },
            InkCreaseSettings3d {
                enabled: false,
                ..Default::default()
            },
        ))
        .id();
    world.spawn(AmbientLight {
        intensity: 0.55,
        ..Default::default()
    });
    world.spawn((
        DirectionalLight {
            color: Color::rgb(1.0, 0.87, 0.69),
            intensity: 2.2,
            shadows_enabled: true,
        },
        Transform::from_translation(Vec3::new(-3.8, 7.0, 3.0))
            .try_looking_at(Vec3::ZERO, Vec3::Y)
            .unwrap(),
    ));
    let ochre = Color::from_hex(0xC68B4D);
    let teal = Color::from_hex(0x316E71);
    let stone = Color::from_hex(0xB3A695);
    let trim = Color::from_hex(0x443626);
    let mut block = |size: [f32; 3], center: [f32; 3], color| {
        world.spawn(cuboid(
            Vec3::from_array(size),
            Vec3::from_array(center),
            StandardMaterial::matte(color, 0.78),
        ));
    };
    block([5.4, 0.20, 3.2], [0.0, -0.12, 0.1], stone);
    block([2.48, 0.18, 2.05], [-0.62, 0.10, -0.18], teal);
    block([2.52, 0.16, 2.14], [-0.62, 2.23, -0.18], trim);
    block([2.63, 0.13, 2.22], [-0.62, 2.37, -0.18], teal);
    block([1.16, 0.32, 1.18], [-0.87, 2.56, -0.34], ochre);
    block([1.31, 0.12, 1.26], [-0.87, 2.78, -0.34], teal);
    block([0.51, 1.31, 0.10], [-1.14, 0.85, 0.78], trim);
    block([0.40, 1.21, 0.11], [-1.14, 0.81, 0.80], teal);
    block([0.67, 0.12, 0.38], [-1.14, 0.20, 1.04], stone);
    block([0.88, 0.11, 0.48], [-1.14, 0.08, 1.25], stone);
    block([0.63, 0.61, 0.09], [-0.22, 1.32, 0.78], trim);
    block([0.52, 0.50, 0.10], [-0.22, 1.32, 0.80], teal);
    block([0.03, 0.52, 0.07], [-0.22, 1.32, 0.87], trim);
    block([0.54, 0.03, 0.07], [-0.22, 1.32, 0.87], trim);
    block([0.48, 0.10, 0.48], [1.21, 0.04, 0.13], trim);
    block([0.10, 2.10, 0.11], [1.21, 1.13, 0.13], trim);
    block([0.10, 0.10, 0.62], [1.21, 2.21, 0.39], trim);
    block([0.32, 0.08, 0.32], [1.21, 2.08, 0.68], teal);
    block([0.29, 0.07, 0.29], [1.21, 1.70, 0.68], trim);
    for x in [1.065, 1.355] {
        for z in [0.535, 0.825] {
            block([0.024, 0.32, 0.024], [x, 1.88, z], trim);
        }
    }
    world.spawn(cuboid(
        Vec3::new(2.26, 2.0, 1.84),
        Vec3::new(-0.62, 1.16, -0.18),
        painted_wood(ochre),
    ));
    world.spawn(cuboid(
        Vec3::new(0.22, 0.30, 0.22),
        Vec3::new(1.21, 1.88, 0.68),
        StandardMaterial::matte(Color::BLACK, 0.65).emissive(Vec3::new(8.0, 3.0, 0.66)),
    ));
    for (x, z, radius) in [(1.86, 0.46, 0.37), (1.70, -0.47, 0.54), (2.18, -0.34, 0.24)] {
        world.spawn((
            Mesh3d::from_mesh(geometry::sphere(radius, 48, 24).unwrap()),
            Transform::from_translation(Vec3::new(x, radius, z)),
            StandardMaterial::matte(teal, 0.34).metallic(0.35),
        ));
    }
    (builder.start().unwrap(), target, camera)
}

fn painted_wood(color: Color) -> StandardMaterial {
    let side = 192;
    let mut texels = Vec::new();
    for y in 0..side {
        for x in 0..side {
            let warped = y as f32 + 2.0 * (x as f32 * 0.07).sin();
            let grain = 0.52 * warped.sin() + 0.48 * (warped * 0.34).cos();
            let hash = (y * 127 + x * 2971) ^ (x * 41 * y);
            let fleck = (hash % 31) as f32 - 15.0;
            let value = (198.0 + grain * 24.0 + fleck * 1.5).round() as u8;
            texels.extend([value, value, value, 255]);
        }
    }
    let texture = ImageAsset::new(
        ImageExtent::new(side, side),
        ImageFormat::Rgba8,
        ImageColorSpace::Linear,
        texels,
    )
    .unwrap();
    StandardMaterial::matte(color, 0.78)
        .with_base_color_texture(TextureBinding3d {
            texture: texture.into(),
            sampler: SamplerDescriptor::LINEAR_CLAMP,
            uv_set: TextureUvSet::Uv0,
            uv_transform: UvTransform2d::IDENTITY,
        })
        .unwrap()
}

fn screenshot(
    runner: &mut OffscreenRunner,
    image: RenderImagePacket,
) -> (RenderFrameOutput, Pixels) {
    let output = frame(runner);
    let pixels = Pixels::read(runner, &output, image);
    (output, pixels)
}

fn capture(pixels: &Pixels, name: &str) {
    if let Some(directory) = std::env::var_os("NARA_STYLIZED_CAPTURE_DIR") {
        write_rgba8_png(
            std::path::PathBuf::from(directory).join(name),
            pixels.extent.width,
            pixels.extent.height,
            &pixels.rgba,
        )
        .unwrap();
    }
}

fn zero_gpu_work(output: &RenderFrameOutput) {
    let work = output.report.work;
    assert_eq!(
        [
            work.created_buffer_calls,
            work.created_texture_calls,
            work.total_bind_group_calls(),
            work.created_pipeline_calls,
            work.issued_texture_write_calls
        ],
        [0; 5],
        "{work:?}"
    );
}

fn difference(a: &[u8], b: &[u8]) -> u32 {
    a[..3]
        .iter()
        .zip(&b[..3])
        .map(|(a, b)| u32::from(a.abs_diff(*b)))
        .sum()
}

fn rgba(pixels: &Pixels) -> &[[u8; 4]] {
    pixels.rgba.as_chunks::<4>().0
}

#[test]
#[ignore = "requires a native Vulkan adapter"]
fn painterly_sharpness_sixteen_preserves_minimum_hdr_checkerboard_luma() {
    let mut builder = fixture();
    let world = builder.app_mut().world_mut().unwrap();
    let extent = Extent2d {
        width: 128,
        height: 128,
    };
    let image = image(world, extent);
    let camera = world
        .spawn((camera(image, ORTHOGRAPHIC), HdrSettings::linear()))
        .id();
    world.spawn(AmbientLight {
        intensity: 1.0,
        ..Default::default()
    });
    let side = 32;
    let texels = (0..side * side)
        .flat_map(|index| {
            let (x, y) = (index % side, index / side);
            let bright = (4..28).contains(&x) && (4..28).contains(&y) && (x + y) % 2 == 0;
            let level = if bright { 255 } else { 0 };
            [level, level, level, 255]
        })
        .collect();
    let texture = ImageAsset::new(
        ImageExtent::new(side, side),
        ImageFormat::Rgba8,
        ImageColorSpace::Linear,
        texels,
    )
    .unwrap();
    world.spawn(cuboid(
        Vec3::new(4.0, 4.0, 0.2),
        Vec3::NEG_Z * 5.0,
        StandardMaterial::matte(Color::rgb(0.12, 0.12, 0.12), 1.0)
            .emissive([32_000.0; 3])
            .emissive_texture(TextureBinding3d {
                texture: texture.into(),
                sampler: SamplerDescriptor::NEAREST_CLAMP,
                uv_set: TextureUvSet::Uv0,
                uv_transform: UvTransform2d::IDENTITY,
            }),
    ));
    let mut runner = builder.start().unwrap();
    let (_, input) = screenshot(&mut runner, image);
    change(&mut runner, |world| {
        world.entity_mut(camera).insert(PainterlySettings3d {
            enabled: true,
            strength: 1.0,
            brush_radius: 6.0,
            anisotropy: 0.0,
            sharpness: 16.0,
            highlight_protection: 0.0,
            ..Default::default()
        });
    });
    let (_, output) = screenshot(&mut runner, image);
    let min_luma = |pixels: &Pixels| rgba(pixels).iter().map(|pixel| pixel[0]).min().unwrap();
    assert!(
        (30..180).contains(&min_luma(&input)),
        "input minimum {}",
        min_luma(&input)
    );
    assert_eq!(input.at(66, 66)[0].max(input.at(70, 66)[0]), 255);
    assert!(output.rgb_difference(&input) > 10_000);
    assert!(
        min_luma(&output).abs_diff(min_luma(&input)) <= 1,
        "HDR checkerboard minimum luma {} -> {}",
        min_luma(&input),
        min_luma(&output)
    );
    capture(&input, "hdr_checkerboard_input.png");
    capture(&output, "hdr_checkerboard_painterly.png");
}

#[test]
#[ignore = "requires a native Vulkan adapter"]
fn depth_of_field_keeps_sensor_height_scale_across_viewport_aspects() {
    let mut builder = fixture();
    let world = builder.app_mut().world_mut().unwrap();
    let focal_length = 0.1_f32;
    let sensor_height = 0.020;
    let projection = CameraProjection::Perspective {
        fov_y: 2.0 * (sensor_height / (2.0 * focal_length)).atan(),
        near: 0.1,
        far: Some(40.0),
    };
    let views = [96, 192].map(|width| {
        let target = image(world, Extent2d { width, height: 128 });
        let camera = world
            .spawn((camera(target, projection), HdrSettings::linear()))
            .id();
        (target, camera)
    });
    world.spawn(cuboid(
        Vec3::new(0.065, 0.065, 0.02),
        Vec3::NEG_Z * 2.0,
        StandardMaterial::unlit(Color::rgb(0.85, 0.0, 0.0)),
    ));
    let mut runner = builder.start().unwrap();
    let output = frame(&mut runner);
    let sharp = Pixels::read(&runner, &output, views[0].0);
    change(&mut runner, |world| {
        for (_, camera) in views {
            world.entity_mut(camera).insert(DepthOfFieldSettings {
                enabled: true,
                focus_distance: 5.0,
                aperture_f_stop: 1.0,
                focal_length_mm: focal_length * 1000.0,
                max_blur_px: 20.0,
                ..Default::default()
            });
        }
    });
    let output = frame(&mut runner);
    let [narrow, wide] = views.map(|(target, _)| Pixels::read(&runner, &output, target));
    let mut blurred_pixels = 0;
    for y in 32..96 {
        for x in 16..80 {
            let a = narrow.at(x, y);
            let b = wide.at(x + 48, y);
            // Display dithering at two different attachment coordinates can differ by two levels.
            assert!(
                difference(&a, &b) <= 2,
                "different bokeh at ({x}, {y}): {a:?} vs {b:?}"
            );
            blurred_pixels += usize::from(sharp.at(x, y)[0] == 0 && a[0] > 10);
        }
    }
    assert!(blurred_pixels > 80, "{blurred_pixels} bokeh pixels");
    capture(&narrow, "dof_sensor_narrow.png");
    capture(&wide, "dof_sensor_wide.png");
}

#[test]
#[ignore = "requires a native Vulkan adapter"]
fn painterly_protects_hdr_core_and_ink_excludes_the_sky() {
    let (mut runner, image, camera) = ochre_workshop();
    // Converge TAA across enough Halton jitter cycles to reach steady state (0.90^104 < 2e-5)
    // so raw, painted, and inked compare identical temporal reconstruction at the same phase.
    let phase_count = nara_render_core::temporal_phase_count(CAPTURE.width, CAPTURE.width);
    let warmup = phase_count - 1;
    for _ in 0..phase_count * 12 + warmup {
        frame(&mut runner);
    }
    let (output, raw) = screenshot(&mut runner, image);
    zero_gpu_work(&output);
    let target = RenderFrameTarget::Image(image);
    let passes = output.report.pass_ids(target);
    assert!(!passes.contains(&PassId("nara.3d.painterly")));
    assert!(!passes.contains(&PassId("nara.3d.ink_crease")));
    assert!(
        !output
            .report
            .shared_outputs(target)
            .contains(&Render3dShared::NORMAL_LABEL)
    );
    capture(&raw, "raw_pbr.png");
    change(&mut runner, |world| {
        let mut settings = world.get_mut::<PainterlySettings3d>(camera).unwrap();
        settings.enabled = true;
        settings.brush_radius = 5.0;
    });
    for _ in 0..warmup {
        frame(&mut runner);
    }
    let (output, painted) = screenshot(&mut runner, image);
    zero_gpu_work(&output);
    capture(&painted, "painterly_on.png");
    let sky = raw.at(0, 0);
    let mut changed = 0;
    let mut highlights = 0;
    for (before, after) in rgba(&raw).iter().zip(rgba(&painted)) {
        // Select true HDR lantern core pixels (linear luma well above the default 1.25
        // highlight_threshold), excluding 1-px TAA-antialiased trim-bar edge pixels that sit
        // inside the [0.75 * threshold, threshold] smoothstep ramp.
        if before[0] >= 248 && before[1] >= 225 && before[2] < 220 {
            highlights += 1;
            assert!(
                difference(before, after) <= 5,
                "unprotected HDR core {before:?} -> {after:?}"
            );
        } else if difference(before, &sky) > 6 && difference(before, after) >= 5 {
            changed += 1;
        }
    }
    assert!(
        highlights > 100 && changed > 200,
        "core pixels {highlights}, painted geometry pixels {changed}"
    );

    change(&mut runner, |world| {
        world
            .get_mut::<InkCreaseSettings3d>(camera)
            .unwrap()
            .enabled = true
    });
    for _ in 0..warmup {
        frame(&mut runner);
    }
    let (output, inked) = screenshot(&mut runner, image);
    zero_gpu_work(&output);
    capture(&inked, "ink_creases.png");
    let passes = output.report.pass_ids(target);
    let order = [
        "nara.reconstruct",
        "nara.3d.painterly",
        "nara.3d.ink_crease",
        "nara.composite",
    ]
    .map(|name| {
        passes
            .iter()
            .position(|pass| *pass == PassId(name))
            .unwrap()
    });
    assert!(order.windows(2).all(|pair| pair[0] < pair[1]), "{passes:?}");
    change(&mut runner, |world| {
        world
            .get_mut::<InkCreaseSettings3d>(camera)
            .unwrap()
            .depth_weight = 0.0
    });
    for _ in 0..warmup {
        frame(&mut runner);
    }
    let (_, crease_only) = screenshot(&mut runner, image);
    let mut sky_pixels = 0;
    let mut creases = 0;
    let mut silhouettes = 0;
    for ((before, crease), after) in rgba(&painted)
        .iter()
        .zip(rgba(&crease_only))
        .zip(rgba(&inked))
    {
        if difference(before, &sky) <= 3 {
            sky_pixels += 1;
            assert!(
                difference(before, after) <= 3,
                "ink in sky {before:?} -> {after:?}"
            );
        } else {
            creases += usize::from(difference(before, crease) > 12);
            silhouettes += usize::from(difference(crease, after) > 12);
        }
    }
    assert!(
        sky_pixels > 20_000 && creases > 200 && silhouettes > 200,
        "sky {sky_pixels}, creases {creases}, silhouettes {silhouettes}"
    );
    eprintln!(
        "Painted pixels {changed}, protected highlight pixels {highlights}, sky pixels {sky_pixels}, crease pixels {creases}, silhouette pixels {silhouettes}"
    );
}

fn seasonal_lut(gain: [f32; 3], domain: LutDomain) -> ColorGradingLut {
    let side = 16;
    let colors = (0..side * side * side)
        .map(|index| {
            let axes = [index % side, index / side % side, index / (side * side)];
            let [r, g, b] = std::array::from_fn(|axis| {
                let code = axes[axis] as f32 / (side - 1) as f32;
                (code * gain[axis] * 255.0).clamp(0.0, 255.0).round() as u8
            });
            [r, g, b, 255]
        })
        .collect::<Vec<_>>();
    let mut lut = ColorGradingLut::try_new(side, colors).unwrap();
    lut.domain = domain;
    lut
}

#[test]
#[ignore = "requires a native Vulkan adapter"]
fn color_grading_lut_blend_scrubs_and_rotates_resident_pairs() {
    let (mut runner, image, camera) = ochre_workshop();
    let spring = seasonal_lut([1.04, 1.10, 0.82], LutDomain::Srgb);
    let amber = seasonal_lut([1.32, 0.95, 0.49], LutDomain::Srgb);
    let autumn = seasonal_lut([1.12, 0.76, 0.53], LutDomain::Linear);
    let blue = seasonal_lut([0.57, 0.90, 1.30], LutDomain::Linear);
    let set_pair =
        |runner: &mut OffscreenRunner, a: &ColorGradingLut, b: &ColorGradingLut, blend| {
            change(runner, |world| {
                world
                    .entity_mut(camera)
                    .insert(ColorGradingSettings::with_lut_blend(
                        a.clone(),
                        b.clone(),
                        blend,
                    ));
            });
        };
    for _ in 0..5 {
        screenshot(&mut runner, image);
    }
    let pairs = [
        (&spring, &amber),
        (&amber, &autumn),
        (&autumn, &blue),
        (&amber, &blue),
    ];
    for ((a, b), uploads) in pairs.into_iter().zip([2, 1, 1, 0]) {
        set_pair(&mut runner, a, b, 0.0);
        let (output, _) = screenshot(&mut runner, image);
        assert_eq!(output.report.work.issued_texture_write_calls, uploads);
        for _ in 0..3 {
            screenshot(&mut runner, image);
        }
    }
    let mut midpoint = None;
    let mut endpoints = Vec::new();
    // Eight consecutive edits, including a true midpoint and both exact endpoints.
    for (index, blend) in [0.0, 0.15, 0.3, 0.5, 0.6, 0.75, 0.9, 1.0]
        .into_iter()
        .enumerate()
    {
        change(&mut runner, |world| {
            world
                .get_mut::<ColorGradingSettings>(camera)
                .unwrap()
                .lut_blend = blend
        });
        let (output, pixels) = screenshot(&mut runner, image);
        zero_gpu_work(&output);
        match index {
            0 => {
                capture(&pixels, "lut_blend_00.png");
                endpoints.push(pixels);
            }
            3 => {
                capture(&pixels, "lut_blend_50.png");
                midpoint = Some(pixels);
            }
            7 => {
                capture(&pixels, "lut_blend_100.png");
                endpoints.push(pixels);
            }
            _ => {}
        }
    }
    let a = &endpoints[0];
    let b = &endpoints[1];
    let mid = midpoint.unwrap();
    assert!(a.rgb_difference(b) > 500_000);
    for (x, y) in [(20, 20), (225, 160), (455, 310), (320, 360)] {
        let decode = |[r, g, b, a]: [u8; 4]| {
            let c = Color::from_srgb_u8(r, g, b, a);
            Vec3::new(c.r, c.g, c.b)
        };
        let expected = decode(a.at(x, y)).lerp(decode(b.at(x, y)), 0.5);
        assert!(
            decode(mid.at(x, y)).abs_diff_eq(expected, 0.015),
            "nonlinear midpoint at {x}, {y}"
        );
    }
    for (a, b) in pairs.into_iter().cycle().take(8) {
        set_pair(&mut runner, a, b, 0.25);
        let (output, _) = screenshot(&mut runner, image);
        zero_gpu_work(&output);
    }
    eprintln!(
        "Zero GPU creations and LUT uploads across eight blend edits and eight pair rotations"
    );
}

#[test]
fn stylized_camera_settings_validate_ranges_and_fades() {
    let painterly = PainterlySettings3d::default();
    let ink = InkCreaseSettings3d::default();
    assert!(painterly.enabled && painterly.validate().is_ok());
    assert!(ink.enabled && ink.validate().is_ok());
    assert!(
        PainterlySettings3d {
            brush_radius: f32::NAN,
            ..painterly
        }
        .validate()
        .is_err()
    );
    assert!(
        PainterlySettings3d {
            distance_fade_start: 96.0,
            ..painterly
        }
        .validate()
        .is_err()
    );
    assert!(
        InkCreaseSettings3d {
            thickness: 0.4,
            ..ink
        }
        .validate()
        .is_err()
    );
}

#[derive(Default)]
struct RightHalfReactiveFeature {
    pipeline: Option<wgpu::RenderPipeline>,
}

impl nara_render_3d::RenderFeature3d for RightHalfReactiveFeature {
    fn descriptor(&self) -> nara_render_3d::FeatureDescriptor {
        nara_render_3d::FeatureDescriptor {
            flags: nara_render_3d::FeatureFlags::WRITE_REACTIVE_MASK,
            ..nara_render_3d::FeatureDescriptor::new(
                nara_render_3d::RenderFeature3dStage::AfterOpaque,
            )
        }
    }

    fn prepare_surface_output(
        &mut self,
        output: nara_render_3d::FeatureSurfaceOutputs,
        gpu: &mut nara_render_3d::RenderFeature3dPrepare<'_, '_>,
        view: &nara_render_3d::RenderFeature3dView<'_>,
    ) -> Result<(), nara_render_core::gpu::WgpuRenderError> {
        if output != nara_render_3d::FeatureSurfaceOutputs::ReactiveMask {
            return Ok(());
        }
        self.pipeline.get_or_insert_with(|| {
            let shader = gpu
                .device()
                .create_shader_module(wgpu::ShaderModuleDescriptor {
                    label: Some("right_half_reactive_mask"),
                    source: wgpu::ShaderSource::Wgsl(
                        r"
@vertex fn vs_main(@builtin(vertex_index) i: u32) -> @builtin(position) vec4f {
    let vertices = array<vec2f, 6>(
        vec2f(0.0, -1.0), vec2f(1.0, -1.0), vec2f(0.0, 1.0),
        vec2f(0.0, 1.0), vec2f(1.0, -1.0), vec2f(1.0, 1.0),
    );
    return vec4f(vertices[i], 0.5, 1.0);
}
@fragment fn fs_main() -> @location(0) f32 { return 1.0; }
"
                        .into(),
                    ),
                });
            nara_render_core::gpu::RasterPipeline {
                vertex: (&shader, "vs_main"),
                samples: view.sample_count,
                depth: Some(nara_render_core::gpu::depth_state(
                    view.depth_format,
                    false,
                    wgpu::CompareFunction::Always,
                )),
                ..nara_render_core::gpu::RasterPipeline::fullscreen(
                    "right_half_reactive_mask",
                    &shader,
                    "fs_main",
                    &[Some(view.color_format.into())],
                )
            }
            .create(gpu.device())
        });
        Ok(())
    }

    fn draw_surface_output(
        &mut self,
        output: nara_render_3d::FeatureSurfaceOutputs,
        pass: &mut wgpu::RenderPass<'_>,
        _: &nara_render_3d::RenderFeature3dView<'_>,
    ) -> Result<(), nara_render_core::gpu::WgpuRenderError> {
        if output == nara_render_3d::FeatureSurfaceOutputs::ReactiveMask
            && let Some(pipeline) = &self.pipeline
        {
            pass.set_pipeline(pipeline);
            pass.draw(0..6, 0..1);
        }
        Ok(())
    }
}

fn checkerboard_material(invert: bool) -> StandardMaterial {
    let side = 128u32;
    let mut texels = Vec::with_capacity((side * side * 4) as usize);
    for y in 0..side {
        for x in 0..side {
            let bright = ((x + y) % 2 == 0) ^ invert;
            let v = if bright { 235u8 } else { 25u8 };
            texels.extend_from_slice(&[v, v, v, 255]);
        }
    }
    let texture = ImageAsset::new(
        ImageExtent::new(side, side),
        ImageFormat::Rgba8,
        ImageColorSpace::Linear,
        texels,
    )
    .unwrap();
    StandardMaterial::matte(Color::WHITE, 0.9)
        .with_base_color_texture(TextureBinding3d {
            texture: texture.into(),
            sampler: SamplerDescriptor::NEAREST_CLAMP,
            uv_set: TextureUvSet::Uv0,
            uv_transform: UvTransform2d::IDENTITY,
        })
        .unwrap()
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn reactive_mask_attenuates_taa_ghosting_and_protects_painterly_region() {
    use nara_render_3d::Gpu3dPass;
    use nara_render_core::gpu::RenderPassRegistry;

    let mut builder = fixture();
    {
        let world = builder.app_mut().world_mut().unwrap();
        world
            .get_non_send_mut::<RenderPassRegistry>()
            .unwrap()
            .view_pass_mut::<Gpu3dPass>(nara_render_core::ViewPipelineId::RENDER_3D)
            .unwrap()
            .register_feature(RightHalfReactiveFeature::default());
    }
    let world = builder.app_mut().world_mut().unwrap();
    let extent = Extent2d {
        width: 192,
        height: 128,
    };
    let target = image(world, extent);
    let camera = world
        .spawn((
            Camera {
                clear_color: Some(Color::rgb(0.05, 0.05, 0.05)),
                viewport_clear: false,
                ..camera(
                    target,
                    CameraProjection::Orthographic {
                        zoom: 1.0,
                        height: 4.0,
                        near: 0.1,
                        far: 20.0,
                    },
                )
            },
            Transform::from_translation(Vec3::new(0.0, 0.0, 6.0))
                .try_looking_at(Vec3::ZERO, Vec3::Y)
                .unwrap(),
            HdrSettings::linear(),
            TaaSettings {
                enabled: true,
                blend_factor: 0.90,
                variance_gamma: 4.0,
                sharpen_strength: 0.0,
            },
            TemporalJitter3d {
                enabled: true,
                ..Default::default()
            },
            PainterlySettings3d {
                enabled: false,
                ..Default::default()
            },
        ))
        .id();
    world.spawn(AmbientLight {
        intensity: 1.0,
        ..Default::default()
    });
    let wall = world
        .spawn(cuboid(
            Vec3::new(8.0, 5.0, 0.4),
            Vec3::ZERO,
            checkerboard_material(false),
        ))
        .id();
    // Warm the history, then flip immediately before the positive-X Halton phase.
    let mut runner = builder.start().unwrap();
    let jitter = |runner: &OffscreenRunner, output: &RenderFrameOutput| {
        let view = output
            .report
            .presented_packet(RenderFrameTarget::Image(target))
            .unwrap()
            .views()[0]
            .id;
        runner
            .runtime()
            .world()
            .resource::<ViewJitters3d>()
            .get(view)
            .unwrap()
    };
    let phase_count = nara_render_core::temporal_phase_count(extent.width, extent.width);
    let mut sample = frame(&mut runner);
    for _ in 0..phase_count {
        if jitter(&runner, &sample).sample_index == 1 {
            break;
        }
        sample = frame(&mut runner);
    }
    change(&mut runner, |world| {
        *world.get_mut::<StandardMaterial>(wall).unwrap() = checkerboard_material(true);
    });
    let (output, after_flip) = screenshot(&mut runner, target);
    let offset = jitter(&runner, &output).current_pixels;
    assert!(offset.x > 0.0 && offset.x < 0.5, "{offset:?}");
    let next_cycle = |runner: &mut OffscreenRunner| {
        for _ in 0..phase_count - 1 {
            frame(runner);
        }
        let (output, pixels) = screenshot(runner, target);
        assert_eq!(jitter(runner, &output).current_pixels, offset);
        pixels
    };
    change(&mut runner, |world| {
        // A positive weight keeps dejittering active, with a contribution below HDR precision.
        world.get_mut::<TaaSettings>(camera).unwrap().blend_factor = 1e-7;
    });
    let current_only = next_cycle(&mut runner);
    let error = |before: &Pixels, after: &Pixels, x_range: std::ops::Range<u32>| {
        x_range
            .flat_map(|x| (24..104).map(move |y| difference(&before.at(x, y), &after.at(x, y))))
            .sum::<u32>()
    };
    assert!(
        error(&after_flip, &current_only, 24..72) > 5_000,
        "TAA history must affect the non-reactive interior"
    );
    assert_eq!(
        error(&after_flip, &current_only, 120..168),
        0,
        "reactive interior"
    );
    assert_eq!(
        error(&after_flip, &current_only, 95..96),
        0,
        "fractional texel footprint next to the reactive region"
    );
    capture(&after_flip, "taa_reactive_fractional_jitter.png");

    // Now test Painterly protection using a textured wall across both halves and high HDR threshold.
    change(&mut runner, |world| {
        *world.get_mut::<StandardMaterial>(wall).unwrap() =
            painted_wood(Color::rgb(0.45, 0.36, 0.24));
    });
    let raw_wall = next_cycle(&mut runner);
    change(&mut runner, |world| {
        *world.get_mut::<PainterlySettings3d>(camera).unwrap() = PainterlySettings3d {
            enabled: true,
            strength: 1.0,
            brush_radius: 4.5,
            anisotropy: 0.9,
            sharpness: 8.0,
            highlight_threshold: 50.0,
            highlight_protection: 1.0,
            distance_fade_start: 100.0,
            distance_fade_end: 200.0,
        };
    });
    let painterly_wall = next_cycle(&mut runner);
    let left_diff = error(&raw_wall, &painterly_wall, 24..72);
    assert!(
        left_diff > 5_000,
        "non-reactive left half was not smoothed by painterly pass (diff={left_diff})"
    );
    assert_eq!(
        error(&raw_wall, &painterly_wall, 120..168),
        0,
        "reactive right half was altered by painterly pass"
    );
    assert_eq!(
        error(&raw_wall, &painterly_wall, 95..96),
        0,
        "fractional texel footprint next to the reactive region"
    );
    capture(&painterly_wall, "painterly_reactive_fractional_jitter.png");
    // Warm up ring/history bind-group caches and verify 0 steady GPU allocations with both TAA and Painterly enabled.
    change(&mut runner, |world| {
        let mut taa = world.get_mut::<TaaSettings>(camera).unwrap();
        taa.blend_factor = 0.90;
        taa.sharpen_strength = 0.0;
    });
    for _ in 0..5 {
        screenshot(&mut runner, target);
    }
    for _ in 0..4 {
        let (output, _) = screenshot(&mut runner, target);
        zero_gpu_work(&output);
    }
}
