#[cfg(feature = "shader-reflect")]
use std::{sync::mpsc, thread, time::Instant};

#[cfg(feature = "shader-reflect")]
use nara_app::App;
#[cfg(feature = "shader-reflect")]
use nara_render_core::{
    RenderFrameBuilder, RenderFrameTarget, RenderImageTargets, RenderPlugin,
    image::ImagePreparePlugin, shader::NativePipelineJob,
};
#[cfg(feature = "shader-reflect")]
use nara_render_data::RenderLayers;
#[cfg(feature = "shader-reflect")]
use nara_scene::spatial::{SpatialPlugin, Transform};
#[cfg(feature = "shader-reflect")]
use nara_window::{PrimaryWindowId, Window, WindowId, WindowResolution};

#[cfg(feature = "shader-reflect")]
use crate::{
    Camera, FlatViewPlugin, material::Material2dBinding, sprite::Sprite,
    sprite_render::SpriteRenderPlugin,
};

use super::*;

#[cfg(feature = "shader-reflect")]
#[test]
#[ignore = "requires a native WGPU adapter"]
fn native_material_reload_keeps_previous_draw_on_primary_explicit_window_and_image_targets() {
    let window =
        Window::new("Material reload", WindowResolution::new(8, 4)).with_id(WindowId::new(7));
    let mut library = Material2dLibrary::default();
    let id = "test.2d-material-reload-targets";
    library
        .declare(
            Material2dDeclaration::from_parameters::<Tint>(
                id,
                1,
                AlphaMode::Blend(nara_asset::BlendMode::Straight),
                vec![],
            )
            .unwrap(),
        )
        .unwrap();
    for window_target in [
        Some(RenderTarget::PrimaryWindow),
        Some(RenderTarget::Window(window.id)),
        None,
    ] {
        let mut harness = NativeSceneTest::new();
        harness
            .renderer
            .context()
            .callbacks()
            .set_wake_hook(Some(Arc::new(|| {})));
        let target = window_target.unwrap_or_else(|| harness.logical_target());
        let mut app = App::new();
        app.add_plugins((
            SpatialPlugin,
            RenderPlugin::default(),
            FlatViewPlugin,
            ImagePreparePlugin,
            SpriteRenderPlugin,
        ))
        .unwrap();
        let world = app.world_mut().unwrap();
        world.insert_resource(PrimaryWindowId(window.id));
        world.spawn(window.clone());
        world
            .resource_mut::<RenderImageTargets>()
            .insert(harness.packet_target);
        world.spawn(
            Camera::default()
                .with_target(target)
                .try_with_projection(nara_render_data::CameraProjection::Orthographic {
                    height: 4.0,
                    zoom: 1.0,
                    near: 0.1,
                    far: 1000.0,
                })
                .unwrap()
                .with_clear_color(Color::BLACK),
        );
        let mut images = Assets::default();
        let mut states = AssetStates::default();
        let base = nara_asset::allocate_anonymous_handle().unwrap();
        publish_pixel(
            &mut images,
            &mut states,
            base,
            ImageColorSpace::Linear,
            [255; 4],
        );
        world.insert_resource(images);
        world.insert_resource(states);
        let previous = publish_material(&mut library, id, "sampled * material_parameters.rgba");
        let tint = Tint {
            rgba: Vec4::new(1.0, 0.0, 0.0, 1.0),
        };
        let entity = world
            .spawn((
                Sprite::from_image(base, Vec2::splat(4.0)),
                previous.bind(&tint, BTreeMap::new()).unwrap(),
            ))
            .id();

        let render = |harness: &mut NativeSceneTest, app: &mut App, frame_index, expected| {
            app.update_with_delta(Duration::ZERO).unwrap();
            let world = app.world();
            let views = world.resource::<ExtractedViews>();
            assert!(
                world
                    .resource::<SpriteBatches>()
                    .as_slice()
                    .iter()
                    .any(|batch| batch.material_extension.is_some()),
                "{target:?} frame {frame_index} has no prepared material"
            );
            let mut builder = RenderFrameBuilder::new(harness.source, frame_index, views);
            builder.primary_window(Some(window.id));
            if matches!(target, RenderTarget::Image(_)) {
                builder.add_image(harness.packet_target);
            } else {
                builder.add_window(&window, false);
            }
            let frame = builder.build().unwrap();
            let [packet] = frame.packets() else {
                panic!("expected one target")
            };
            assert_eq!(packet.views()[0].target, target);
            let windows = [(
                window.id,
                RenderTargetView {
                    view: &harness.view,
                    format: NativeSceneTest::FORMAT,
                    extent: harness.packet_target.extent(),
                },
            )];
            let output = harness
                .renderer
                .render_frame(world, &frame, &windows)
                .unwrap();
            assert!(output.report.includes_target(packet.target()));
            let texture = output.images.first().map_or(&harness.target, |(_, image)| {
                image.native_texture().unwrap()
            });
            assert_eq!(
                harness.read_pixels(texture)[2][4],
                expected,
                "{target:?} frame {frame_index} lost its material"
            );
        };
        render(&mut harness, &mut app, 1, RED);

        let replacement =
            publish_material(&mut library, id, "sampled * material_parameters.rgba.brga");
        app.world_mut()
            .unwrap()
            .entity_mut(entity)
            .insert(replacement.bind(&tint, BTreeMap::new()).unwrap());
        harness
            .renderer
            .passes_mut()
            .view_pass_mut::<SpriteTilePass>(nara_render_core::ViewPipelineId::RENDER_2D)
            .unwrap()
            .native
            .get_mut()
            .as_mut()
            .unwrap()
            .pipelines
            .next_custom_shader =
            Some("@vertex fn vs_main() -> @builtin(position) vec4f { return vec4f(0.0); }");
        render(&mut harness, &mut app, 2, RED);
        let diagnostics = app
            .world()
            .resource::<crate::gpu::MaterialDrawDiagnostics2d>()
            .clone();
        let started = Instant::now();
        let mut frame_index = 3;
        loop {
            let failures = diagnostics.take();
            if let [failure] = failures.as_slice() {
                assert_eq!(failure.generation, replacement);
                assert!(matches!(failure.error, WgpuRenderError::Validation(_)));
                break;
            }
            assert!(
                failures.is_empty(),
                "unexpected material failures: {failures:?}"
            );
            assert!(
                started.elapsed() < Duration::from_secs(5),
                "{target:?} shader rejection did not complete"
            );
            thread::sleep(Duration::from_millis(2));
            render(&mut harness, &mut app, frame_index, RED);
            frame_index += 1;
        }
        use nara_render_data::{
            MaterialAnimationTarget, MaterialParameterOverrides, MaterialParameterValue,
        };
        for (channels, expected) in [([0.0, 1.0, 0.0, 1.0], GREEN), ([0.0, 0.0, 1.0, 1.0], BLUE)] {
            let mut fields = MaterialParameterOverrides::default();
            fields
                .set(
                    MaterialAnimationTarget::ShaderParameter("color".into()),
                    MaterialParameterValue::Vec4(channels.into()),
                )
                .unwrap();
            app.world_mut().unwrap().entity_mut(entity).insert(fields);
            render(&mut harness, &mut app, frame_index, expected);
            frame_index += 1;
        }
        app.world_mut()
            .unwrap()
            .entity_mut(entity)
            .remove::<MaterialParameterOverrides>();
        render(&mut harness, &mut app, frame_index, RED);
    }
}

