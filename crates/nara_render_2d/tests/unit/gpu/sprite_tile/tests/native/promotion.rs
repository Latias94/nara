use std::{sync::mpsc, thread, time::Instant};

use nara_app::App;
use nara_render_core::{
    RenderFrameBuilder, RenderFrameTarget, RenderImageTargets, RenderPlugin,
    image::ImagePreparePlugin, shader::NativePipelineJob,
};
use nara_render_data::RenderLayers;
use nara_scene::spatial::{SpatialPlugin, Transform2d};

use crate::{
    Camera2d, Camera2dPlugin, material::Material2dBinding, sprite::Sprite,
    sprite_render::SpriteRenderPlugin,
};

use super::*;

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
        Camera2dPlugin,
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
            Camera2d::default()
                .with_target(RenderTarget::Image(image.image()))
                .with_viewport_height(4.0)
                .with_clear_color(Color::BLACK),
            Transform2d::default(),
            layers,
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
                Transform2d::from_xy(x, 0.0),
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
        Transform2d::from_xy(2.0, 0.0),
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
