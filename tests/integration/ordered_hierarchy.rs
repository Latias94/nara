use std::{
    sync::{Arc, mpsc},
    time::Duration,
};

use nara::{
    app::App,
    asset::{
        AssetPlugin,
        image::{ImageAsset, ImageColorSpace, ImageExtent, ImageFormat},
    },
    core::Mat3,
    ecs::{Entity, World},
    input::InputPlugin,
    render_core::{
        ClearColor, Color, Extent2d, ExtractedView, ExtractedViews, RenderFrameBuilder,
        RenderFramePacket, RenderFrameSourceGeneration, RenderImage2d, RenderImagePacket,
        RenderTarget, RenderViewId, ViewLoadOp, ViewMapping2d, ViewportRect,
        build_image_render_frame_packet,
        gpu::{
            BloomSettings, GpuContext, RenderFrameOutput, RenderInput, RenderTargetView, Renderer,
            WgpuNativeWorkStats, WgpuRenderError, post_process::BloomMode, wgpu,
        },
    },
    ui::{
        Ui, UiDocument, UiFrameWork, UiPlugin, UiPresentation, UiSurfaceMode,
        core::{TextureResolution, text::Blob},
        data::{UiBlueprint, UiValue, asset::AssetUri, parse_blueprint},
    },
    window::{Window, WindowId, WindowResolution, WindowSafeAreaInsets},
};

const SIZE: u32 = 64;
const ROW_BYTES: u32 = SIZE * 4;
const EXTENT: Extent2d = Extent2d {
    width: SIZE,
    height: SIZE,
};
const TEXTURE_SIZE: wgpu::Extent3d = wgpu::Extent3d {
    width: SIZE,
    height: SIZE,
    depth_or_array_layers: 1,
};
const BLUE: Color = Color::rgb(0.0, 0.0, 1.0);
const BLUE_PIXEL: [u8; 4] = [0, 0, 255, 255];
const ATLAS: &str = "atlas.png";
const FALLBACK_FONT: &[u8] = include!("builtin_schema_round_trip_font.rs");

const ORDERED_HUD: &str = r##"@fret(1)

extern caption: String