#[cfg(feature = "shader-reflect")]
#[test]
#[ignore = "requires a native Vulkan adapter"]
fn native_rejected_material_pipeline_keeps_each_draws_bindings_and_submits_its_sibling() {
    let mut descriptor = wgpu::InstanceDescriptor::new_without_display_handle_from_env();
    descriptor.backends = wgpu::Backends::VULKAN;
    let gpu = GpuContext::request(wgpu::Instance::new(descriptor), None).unwrap();
    gpu.callbacks().set_wake_hook(Some(Arc::new(|| {})));
    let mut harness = NativeSceneTest::with_context(gpu);
    let sibling = RenderImagePacket::new(
        RenderImage2d::allocate_handle().unwrap(),
        harness.packet_target.extent(),
    )
    .unwrap();
    let mut app = App::new();
    app.add_plugins((
        SpatialPlugin,
        RenderPlugin::default(),
        FlatViewPlugin,
        ImagePreparePlugin,
        SpriteRenderPlugin,
    ))
    .unwrap();
    let world = app.world_mut().unwrap();
    for (image, layers) in [
        (harness.packet_target, RenderLayers::DEFAULT),
        (sibling, RenderLayers::layer(1)),
    ] {
        world.resource_mut::<RenderImageTargets>().insert(image);
        world.spawn((
            Camera::default()
                .with_target(RenderTarget::Image(image.image()))
                .try_with_projection(nara_render_data::CameraProjection::Orthographic {
                    height: 4.0,
                    zoom: 1.0,
                    near: 0.1,
                    far: 1000.0,
                })
                .unwrap()
                .with_clear_color(Color::BLACK)
                .with_render_layers(layers),
            Transform::default(),
        ));
    }
    world.spawn((
        Sprite::from_color(Vec2::splat(4.0), Color::rgb(0.0, 0.0, 1.0)),
        RenderLayers::layer(1),
    ));

    let mut images = Assets::default();
    let mut states = AssetStates::default();
    let base = nara_asset::allocate_anonymous_handle().unwrap();
    let palette = nara_asset::allocate_anonymous_handle().unwrap();
    for (handle, color) in [(base, [255; 4]), (palette, [255, 255, 0, 255])] {
        publish_pixel(
            &mut images,
            &mut states,
            handle,
            ImageColorSpace::Linear,
            color,
        );
    }
    world.insert_resource(images);
    world.insert_resource(states);

    let mut library = Material2dLibrary::default();
    let id = "test.2d-pipeline-promotion";
    library
        .declare(
            Material2dDeclaration::from_parameters::<Tint>(
                id,
                1,
                AlphaMode::Blend(nara_asset::BlendMode::Straight),
                vec![MaterialTextureDeclaration::new("palette", "palette_image", 1).unwrap()],
            )
            .unwrap(),
        )
        .unwrap();
    let binding = |generation: &Material2dGeneration, rgba| {
        generation
            .bind(
                &Tint { rgba },
                BTreeMap::from([("palette".into(), nara_asset::TextureRef::handle(palette))]),
            )
            .unwrap()
    };
    let previous = publish_material(
        &mut library,
        id,
        "vec4f(sampled.rgb * textureLoad(palette_image, vec2i(0), 0).rgb * material_parameters.rgba.rgb, 1.0)",
    );
    let [left, right] = [
        (-2.0, Vec4::new(1.0, 0.0, 0.0, 1.0)),
        (2.0, Vec4::new(0.0, 1.0, 0.0, 1.0)),
    ]
    .map(|(x, rgba)| {
        world
            .spawn((
                Sprite::from_image(base, Vec2::splat(4.0)),
                Transform::from_xy(x, 0.0),
                binding(&previous, rgba),
            ))
            .id()
    });

    let render = |harness: &mut NativeSceneTest, app: &mut App, index, batch_sizes: &[usize]| {
        app.update_with_delta(Duration::ZERO).unwrap();
        let world = app.world();
        let logical_target = harness.logical_target();
        let instance_counts: Vec<_> = world
            .resource::<SpriteBatches>()
            .as_slice()
            .iter()
            .filter(|batch| batch.target == logical_target)
            .map(|batch| batch.instances.len())
            .collect();
        assert_eq!(instance_counts.as_slice(), batch_sizes);
        let mut views = ExtractedViews::default();
        for mut view in world
            .resource::<ExtractedViews>()
            .as_slice()
            .iter()
            .copied()
        {
            if index == 2 && view.target == logical_target {
                view.mapping = nara_render_core::ViewMapping2d::orthographic(
                    nara_core::Mat3::from_translation(Vec2::new(0.125, 0.0)),
                    4.0,
                    view.viewport,
                )
                .unwrap()
                .into();
            }
            views.push(view);
        }
        let mut builder = RenderFrameBuilder::new(harness.source, index, &views);
        builder.add_image(sibling);
        builder.add_image(harness.packet_target);
        builder.add_dependency(nara_render_core::RenderTargetDependency {
            producer: sibling.image(),
            consumer: logical_target,
        });
        let frame = builder.build().unwrap();
        let output = harness.renderer.render_frame(world, &frame, &[]).unwrap();
        let pixels = |target: RenderImagePacket| {
            assert!(
                output
                    .report
                    .includes_target(RenderFrameTarget::Image(target))
            );
            let (_, image) = output
                .images
                .iter()
                .find(|(packet, _)| *packet == target)
                .unwrap();
            harness.read_pixels(image.native_texture().unwrap())
        };
        assert_pixel(pixels(sibling)[2][3], BLUE);
        let row = pixels(harness.packet_target)[2];
        harness.renderer.check_errors().unwrap();
        [row[1], row[6]]
    };
    assert_eq!(render(&mut harness, &mut app, 1, &[1, 1]), [RED, GREEN]);

    let rejected = publish_material(
        &mut library,
        id,
        "vec4f((sampled.rgb * textureLoad(palette_image, vec2i(0), 0).rgb * material_parameters.rgba.rgb).brg, 1.0)",
    );
    let world = app.world_mut().unwrap();
    let mut images = world.remove_resource::<Assets<ImageAsset>>().unwrap();
    let mut states = world.remove_resource::<AssetStates>().unwrap();
    for handle in [base, palette] {
        publish_pixel(
            &mut images,
            &mut states,
            handle,
            ImageColorSpace::Linear,
            BLUE,
        );
    }
    world.insert_resource(images);
    world.insert_resource(states);
    let new_values = Vec4::new(0.0, 0.0, 1.0, 1.0);
    world
        .entity_mut(left)
        .insert(binding(&rejected, new_values));
    world
        .entity_mut(right)
        .insert(binding(&rejected, new_values));
    harness
        .renderer
        .passes_mut()
        .view_pass_mut::<SpriteTilePass>(nara_render_core::ViewPipelineId::RENDER_2D)
        .unwrap()
        .native
        .get_mut()
        .as_mut()
        .unwrap()
        .pipelines
        .next_custom_shader =
        Some("@vertex fn vs_main() -> @builtin(position) vec4f { return vec4f(0.0); }");
    let hold_compiler = || {
        let (release, wait) = mpsc::channel::<()>();
        let job = NativePipelineJob::start(move || {
            let _ = wait.recv();
            Ok(())
        })
        .unwrap();
        (release, job)
    };
    let wait_for_redraw = |harness: &NativeSceneTest| {
        let deadline = Instant::now() + Duration::from_secs(10);
        while !harness.renderer.context().callbacks().take_redraw_request() {
            assert!(
                Instant::now() < deadline,
                "pipeline compilation did not wake redraw"
            );
            thread::sleep(Duration::from_millis(2));
        }
    };
    let (release, _blocker) = hold_compiler();
    // One replacement batch must keep both previous bindings while compilation is queued.
    assert_eq!(render(&mut harness, &mut app, 2, &[2]), [RED, GREEN]);
    let diagnostics = app
        .world()
        .resource::<crate::gpu::MaterialDrawDiagnostics2d>()
        .clone();
    assert!(diagnostics.take().is_empty());
    let _ = harness.renderer.context().callbacks().take_redraw_request();
    drop(release);
    wait_for_redraw(&harness);
    // The backend rejects the missing fragment entry point. The last-good draws still submit.
    assert_eq!(render(&mut harness, &mut app, 3, &[2]), [RED, GREEN]);
    let [failure] = diagnostics
        .take()
        .try_into()
        .expect("one rejected generation");
    let failure: crate::gpu::MaterialDrawDiagnostic2d = failure;
    assert_eq!(failure.stage, crate::gpu::MaterialDrawStage2d::Pipeline);
    assert!(matches!(failure.error, WgpuRenderError::Validation(_)));
    assert_eq!(failure.generation, rejected);
    let identical = Material2dGeneration::from_shader_source(
        rejected.declaration().clone(),
        rejected.shader().user_source(),
    )
    .unwrap();
    assert_ne!(rejected, identical);
    let world = app.world_mut().unwrap();
    world
        .entity_mut(left)
        .insert(binding(&identical, new_values));
    world.entity_mut(right).remove::<Material2dBinding>();
    assert_eq!(render(&mut harness, &mut app, 4, &[1, 1]), [RED, BLUE]);
    assert!(diagnostics.take().is_empty());

    let recovered = publish_material(
        &mut library,
        id,
        "vec4f((sampled.rgb * textureLoad(palette_image, vec2i(0), 0).rgb * material_parameters.rgba.rgb).gbr, 1.0)",
    );
    app.world_mut()
        .unwrap()
        .entity_mut(left)
        .insert(binding(&recovered, new_values));
    let (release, _blocker) = hold_compiler();
    assert_eq!(render(&mut harness, &mut app, 5, &[1, 1]), [RED, BLUE]);
    let _ = harness.renderer.context().callbacks().take_redraw_request();
    drop(release);
    wait_for_redraw(&harness);
    assert_eq!(render(&mut harness, &mut app, 6, &[1, 1]), [GREEN, BLUE]);

    // A first-use candidate with an invalid base image cannot bind the stock fallback either.
    let world = app.world_mut().unwrap();
    let oversized = nara_asset::allocate_anonymous_handle().unwrap();
    let mut images = world.remove_resource::<Assets<ImageAsset>>().unwrap();
    let mut states = world.remove_resource::<AssetStates>().unwrap();
    let width = harness
        .renderer
        .context()
        .device()
        .limits()
        .max_texture_dimension_2d
        + 1;
    let image = ImageAsset::new(
        ImageExtent::new(width, 1),
        ImageFormat::Rgba8,
        ImageColorSpace::Linear,
        vec![255; width as usize * 4],
    )
    .unwrap();
    images
        .commit_loaded(oversized, image, &mut states, &mut AssetEvents::default())
        .unwrap();
    world.insert_resource(images);
    world.insert_resource(states);
    world.spawn((
        Sprite::from_image(oversized, Vec2::splat(4.0)).with_layer(1),
        Transform::from_xy(2.0, 0.0),
        binding(&recovered, Vec4::ONE),
    ));
    assert_eq!(render(&mut harness, &mut app, 7, &[1, 1, 1]), [GREEN, BLUE]);
    let [failure]: [_; 1] = diagnostics
        .take()
        .try_into()
        .expect("one base image failure");
    assert_eq!(failure.stage, crate::gpu::MaterialDrawStage2d::BaseTexture);
    assert!(matches!(failure.error, WgpuRenderError::Capacity(_)));
}

#[cfg(feature = "shader-reflect")]
fn masked_candidate() -> Arc<PreparedMaterial2d> {
    let declaration = Material2dDeclaration::from_parameters::<Tint>(
        "test.overflow",
        1,
        AlphaMode::Mask { cutoff: 0.5 },
        vec![],
    )
    .unwrap();
    let generation = Material2dGeneration::from_shader_source(
        declaration,
        &tint_shader("material_parameters.rgba"),
    )
    .unwrap();
    Arc::new(PreparedMaterial2d {
        binding: generation
            .bind(
                &Tint {
                    rgba: Vec4::new(0.0, 1.0, 0.0, 1.0),
                },
                BTreeMap::new(),
            )
            .unwrap(),
        textures: Vec::new(),
    })
}

pub(super) fn scene(harness: &mut NativeSceneTest) -> &mut NativeScene {
    harness
        .renderer
        .passes_mut()
        .view_pass_mut::<SpriteTilePass>(nara_render_core::ViewPipelineId::RENDER_2D)
        .unwrap()
        .native
        .get_mut()
        .as_mut()
        .unwrap()
}

#[cfg(feature = "shader-reflect")]
#[test]
#[ignore = "requires a native Vulkan adapter"]
fn custom_pipeline_513_renders_across_views_and_recovers_residency() {
    let mut harness = NativeSceneTest::new();
    let views = [
        view(
            harness.logical_target(),
            0,
            0,
            ViewLoadOp::Clear(Color::BLACK),
        ),
        view(harness.logical_target(), 1, 4, ViewLoadOp::Load),
    ];
    let material = masked_candidate();
    let batches: Vec<_> = (0..513)
        .map(|i| {
            let v = usize::from(i == 512);
            let mut draw = batch(&views[v], v, Color::rgb(1.0, 0.0, 0.0), None);
            draw.material.alpha_mode = AlphaMode::Mask {
                cutoff: i as f32 / 1024.0,
            };
            draw.material_extension = Some(material.clone());
            draw
        })
        .collect();
    for round in 0..3 {
        let frame = harness.input(&views, batches.clone());
        let (pixels, work) = harness.draw(&frame);
        assert_eq!(pixels, [[GREEN; 4]; 2]);
        let counts = scene(&mut harness).pipelines.counts();
        assert_eq!(&counts[2..], &[512, 1]);
        if round > 0 {
            assert_eq!(work.created_pipeline_calls, 0);
        }
    }
    // Remove the first key while keeping the last owner in the second view.
    for round in 0..2 {
        let frame = harness.input(&views, batches[1..].to_vec());
        let (pixels, work) = harness.draw(&frame);
        assert_eq!(pixels, [[GREEN; 4]; 2]);
        let counts = scene(&mut harness).pipelines.counts();
        assert_eq!(&counts[2..], &[512 - round, 1]);
        assert_eq!(work.created_pipeline_calls, 0);
    }
    // Once the overflow key is idle for a complete frame it leaves the cache.
    for _ in 0..2 {
        let frame = harness.input(&views, batches[1..512].to_vec());
        harness.draw(&frame);
    }
    assert_eq!(&scene(&mut harness).pipelines.counts()[2..], &[511, 0]);
}