export component Hud() {
    stack(inset_start: 8px, inset_top: 8px, w: 24px, h: 24px, overflow: .clip) {
        frame(inset_start: 0px, inset_top: 0px, w: 32px, h: 32px, bg: #ff000080)
        frame(inset_start: 8px, inset_top: 8px, w: 32px, h: 32px, bg: #00ff0080, radius: 6px)
        sprite(inset_start: 2px, inset_top: 12px, w: 4px, h: 20px, texture: asset("atlas.png"))
    }
    text(
        caption,
        inset_start: 6px,
        inset_top: 35px,
        w: 54px,
        h: 24px,
        font_size: 16px,
        color: #ffffff,
    )
}"##;

#[test]
#[ignore = "requires a native WGPU adapter"]
fn hud_preserves_sibling_order_clip_and_alpha_over_the_scene() {
    let mut app = App::new();
    app.add_plugins((AssetPlugin, InputPlugin, UiPlugin))
        .unwrap();
    let world = app.world_mut().unwrap();
    world.insert_resource(ClearColor(BLUE));
    let window = test_window(WindowId::PRIMARY);
    let secondary = test_window(WindowId::new(2));
    let (hud, other) = {
        let mut ui = world.non_send_mut::<Ui>();
        (
            ui.mount(ordered_hud(), screen(RenderTarget::PrimaryWindow)),
            ui.mount(ordered_hud(), screen(RenderTarget::Window(secondary.id))),
        )
    };

    let source = RenderFrameSourceGeneration::try_acquire().unwrap();
    let context = gpu();
    let mut renderer = Renderer::new(context.clone());
    renderer.adopt_passes(world).unwrap();
    let format = wgpu::TextureFormat::Rgba8Unorm;
    let target = context.device().create_texture(&wgpu::TextureDescriptor {
        label: Some("ordered Fret HUD"),
        size: TEXTURE_SIZE,
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format,
        usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
        view_formats: &[],
        texture_binding_view_dimension: None,
    });
    let attachment = target.create_view(&Default::default());
    let view = RenderTargetView {
        view: &attachment,
        format,
        extent: EXTENT,
    };
    let frame = RenderInput::capture(world, window_packet(source, 1, &window));
    assert!(frame.packet().views().is_empty());
    let cold = renderer.render_to_view(world, &frame, view).unwrap();
    assert_eq!(cold.work.issued_texture_write_calls, 1);

    let ui = world.non_send::<Ui>();
    let work = ui.work(hud).unwrap();
    assert_eq!(work.glyphs, 2);
    assert!(work.instance_upload_bytes > 0);
    assert!(work.atlas_upload_bytes > 0);
    assert_eq!(ui.work(other), Some(UiFrameWork::default()));
    assert_eq!(ui.presentation(hud), None);
    let initial_key = {
        let document = ui.document(hud).unwrap();
        let list = document.draw_list();
        let [latin, fallback] = list.glyphs() else {
            panic!("expected two glyphs")
        };
        assert_ne!(fallback.key.glyph_id, 0);
        assert_ne!(latin.key.font_id, fallback.key.font_id);
        assert_eq!(
            document.font(fallback.key.font_id).unwrap().data(),
            FALLBACK_FONT
        );
        list.cache_key()
    };
    renderer
        .passes_mut()
        .on_presented(
            world,
            cold.presented_packet(frame.packet().target()).unwrap(),
        )
        .unwrap();
    assert_eq!(
        world.non_send::<Ui>().presentation(hud),
        Some(UiPresentation {
            window: window.id,
            frame_index: 1,
            work
        })
    );

    let pixels = readback(&context, &target);
    for (x, y) in [(1, 1), (33, 24), (12, 33)] {
        assert_eq!(pixel(&pixels, x, y), BLUE_PIXEL);
    }
    for (x, y) in [(12, 12), (16, 16)] {
        assert_near(pixel(&pixels, x, y), [128, 0, 128, 255]);
    }
    for (x, y) in [(24, 24), (12, 24)] {
        assert_near(pixel(&pixels, x, y), [64, 128, 64, 255]);
    }
    for columns in [6..16, 19..40] {
        assert!((35..59).any(|y| columns.clone().any(|x| pixel(&pixels, x, y)[0] > 128)));
    }

    for index in 2..=9 {
        let frame = RenderInput::capture(world, window_packet(source, index, &window));
        let warm = renderer.render_to_view(world, &frame, view).unwrap();
        let ui = world.non_send::<Ui>();
        assert_idle(warm.work, ui.work(hud).unwrap());
        assert_eq!(
            ui.document(hud).unwrap().draw_list().cache_key(),
            initial_key
        );
        assert_eq!(readback(&context, &target), pixels);
    }

    {
        let mut ui = world.non_send_mut::<Ui>();
        let mut document = ui.document_mut(hud).unwrap();
        set_value(&mut document, "caption", UiValue::Str("Go航".into()));
    }
    let frame = RenderInput::capture(world, window_packet(source, 10, &window));
    let changed = renderer.render_to_view(world, &frame, view).unwrap();
    let ui = world.non_send::<Ui>();
    assert_eq!(changed.work.created_texture_calls, 0);
    assert_eq!(changed.work.issued_texture_write_calls, 0);
    assert!(ui.work(hud).unwrap().atlas_upload_bytes > 0);
    assert_ne!(
        ui.document(hud).unwrap().draw_list().cache_key(),
        initial_key
    );
    let updated = readback(&context, &target);
    assert_ne!(updated, pixels);
    let mut fresh = Renderer::new(context.clone());
    ui.install_overlays(fresh.passes_mut()).unwrap();
    fresh.render_to_view(world, &frame, view).unwrap();
    assert_eq!(readback(&context, &target), updated);
    fresh.check_errors().unwrap();

    {
        let mut ui = world.non_send_mut::<Ui>();
        let mut document = ui.document_mut(hud).unwrap();
        // Fret omits pending textures (ID zero). Reference an unregistered GPU
        // texture to exercise the rejected submission path.
        let missing = "missing.png";
        assert!(document.data_mut().set_texture_resolution(
            &AssetUri::new(missing).unwrap(),
            TextureResolution::Ready(nara::ui::render::TextureId(2)),
        ));
        document
            .patch(image_blueprint(
                &ORDERED_HUD.replace(ATLAS, missing),
                missing,
            ))
            .unwrap();
    }
    let missing = RenderInput::capture(world, window_packet(source, 11, &window));
    assert!(matches!(
        renderer.render_to_view(world, &missing, view),
        Err(WgpuRenderError::Validation(_))
    ));
    assert_eq!(world.non_send::<Ui>().presentation(hud), None);
    assert_eq!(readback(&context, &target), updated);

    let image = image_packet();
    let direct = RenderInput::capture(
        world,
        image_frame(source, 12, image, BLUE, Entity::PLACEHOLDER),
    );
    let (output, _) = renderer.render_to_image(world, &direct).unwrap();
    assert!(
        readback(&context, output.native_texture().unwrap())
            .as_chunks::<4>()
            .0
            .iter()
            .all(|rgba| *rgba == BLUE_PIXEL)
    );
    drop(output);
    assert_eq!(
        world.non_send::<Ui>().work(other),
        Some(UiFrameWork::default())
    );

    world
        .non_send_mut::<Ui>()
        .set_surface(other, UiSurfaceMode::Offscreen(image.image()));
    let (output, _) = renderer.render_to_image(world, &direct).unwrap();
    assert_eq!(
        world.non_send::<Ui>().work(other).unwrap().glyphs,
        work.glyphs
    );
    let srgb = readback(&context, output.native_texture().unwrap());
    assert_near(pixel(&srgb, 24, 24), [137, 188, 137, 255]);
    drop(output);

    world
        .non_send_mut::<Ui>()
        .set_surface(other, screen(RenderTarget::Window(secondary.id)));
    let adapted = window_packet(source, 13, &secondary)
        .with_image_target(image)
        .unwrap();
    let (output, _) = renderer
        .render_to_image(world, &RenderInput::capture(world, adapted))
        .unwrap();
    assert_eq!(readback(&context, output.native_texture().unwrap()), srgb);
    assert_eq!(world.non_send::<Ui>().presentation(other), None);
    renderer.check_errors().unwrap();
}

fn ordered_hud() -> UiDocument {
    let mut document = UiDocument::new(image_blueprint(ORDERED_HUD, ATLAS), "Hud").unwrap();
    document.register_font(Blob::new(Arc::new(FALLBACK_FONT)));
    set_value(&mut document, "caption", UiValue::Str("A航".into()));
    bind_atlas(
        &mut document,
        1,
        ImageColorSpace::Srgb,
        vec![0, 255, 0, 128],
    );
    document
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn window_safe_area_preserves_physical_insets_at_double_dpi() {
    let mut app = App::new();
    app.add_plugins((AssetPlugin, InputPlugin, UiPlugin))
        .unwrap();
    let world = app.world_mut().unwrap();
    world.insert_resource(ClearColor(BLUE));
    let mut window = test_window(WindowId::PRIMARY);
    window.resolution = window
        .resolution
        .with_scale_factor(2.0)
        .with_safe_area_insets(WindowSafeAreaInsets::new(12.0, 18.0, 4.0, 8.0).unwrap());
    let hud = world.non_send_mut::<Ui>().mount(
        document(
            r##"@fret(1)

export component Hud() {
    frame(key: "marker", w: 8px, h: 6px, bg: #ffff00)
}"##,
        ),
        screen(RenderTarget::PrimaryWindow),
    );
    let context = gpu();
    let mut renderer = Renderer::new(context.clone());
    renderer.adopt_passes(world).unwrap();
    let format = wgpu::TextureFormat::Rgba8Unorm;
    let target = context.device().create_texture(&wgpu::TextureDescriptor {
        label: Some("Fret window safe area"),
        size: TEXTURE_SIZE,
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format,
        usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
        view_formats: &[],
        texture_binding_view_dimension: None,
    });
    let attachment = target.create_view(&Default::default());
    let view = RenderTargetView {
        view: &attachment,
        format,
        extent: EXTENT,
    };
    let source = RenderFrameSourceGeneration::try_acquire().unwrap();
    let frame = RenderInput::capture(world, window_packet(source, 1, &window));
    let report = renderer.render_to_view(world, &frame, view).unwrap();
    renderer
        .passes_mut()
        .on_presented(
            world,
            report.presented_packet(frame.packet().target()).unwrap(),
        )
        .unwrap();

    let ui = world.non_send::<Ui>();
    let hud = ui.document(hud).unwrap();
    let root = hud.root();
    let [_, _, padding, content] = hud.tree().box_model(root).unwrap().rects();
    assert_eq!(
        [
            content.x - padding.x,
            content.y - padding.y,
            padding.x + padding.width - content.x - content.width,
            padding.y + padding.height - content.y - content.height,
        ],
        [6.0, 9.0, 2.0, 4.0]
    );
    let hit = hud.tree().hit_test(root, [7.0, 10.0]).unwrap();
    assert_eq!(hud.tree().key(hit), Some("marker"));
    assert_eq!(hud.tree().hit_test(root, [5.5, 10.0]), None);

    let pixels = readback(&context, &target);
    for (x, y) in [(12, 18), (27, 29)] {
        assert_eq!(pixel(&pixels, x, y), [255, 255, 0, 255]);
    }
    for (x, y) in [(11, 18), (12, 17), (28, 29), (27, 30)] {
        assert_eq!(pixel(&pixels, x, y), BLUE_PIXEL);
    }
    renderer.check_errors().unwrap();
}

#[cfg(all(
    feature = "dev-agent",
    feature = "presentation-2d",
    any(target_os = "linux", target_os = "macos", windows)
))]
#[path = "ordered_hierarchy/offscreen_session.rs"]
mod offscreen_session;

const SLICED_HUD: &str = r#"@fret(1)

export component Hud() {
    nine_slice(
        inset_start: 4px,
        inset_top: 4px,
        w: 22px,
        h: 20px,
        texture: asset("atlas.png"),
        uv: (0.25, 0.25, 0.625, 0.625),
        nine_slice: (2px, 2px, 2px, 2px),
    )
    nine_slice(
        inset_start: 31px,
        inset_top: 4px,
        w: 2px,
        h: 2px,
        texture: asset("atlas.png"),
        uv: (0.25, 0.25, 0.625, 0.625),
        nine_slice: (2px, 2px, 2px, 2px),
    )
    sprite(
        inset_start: -4px,
        inset_top: 32px,
        w: 6px,
        h: 6px,
        texture: asset("atlas.png"),
        uv: (0.25, 0.25, 0.625, 0.625),
    )
}"#;

#[test]
#[ignore = "requires a native WGPU adapter"]
fn hud_nine_slice_samples_atlas_patches_and_collapses_small_targets() {
    let colors = [
        [[255, 0, 0, 255], [0, 0, 0, 255], [0, 255, 0, 255]],
        [[255, 255, 255, 255], [255, 255, 0, 255], [0, 255, 255, 255]],
        [[255, 0, 255, 255], [0, 255, 0, 255], [255, 255, 255, 255]],
    ];
    let alternate = colors.map(|row| row.map(|[r, g, b, a]| [255 - r, 255 - g, 255 - b, a]));
    let targets = [image_packet(), image_packet()];
    let mut ui = Ui::default();
    let surfaces: [_; 2] = std::array::from_fn(|index| {
        ui.mount(
            sliced_hud([colors, alternate][index]),
            UiSurfaceMode::Offscreen(targets[index].image()),
        )
    });
    let mut world = World::new();
    world.insert_resource(ClearColor(BLUE));
    let source = RenderFrameSourceGeneration::try_acquire().unwrap();
    let batch = |index| {
        let views = ExtractedViews::default();
        let mut builder = RenderFrameBuilder::new(source, index, &views);
        for target in targets {
            builder.add_image(target);
        }
        builder.build().unwrap()
    };
    let context = gpu();
    let mut renderer = Renderer::new(context.clone());
    ui.install_overlays(renderer.passes_mut()).unwrap();

    // Both documents use the same atlas URI with different pixels in a single submission.
    let cold = renderer.render_frame(&world, &batch(1), &[]).unwrap();
    assert_eq!(cold.images.len(), 2);
    assert_eq!(cold.report.work.issued_texture_write_calls, 2);
    let read_target = |output: &RenderFrameOutput, target| {
        let (_, image) = output
            .images
            .iter()
            .find(|(packet, _)| *packet == target)
            .unwrap();
        readback(&context, image.native_texture().unwrap())
    };
    let baseline = targets.map(|target| read_target(&cold, target));
    for (pixels, colors) in baseline.iter().zip([colors, alternate]) {
        for (row, y) in [4, 13, 23].into_iter().enumerate() {
            for (column, x) in [5, 14, 25].into_iter().enumerate() {
                assert_near(pixel(pixels, x, y), colors[row][column]);
            }
        }
        for (x, y, row, column) in [(31, 4, 0, 0), (32, 4, 0, 2), (31, 5, 2, 0), (32, 5, 2, 2)] {
            assert_near(pixel(pixels, x, y), colors[row][column]);
        }
        assert_eq!(pixel(pixels, 33, 5), BLUE_PIXEL);
        assert_near(pixel(pixels, 0, 34), colors[1][2]);
        assert_near(pixel(pixels, 1, 34), colors[1][2]);
        assert_eq!(pixel(pixels, 2, 34), BLUE_PIXEL);
    }
    drop(cold);

    let warm = renderer.render_frame(&world, &batch(2), &[]).unwrap();
    for (index, surface) in surfaces.into_iter().enumerate() {
        assert_idle(warm.report.work, ui.work(surface).unwrap());
        assert_eq!(read_target(&warm, targets[index]), baseline[index]);
    }
    renderer.check_errors().unwrap();
}

fn sliced_hud(colors: [[[u8; 4]; 3]; 3]) -> UiDocument {
    let mut pixels = Vec::new();
    for y in 0..16_usize {
        for x in 0..16_usize {
            // Copy one texel of edge padding around the subregion for linear filtering.
            let color = if (3..11).contains(&x) && (3..11).contains(&y) {
                colors[(y.clamp(4, 9) - 4) / 2][(x.clamp(4, 9) - 4) / 2]
            } else {
                [64, 64, 64, 255]
            };
            pixels.extend(color);
        }
    }
    let mut document = UiDocument::new(image_blueprint(SLICED_HUD, ATLAS), "Hud").unwrap();
    bind_atlas(&mut document, 16, ImageColorSpace::Linear, pixels);
    document
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn post_process_leaves_hud_pixels_crisp() {
    let source = RenderFrameSourceGeneration::try_acquire().unwrap();
    let image = image_packet();
    let mut world = World::new();
    let camera = world.spawn_empty().id();
    let packet = image_frame(source, 1, image, Color::rgb(0.125, 0.125, 0.125), camera);
    let direct = RenderInput::capture(&world, packet.clone());
    world.entity_mut(camera).insert(BloomSettings {
        enabled: true,
        soft_knee: 0.0,
        threshold: 0.05,
        intensity: 3.0,
        radius: 12.0,
        mode: BloomMode::Classic,
    });
    let active = RenderInput::capture(&world, packet);

    let mut ui = Ui::default();
    let hud = ui.mount(
        document(
            r##"@fret(1)

export component Hud() {
    frame(inset_start: 4px, inset_top: 4px, w: 2px, h: 1px, bg: #ffff00)
    row(inset_start: 8px, inset_top: 8px, w: 52px, h: 24px, bg: #000000) {
        text("HUD", font_size: 16px, color: #ffffff)
    }
}"##,
        ),
        UiSurfaceMode::Offscreen(image.image()),
    );
    let context = gpu();
    let mut renderer = Renderer::new(context.clone());
    ui.install_overlays(renderer.passes_mut()).unwrap();
    let mut draw = |input: &RenderInput| {
        let (output, report) = renderer.render_to_image(&world, input).unwrap();
        (
            readback(&context, output.native_texture().unwrap()),
            report.work,
        )
    };

    let (baseline, _) = draw(&direct);
    let glyphs = ui.work(hud).unwrap().glyphs;
    assert!(glyphs > 0);
    let (bloomed, _) = draw(&active);
    assert_eq!(ui.work(hud).unwrap().glyphs, glyphs);
    assert!(pixel(&bloomed, 2, 2)[0] > pixel(&baseline, 2, 2)[0]);
    assert!(
        pixel(&bloomed, 2, 2)
            .iter()
            .zip(pixel(&bloomed, 2, 4))
            .all(|(a, b)| a.abs_diff(*b) <= 1),
        "sRGB dithering on the flat scene background"
    );
    for pixels in [&baseline, &bloomed] {
        assert_eq!(pixel(pixels, 4, 4), [255, 255, 0, 255]);
    }
    assert!((8..32).any(|y| (8..60).any(|x| pixel(&bloomed, x, y)[0] > 200)));
    for y in 8..32 {
        let left = (y * ROW_BYTES + 8 * 4) as usize;
        let right = (y * ROW_BYTES + 60 * 4) as usize;
        assert_eq!(&bloomed[left..right], &baseline[left..right]);
    }
    let (warm, work) = draw(&active);
    assert_eq!(warm, bloomed);
    assert_idle(work, ui.work(hud).unwrap());
    renderer.check_errors().unwrap();
}

#[cfg(feature = "render-3d")]
#[test]
#[ignore = "requires a native WGPU adapter"]
fn world_ui_uses_reverse_z_depth_beneath_the_screen_hud() {
    use nara::{
        asset::model::{Material3dAsset, Material3dDescriptor},
        core::{Mat4, Ray3d, Vec2, Vec3},
        render_core::{ViewPipelineId, gpu::post_process::HdrSettings},
        render3d::{
            Camera, CameraPipeline, CameraProjection, Gpu3dPass, Mesh3d, MsaaSamples,
            Pbr3dCameraConfig, StandardMaterial, geometry,
        },
        scene::spatial::{GlobalTransform, InheritedVisibility},
        ui::core::{ChangeSource, PointerButton, PointerId, UiAction, input::PointerPhase},
    };

    let mut world = World::new();
    let material = Material3dAsset::new(Material3dDescriptor {
        base_color: Color::BLACK,
        metallic: 1.0,
        emissive: nara::core::LinearRgb::new(1.0, 0.0, 0.0),
        ..Default::default()
    })
    .unwrap();
    world.spawn((
        Mesh3d::from_mesh(geometry::cuboid(Vec3::new(2.0, 1.0, 0.25)).unwrap()),
        StandardMaterial::from_asset(Arc::new(material)),
        GlobalTransform::IDENTITY,
        InheritedVisibility::VISIBLE,
    ));

    let window = test_window(WindowId::PRIMARY);
    let target = RenderTarget::Window(window.id);
    let image = image_packet();
    let viewport = ViewportRect::from_extent(EXTENT).unwrap();
    let projection = CameraProjection::Orthographic {
        height: 4.0,
        zoom: 1.,
        near: 0.1,
        far: 12.0,
    };
    let camera_entity = world
        .spawn(Camera {
            target,
            projection,
            pipeline: CameraPipeline::Pbr3d(Pbr3dCameraConfig {
                msaa: MsaaSamples::X4,
                ..Default::default()
            }),
            ..Camera::pbr_3d()
        })
        .id();
    world
        .entity_mut(camera_entity)
        .insert(HdrSettings::linear());
    let mut views = ExtractedViews::default();
    let view = ExtractedView {
        view_layers: Default::default(),
        id: RenderViewId::try_acquire().unwrap(),
        camera_entity,
        target,
        viewport,
        mapping: projection
            .view_mapping(Mat4::from_translation(Vec3::Z * 3.0), viewport)
            .unwrap()
            .into(),
        order: 0,
        load: ViewLoadOp::Clear(BLUE),
    };
    views.push(view);

    let source = RenderFrameSourceGeneration::try_acquire().unwrap();
    let context = gpu();
    let mut renderer = Renderer::new(context.clone());
    renderer
        .passes_mut()
        .register_view_pass(ViewPipelineId::RENDER_3D, Gpu3dPass::default())
        .unwrap();
    let mut ui = Ui::default();
    ui.install_overlays(renderer.passes_mut()).unwrap();
    ui.mount(
        document(
            r##"@fret(1)

export component Hud() {
    frame(inset_start: 26px, inset_top: 30px, w: 4px, h: 4px, bg: #ffff00)
}"##,
        ),
        screen(RenderTarget::PrimaryWindow),
    );

    let mut draw = |index| {
        let mut builder = RenderFrameBuilder::new(source, index, &views);
        builder.add_window(&window, true);
        let packet = builder.build().unwrap().packets()[0]
            .with_image_target(image)
            .unwrap();
        let input = RenderInput::capture(&world, packet);
        let (output, report) = renderer.render_to_image(&world, &input).unwrap();
        assert_eq!(report.world_instances(input.packet().target()), 1);
        readback(&context, output.native_texture().unwrap())
    };

    let baseline = draw(1);
    // The centered panel crosses the slab diagonally, with its left half nearer the camera.
    let transform = Mat4::from_rotation_y(std::f32::consts::FRAC_PI_4);
    let size = Vec2::new(2.2, 0.8);
    let panel_surface = |depth_test, double_sided| UiSurfaceMode::WorldSpace3d {
        transform,
        size_meters: size,
        resolution: Extent2d::new(220, 80).unwrap(),
        double_sided,
        depth_test,
    };
    let panel = ui.mount(
        document(
            r##"@fret(1)

action gate_inspect() = "gate.inspect"

export component Hud() {
    row(inset_start: 0px, inset_top: 0px, w: 220px, h: 80px, bg: #00ff00) {
        on click => emit gate_inspect()
    }
}"##,
        ),
        panel_surface(false, false),
    );
    let without_depth = draw(2);
    let surface = panel_surface(true, false);
    assert!(ui.set_surface(panel, surface));
    let with_depth = draw(3);

    for x in [24, 40] {
        assert_near(pixel(&baseline, x, 32), [255, 0, 0, 255]);
        assert_eq!(pixel(&without_depth, x, 32), [0, 255, 0, 255], "x={x}");
    }
    assert_eq!(
        pixel(&with_depth, 24, 32),
        pixel(&without_depth, 24, 32),
        "the front of the panel covers the slab"
    );
    assert_eq!(
        pixel(&with_depth, 40, 32),
        pixel(&baseline, 40, 32),
        "the slab occludes the back of the panel"
    );
    for pixels in [&baseline, &without_depth, &with_depth] {
        assert_eq!(pixel(pixels, 28, 32), [255, 255, 0, 255]);
    }

    let ray_at = |logical: Vec2| {
        let centered = logical / Vec2::new(220.0, 80.0) - Vec2::splat(0.5);
        let local = centered * size * Vec2::new(1.0, -1.0);
        let world = transform.transform_point3(local.extend(0.0));
        let pixel = view.world_to_viewport_3d(world).unwrap().truncate();
        view.viewport_to_ray(pixel).unwrap()
    };
    let visible = Vec2::new(36.0, 40.0);
    let hit = surface.intersect_world_ray(ray_at(visible)).unwrap();
    let point = Vec2::new(hit.x, hit.y);
    assert!(point.abs_diff_eq(visible, 0.01));
    assert!(hit.front_facing && hit.distance > 0.0);
    assert!(
        surface
            .intersect_world_ray(ray_at(Vec2::new(231.0, 40.0)))
            .is_none()
    );
    let back = Ray3d::new(Vec3::NEG_Z * 3.0, Vec3::Z).unwrap();
    assert!(surface.intersect_world_ray(back).is_none());
    assert!(
        !panel_surface(true, true)
            .intersect_world_ray(back)
            .unwrap()
            .front_facing
    );

    let mut panel = ui.document_mut(panel).unwrap();
    for phase in [
        PointerPhase::Down(PointerButton::Primary),
        PointerPhase::Up(PointerButton::Primary),
    ] {
        assert!(
            panel
                .dispatch(phase.at(PointerId::Ray(0), point.to_array()))
                .consumed
        );
    }
    let actions = panel.drain_actions();
    let [
        UiAction::Trigger {
            action,
            source_kind: ChangeSource::Ray3D,
            ..
        },
    ] = actions.as_slice()
    else {
        panic!("expected a single world UI action, received {actions:?}");
    };
    assert_eq!(
        panel.data().action_interner().resolve(*action),
        Some("gate.inspect")
    );
    renderer.check_errors().unwrap();
}

fn document(source: &str) -> UiDocument {
    UiDocument::new(parse_blueprint(source).unwrap(), "Hud").unwrap()
}

fn image_blueprint(source: &str, path: &str) -> UiBlueprint {
    const MANIFEST: &str =
        "[package]\nname = 'ordered_hud'\nversion = '1.0.0'\nrole = 'app'\nentry = 'hud.fret'\n";
    UiBlueprint::from_package_files(
        "",
        [
            ("fret.toml", MANIFEST.as_bytes()),
            ("hud.fret", source.as_bytes()),
            (
                path,
                b"\x89\x50\x4e\x47\x0d\x0a\x1a\x0a\x00\x00\x00\x0d\x49\x48\x44\x52\x00\x00\x00\x10\
    \x00\x00\x00\x10\x08\x06\x00\x00\x00\x1f\xf3\xff\x61\x00\x00\x00\x01\x73\x52\x47\
    \x42\x00\xae\xce\x1c\xe9\x00\x00\x00\x6b\x49\x44\x41\x54\x78\xda\x63\x60\xa0\x15\
    \x48\xf3\xb3\xfa\x8f\x8c\x49\xd6\xbc\xba\xab\x10\x05\x13\x6d\x08\x4c\xf3\xc3\x63\
    \xcb\x50\x30\x51\x86\xa0\x6b\xfe\xff\xfb\xdd\xff\x3f\x6f\x4f\x12\x67\x08\x2e\xcd\
    \x30\x8c\xd7\x10\x5c\x9a\x41\x34\x51\xae\x40\x36\x00\x5d\x33\xc9\x06\xc0\x9c\x8c\
    \xec\x05\x82\x81\x89\xee\x05\x6c\x7e\x27\x18\x90\xb8\xa2\x8f\xa4\xa8\xc4\x67\x08\
    \xd1\x89\x09\x5b\x2a\x24\x29\x25\x62\xcb\x07\x24\xe7\x05\xba\x02\x00\xcf\x11\x68\
    \xbb\x73\xf8\xc9\x73\x00\x00\x00\x00\x49\x45\x4e\x44\xae\x42\x60\x82"
                    .as_slice(),
            ),
        ]
        .map(|(path, bytes)| (path.to_owned(), bytes.to_vec())),
    )
    .unwrap()
}

fn bind_atlas(document: &mut UiDocument, size: u32, space: ImageColorSpace, pixels: Vec<u8>) {
    let image = ImageAsset::new(
        ImageExtent::new(size, size),
        ImageFormat::Rgba8,
        space,
        pixels,
    )
    .unwrap();
    document.set_image(ATLAS, image);
}

fn set_value(document: &mut UiDocument, name: &str, value: UiValue) {
    let data = document.data_mut();
    let path = data.path(name);
    let _ = data.set(path, value);
}

fn screen(target: RenderTarget) -> UiSurfaceMode {
    UiSurfaceMode::ScreenOverlay { target }
}

fn test_window(id: WindowId) -> Window {
    let mut window = Window::new("Fret GPU qualification", WindowResolution::new(SIZE, SIZE));
    window.id = id;
    window
}

fn window_packet(
    source: RenderFrameSourceGeneration,
    index: u64,
    window: &Window,
) -> RenderFramePacket {
    let views = ExtractedViews::default();
    let mut builder = RenderFrameBuilder::new(source, index, &views);
    builder.add_window(window, true);
    builder.build().unwrap().packets()[0].clone()
}

fn image_packet() -> RenderImagePacket {
    RenderImagePacket::new(RenderImage2d::allocate_handle().unwrap(), EXTENT).unwrap()
}

fn image_frame(
    source: RenderFrameSourceGeneration,
    index: u64,
    target: RenderImagePacket,
    clear: Color,
    camera_entity: Entity,
) -> RenderFramePacket {
    let viewport = ViewportRect::from_extent(EXTENT).unwrap();
    let mut views = ExtractedViews::default();
    views.push(ExtractedView {
        view_layers: Default::default(),
        id: RenderViewId::try_acquire().unwrap(),
        camera_entity,
        target: RenderTarget::Image(target.image()),
        viewport,
        mapping: ViewMapping2d::orthographic(Mat3::IDENTITY, 2.0, viewport)
            .unwrap()
            .into(),
        order: 0,
        load: ViewLoadOp::Clear(clear),
    });
    build_image_render_frame_packet(source, index, &views, target)
        .unwrap()
        .unwrap()
}

fn assert_idle(native: WgpuNativeWorkStats, ui: UiFrameWork) {
    assert_eq!(native.created_buffer_calls, 0);
    assert_eq!(native.created_texture_calls, 0);
    assert_eq!(native.issued_texture_write_calls, 0);
    assert_eq!(ui.new_buffers, 0);
    assert_eq!(ui.new_textures, 0);
    assert_eq!(ui.instance_upload_bytes, 0);
    assert_eq!(ui.atlas_upload_bytes, 0);
    assert!(ui.draw_calls > 0);
}

fn pixel(pixels: &[u8], x: u32, y: u32) -> &[u8] {
    let offset = (y * ROW_BYTES + x * 4) as usize;
    &pixels[offset..offset + 4]
}

fn assert_near(actual: &[u8], expected: [u8; 4]) {
    assert!(
        actual
            .iter()
            .zip(expected)
            .all(|(actual, expected)| actual.abs_diff(expected) <= 2),
        "expected {expected:?}, got {actual:?}"
    );
}

fn gpu() -> GpuContext {
    GpuContext::request(
        wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle_from_env()),
        None,
    )
    .unwrap()
}

fn readback(context: &GpuContext, target: &wgpu::Texture) -> Vec<u8> {
    let device = context.device();
    let readback = device.create_buffer(&wgpu::BufferDescriptor {
        label: None,
        size: u64::from(SIZE * ROW_BYTES),
        usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
        mapped_at_creation: false,
    });
    let mut encoder = device.create_command_encoder(&Default::default());
    encoder.copy_texture_to_buffer(
        target.as_image_copy(),
        wgpu::TexelCopyBufferInfo {
            buffer: &readback,
            layout: wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(ROW_BYTES),
                rows_per_image: Some(SIZE),
            },
        },
        TEXTURE_SIZE,
    );
    let submission_index = context.queue().submit([encoder.finish()]);
    let (sender, receiver) = mpsc::channel();
    readback.map_async(wgpu::MapMode::Read, .., move |result| {
        sender.send(result).unwrap()
    });
    let timeout = Duration::from_secs(10);
    device
        .poll(wgpu::PollType::Wait {
            submission_index,
            timeout: Some(timeout),
        })
        .unwrap();
    receiver.recv_timeout(timeout).unwrap().unwrap();
    readback.get_mapped_range(..).unwrap().to_vec()
}