#[test]
#[ignore = "requires a native Vulkan adapter"]
fn stock_pipeline_513_is_created_once_per_submission() {
    let mut harness = NativeSceneTest::new();
    let first = view(
        harness.logical_target(),
        0,
        0,
        ViewLoadOp::Clear(Color::BLACK),
    );
    let mut draws: Vec<_> = (0..513)
        .map(|i| {
            let mut draw = batch(&first, 0, Color::rgb(1.0, 0.0, 0.0), None);
            draw.material.alpha_mode = AlphaMode::Mask {
                cutoff: i as f32 / 1024.0,
            };
            draw
        })
        .collect();
    draws.extend(std::iter::repeat_n(draws[512].clone(), 32));
    for round in 0..3 {
        let input = harness.input(&[first], draws.clone());
        let (pixels, work) = harness.draw(&input);
        assert_eq!(pixels[0], [RED; 4]);
        assert_eq!(&scene(&mut harness).pipelines.counts()[..2], &[512, 0]);
        if round > 0 {
            assert_eq!(work.created_pipeline_calls, 1);
        }
    }
}

#[cfg(feature = "shader-reflect")]
#[test]
#[ignore = "requires a native Vulkan adapter"]
fn mask_promotion_replaces_only_the_same_owners_raster_slot() {
    let mut harness = NativeSceneTest::new();
    let first = view(
        harness.logical_target(),
        0,
        0,
        ViewLoadOp::Clear(Color::BLACK),
    );
    let material = masked_candidate();
    for i in 1..12 {
        let mut draw = batch(&first, 0, Color::WHITE, None);
        draw.material_extension = Some(material.clone());
        let mut other = draw.clone();
        other.material.alpha_mode = AlphaMode::Mask { cutoff: 0.75 };
        draw.material.alpha_mode = AlphaMode::Mask {
            cutoff: i as f32 / 32.0,
        };
        let input = harness.input(&[first], vec![draw, other]);
        assert_eq!(harness.draw(&input).0[0], [GREEN; 4]);
        assert_eq!(scene(&mut harness).materials.len(), 2);
    }
}

#[cfg(feature = "shader-reflect")]
#[test]
#[ignore = "requires a native Vulkan adapter"]
fn capacity_diagnostics_are_bounded_and_reset_after_admission() {
    let harness = NativeSceneTest::new();
    let epoch = harness.renderer.context().epoch();
    let material = masked_candidate();
    let generation = material.binding.generation();
    let diagnostics = MaterialDrawDiagnostics2d::default();
    let reject = |i, frame| {
        let alpha = AlphaMode::Mask {
            cutoff: i as f32 / 1024.0,
        };
        let format = NativeSceneTest::FORMAT;
        let draw = DrawPipelineKey::new((format, false, false), alpha, Projection::Clip, false);
        let key = pipeline::CustomPipelineKey::new(draw, generation);
        diagnostics.push(
            key,
            frame,
            MaterialDrawDiagnostic2d {
                epoch,
                generation: generation.clone(),
                error: WgpuRenderError::Capacity("test"),
                stage: MaterialDrawStage2d::Pipeline,
                format,
                alpha,
                mixed: false,
            },
        );
        key
    };
    let key = reject(0, 1);
    for _ in 0..1024 {
        reject(0, 1);
    }
    assert_eq!(diagnostics.take().len(), 1);
    reject(0, 2);
    assert!(diagnostics.take().is_empty());
    diagnostics.admitted((epoch, key, MaterialDrawStage2d::Pipeline));
    for i in 0..300 {
        reject(i, 3);
    }
    assert_eq!(diagnostics.dropped(), 44);
    diagnostics.admitted((epoch, key, MaterialDrawStage2d::Pipeline));
    assert_eq!(diagnostics.take().len(), 255);
    reject(0, 4);
    assert_eq!(diagnostics.take().len(), 1);
    reject(300, 6);
    assert_eq!(diagnostics.take().len(), 1);
    assert_eq!(diagnostics.dropped(), 44);
    for i in 0..256 {
        reject(i, 7);
    }
    assert_eq!(diagnostics.dropped(), 45);
    // A repeated key stays active. A new key sweeps the other 255 unread entries.
    reject(300, 10);
    assert_eq!(diagnostics.dropped(), 45);
    reject(301, 10);
    assert_eq!(diagnostics.dropped(), 300);
    assert_eq!(diagnostics.take().len(), 1);
}
