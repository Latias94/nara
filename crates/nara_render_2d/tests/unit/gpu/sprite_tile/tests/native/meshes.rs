// Keep the offscreen integration scenario in both bounded nextest GPU groups.
#[path = "../../../../../integration/vector_terrain_sdf.rs"]
mod vector_terrain_sdf;

use crate::mesh2d::{Mesh2d, Mesh2dAsset, Mesh2dPlugin};
use crate::sprite::Sprite;
use nara_app::RuntimeInstance;
use nara_asset::AssetPlugin;
use nara_render_core::image::ImagePlugin;
use nara_scene::spatial::{ChildOf, RenderOrder2d, Transform};

use super::*;

#[test]
#[ignore = "requires a native WGPU adapter"]
fn native_mesh_uses_sprite_painter_order_texture_and_revision_cache() {
    let mut harness = NativeSceneTest::new();
    let mut app = visual::sprite_scene(&harness, Color::BLACK);
    app.add_plugins((AssetPlugin, ImagePlugin, Mesh2dPlugin))
        .unwrap();
    let world = app.world_mut().unwrap();
    let size = Vec2::new(8.0, 4.0);
    let geometry = nara_asset::allocate_anonymous_handle().unwrap();
    let texture = nara_asset::allocate_anonymous_handle().unwrap();
    let red = Color::rgb(1.0, 0.0, 0.0);
    let parent = world
        .spawn((
            Sprite::from_color(size, red),
            Transform::from_xyz(0.0, 0.0, 500.0),
            RenderOrder2d {
                layer: 3,
                sub_order: -1.0,
                sort_group: Some(8),
                y_sort_offset: Some(0.5),
            },
        ))
        .id();
    let mut foreground = Sprite::from_color(size * Vec2::new(0.5, 1.0), red);
    foreground.inherit_sort = true;
    let child = world
        .spawn((
            foreground,
            Transform::from_xyz(2.0, 0.0, -900.0),
            ChildOf(parent),
            RenderOrder2d {
                sub_order: 2.0,
                ..Default::default()
            },
        ))
        .id();
    world.resource_mut::<Assets<Mesh2dAsset>>().insert(
        geometry,
        Mesh2dAsset::try_rect(size, [0.0, 1.0, 0.0, 0.5]).unwrap(),
    );
    let mut images = Assets::default();
    let mut states = AssetStates::default();
    publish_pixel(
        &mut images,
        &mut states,
        texture,
        ImageColorSpace::Linear,
        [0, 255, 255, 255],
    );
    world.insert_resource(images);
    world.insert_resource(states);
    world.spawn((
        Mesh2d {
            texture: Some(texture.into()),
            tint: Color::rgba(1.0, 0.5, 1.0, 1.0),
            layer: 3,
            ..Mesh2d::new(geometry)
        },
        Transform::IDENTITY,
    ));

    let mut runtime = RuntimeInstance::start(app).unwrap();
    runtime.drive(Duration::ZERO).unwrap();
    let capture = |harness: &mut NativeSceneTest, runtime: &RuntimeInstance| {
        let world = runtime.world();
        harness.capture(world, world.resource::<ExtractedViews>())
    };
    let frame = capture(&mut harness, &runtime);
    assert_eq!(frame.sprite_batches().next().unwrap().instances.len(), 2);
    let sprites = runtime.world().resource::<SpriteBatches>();
    let [back, front] = sprites.painter_orders.as_ref() else {
        panic!("expected two sprites")
    };
    assert_eq!((back.z, front.z), (-1.0, 1.0));
    assert_eq!((front.layer, front.sort_key, front.sort_y), (3, 8, 0.5));
    let (pixels, _) = harness.draw_pixels(&frame);
    if let Some(path) = std::env::var_os("NARA_MESH2D_READBACK") {
        std::fs::write(path, bytemuck::bytes_of(&pixels)).unwrap();
    }
    for row in pixels {
        for [r, g, b, a] in row[..4].iter().copied() {
            assert!(r.abs_diff(128) <= 1 && g.abs_diff(64) <= 1);
            assert_eq!([b, a], [0, 255]);
        }
        assert_eq!(row[4..], [RED; 4]);
    }
    let (_, warm) = harness.draw(&frame);
    assert_no_native_creates(warm);

    let mut views = ExtractedViews::default();
    let mut view = runtime.world().resource::<ExtractedViews>().as_slice()[0];
    view.mapping =
        ViewMapping2d::orthographic(Mat3::from_translation(Vec2::Y * 0.125), 4.0, view.viewport)
            .unwrap()
            .into();
    views.push(view);
    let retained = harness.capture(runtime.world(), &views);
    runtime
        .apply_command(move |world: &mut World| {
            world.get_mut::<RenderOrder2d>(child).unwrap().sub_order = -2.0;
        })
        .unwrap();
    runtime.drive(Duration::ZERO).unwrap();
    let (pixels, _) = harness.draw(&retained);
    for [r, g, b, a] in pixels[0] {
        assert!(r.abs_diff(128) <= 1 && g.abs_diff(64) <= 1);
        assert_eq!([b, a], [0, 255]);
    }
    assert_eq!(pixels[1], [RED; 4]);
    runtime
        .apply_command(move |world: &mut World| {
            world.get_mut::<RenderOrder2d>(child).unwrap().sub_order = 2.0;
        })
        .unwrap();

    runtime
        .apply_command(move |world: &mut World| {
            world.resource_mut::<Assets<Mesh2dAsset>>().insert(
                geometry,
                Mesh2dAsset::try_rect(size, [0.0, 0.0, 1.0, 1.0]).unwrap(),
            );
        })
        .unwrap();
    runtime.drive(Duration::ZERO).unwrap();
    let frame = capture(&mut harness, &runtime);
    let (pixels, revised) = harness.draw(&frame);
    assert_eq!(pixels, [[BLUE; 4], [RED; 4]]);
    assert_eq!(revised.created_buffer_calls, 2);
    let (_, warm) = harness.draw(&frame);
    assert_no_native_creates(warm);
    runtime.finish().unwrap();
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn native_meshes_read_each_render_target_before_the_window_draw() {
    use crate::{Camera, FlatViewPlugin, sprite_render::SpriteRenderPlugin};
    use nara_app::App;
    use nara_render_core::{
        RenderFrameBuilder, RenderImageTargets, RenderPlugin, image::ImagePreparePlugin,
    };
    use nara_render_data::{MultiMesh2d, MultiMesh2dInstance, MultiMesh2dInstances, RenderLayers};
    use nara_scene::spatial::SpatialPlugin;
    use nara_window::{PrimaryWindowId, Window, WindowResolution};

    let mut harness = NativeSceneTest::new();
    let mut app = App::new();
    app.add_plugins((
        SpatialPlugin,
        AssetPlugin,
        ImagePlugin,
        RenderPlugin::default(),
        FlatViewPlugin,
        ImagePreparePlugin,
        Mesh2dPlugin,
        SpriteRenderPlugin,
    ))
    .unwrap();
    let window = Window::new("mesh render targets", WindowResolution::new(8, 4));
    let world = app.world_mut().unwrap();
    world.spawn(window.clone());
    world.insert_resource(PrimaryWindowId(window.id));
    world.spawn((
        Camera::default()
            .try_with_projection(nara_render_data::CameraProjection::Orthographic {
                height: 4.0,
                zoom: 1.0,
                near: 0.1,
                far: 1000.0,
            })
            .unwrap(),
        Transform::IDENTITY,
    ));
    let extent = harness.packet_target.extent();
    let image = RenderImagePacket::new(RenderImage2d::allocate_handle().unwrap(), extent).unwrap();
    for (packet, color) in [(harness.packet_target, Color::RED), (image, Color::GREEN)] {
        world.resource_mut::<RenderImageTargets>().insert(packet);
        world.spawn((
            Camera::default()
                .with_target(RenderTarget::Image(packet.image()))
                .with_clear_color(color)
                .with_render_layers(RenderLayers::NONE),
            Transform::IDENTITY,
        ));
    }
    let size = Vec2::splat(4.0);
    let mesh =
        nara_asset::add_asset(world, Mesh2dAsset::try_rect(size, Color::WHITE).unwrap()).unwrap();
    world.spawn((
        Mesh2d::new(mesh).with_texture(harness.packet_target.image()),
        Transform::from_xy(-2.0, 0.0),
    ));
    world.spawn((
        MultiMesh2d {
            instances: MultiMesh2dInstances::new(vec![MultiMesh2dInstance::default()]).unwrap(),
            texture: Some(image.image().into()),
            ..MultiMesh2d::default().rect(size)
        },
        Transform::from_xy(2.0, 0.0),
    ));

    app.update_with_delta(Duration::ZERO).unwrap();
    let world = app.world();
    let mut builder =
        RenderFrameBuilder::new(harness.source, 1, world.resource::<ExtractedViews>());
    builder.primary_window(Some(window.id));
    builder.add_window(&window, false);
    builder.add_image_targets(world.resource::<RenderImageTargets>());
    let frame = builder.build().unwrap();
    let attachment = RenderTargetView {
        view: &harness.view,
        format: NativeSceneTest::FORMAT,
        extent,
    };
    let output = harness
        .renderer
        .render_frame(world, &frame, &[(window.id, attachment)])
        .unwrap();
    assert_eq!(output.images.len(), 2);
    for row in harness.read_pixels(&harness.target) {
        assert_eq!(row[..4], [RED; 4]);
        assert_eq!(row[4..], [GREEN; 4]);
    }
    harness.renderer.check_errors().unwrap();
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn presented_pointer_presses_follow_interleaved_mesh_and_sprite_draws() {
    use crate::{Camera, FlatViewPlugin, sprite_render::SpriteRenderPlugin};
    use nara_app::App;
    use nara_ecs::bevy_ecs::message::Messages;
    use nara_input::{
        ButtonTransitionPhase, InputEdge, InputEdgeKind, InputPlugin, InputPointerId, InputSeatId,
        InputWindowId, MouseButton,
    };
    use nara_picking::PointerPickEvent2d;
    use nara_picking::RayPick2dPlugin;
    use nara_picking::RayPickQuery2d;
    use nara_render_core::{
        RenderFrameBuilder, RenderPlugin, WorldInputMapping2d, image::ImagePreparePlugin,
        runtime_integration::publish_presented_world_frame,
    };
    use nara_render_data::Pickable2d;
    use nara_scene::spatial::SpatialPlugin;
    use nara_window::{PrimaryWindowId, Window, WindowResolution};

    let mut harness = NativeSceneTest::new();
    let mut app = App::new();
    app.add_plugins((
        SpatialPlugin,
        InputPlugin,
        RayPick2dPlugin,
        AssetPlugin,
        ImagePlugin,
        Mesh2dPlugin,
        RenderPlugin::default(),
        FlatViewPlugin,
        ImagePreparePlugin,
        SpriteRenderPlugin,
    ))
    .unwrap();
    let window = Window {
        resolution: WindowResolution::new(8, 4),
        focused: true,
        ..Default::default()
    };
    let target = RenderTarget::Window(window.id);
    let world = app.world_mut().unwrap();
    world.insert_resource(PrimaryWindowId(window.id));
    world.spawn(window.clone());
    world.spawn(Camera {
        target,
        projection: nara_render_data::CameraProjection::Orthographic {
            height: 4.0,
            zoom: 1.0,
            near: 0.1,
            far: 1000.0,
        },
        clear_color: Some(Color::BLACK),
        ..Default::default()
    });
    let bottom = world
        .spawn((
            Sprite::from_color(Vec2::new(8.0, 4.0), Color::rgb(1.0, 0.0, 0.0)),
            Transform::IDENTITY,
            nara_scene::spatial::RenderOrder2d {
                sub_order: -1.0,
                ..Default::default()
            },
            Pickable2d,
        ))
        .id();
    let top = world
        .spawn((
            Sprite::from_color(Vec2::new(4.0, 4.0), Color::rgb(0.0, 0.0, 1.0)),
            Transform::from_xy(2.0, 0.0),
            nara_scene::spatial::RenderOrder2d {
                sub_order: 1.0,
                ..Default::default()
            },
            Pickable2d,
        ))
        .id();
    let geometry = nara_asset::allocate_anonymous_handle().unwrap();
    world.resource_mut::<Assets<Mesh2dAsset>>().insert(
        geometry,
        Mesh2dAsset::polygon(
            &[
                Vec2::new(-4.0, -2.0),
                Vec2::new(4.0, -2.0),
                Vec2::new(-4.0, 2.0),
            ],
            [0.0, 1.0, 0.0, 1.0],
        )
        .unwrap(),
    );
    let mesh = world
        .spawn((
            Mesh2d {
                alpha_mode: AlphaMode::Opaque,
                ..Mesh2d::new(geometry)
            },
            Transform::IDENTITY,
            Pickable2d,
        ))
        .id();
    app.update_with_delta(Duration::ZERO).unwrap();
    let world = app.world();
    let batches = world.resource::<SpriteBatches>();
    assert_eq!(batches.len(), 1);
    assert_eq!(batches.total_instances(), 2);
    let mut builder =
        RenderFrameBuilder::new(harness.source, 1, world.resource::<ExtractedViews>());
    builder.primary_window(Some(window.id));
    builder.add_window(&window, false);
    let frame = builder.build().unwrap();
    let packet = &frame.packets()[0];
    let report = harness
        .renderer
        .render_to_view(
            world,
            &RenderInput::capture(world, packet.clone()),
            RenderTargetView {
                view: &harness.view,
                format: NativeSceneTest::FORMAT,
                extent: harness.packet_target.extent(),
            },
        )
        .unwrap();
    let pixels = harness.read_pixels(&harness.target);
    assert_eq!(pixels[2][1], GREEN);
    assert_eq!(pixels[0][1], RED);
    assert_eq!(pixels[3][5], BLUE);
    let presented = report.presented_packet(packet.target()).unwrap();
    let world = app.world_mut().unwrap();
    harness
        .renderer
        .passes_mut()
        .on_presented(world, presented)
        .unwrap();
    {
        let mut history = world.resource_mut::<nara_picking::OriginHistory>();
        let lease = history.lease();
        history.bind_presentation(presented, &lease).unwrap();
    }
    publish_presented_world_frame(world, presented, Some(WorldInputMapping2d::identity()));

    let checks = [
        (Vec2::new(1.5, 2.5), mesh),
        (Vec2::new(1.5, 0.5), bottom),
        (Vec2::new(5.5, 3.5), top),
    ];
    // The submitted mesh geometry remains authoritative after an asset and pose edit.
    world.resource_mut::<Assets<Mesh2dAsset>>().insert(
        geometry,
        Mesh2dAsset::try_rect(Vec2::ONE, [1.0; 4]).unwrap(),
    );
    *world.get_mut::<Transform>(mesh).unwrap() = Transform::from_xy(100.0, 100.0);
    for (position, entity) in checks {
        assert_eq!(
            RayPickQuery2d::pick_presented_pointer(
                world,
                target,
                presented.presentation_stamp(),
                presented.views()[0].id,
                position
            )
            .unwrap()
            .entity,
            entity
        );
        for phase in [
            ButtonTransitionPhase::Pressed,
            ButtonTransitionPhase::Released,
        ] {
            world
                .resource_mut::<Messages<InputEdge>>()
                .write(InputEdge::new(
                    InputWindowId::PRIMARY,
                    InputSeatId::PRIMARY,
                    InputEdgeKind::PointerButton {
                        pointer: InputPointerId::PRIMARY,
                        button: MouseButton::Left,
                        phase,
                        position: Some(position),
                    },
                ));
        }
    }
    app.update_with_delta(Duration::ZERO).unwrap();
    let hits: Vec<_> = app
        .world_mut()
        .unwrap()
        .resource_mut::<Messages<PointerPickEvent2d>>()
        .drain()
        .filter_map(|event| match event {
            PointerPickEvent2d::Down { pick, .. } => Some(pick.hit.entity),
            _ => None,
        })
        .collect();
    assert_eq!(hits, checks.map(|(_, entity)| entity));
}

#[cfg(feature = "shader-reflect")]
#[test]
#[ignore = "requires a native WGPU adapter"]
fn mesh_pipeline_rejection_reports_stock_and_require_for_the_same_cached_error() {
    use crate::mesh2d::{Mesh2dMaterialExtension, WebGpuFallbackPolicy};
    let mut harness = NativeSceneTest::new();
    let mut app = visual::sprite_scene(&harness, Color::BLACK);
    app.add_plugins((AssetPlugin, ImagePlugin, Mesh2dPlugin))
        .unwrap();
    let world = app.world_mut().unwrap();
    let rect = Mesh2dAsset::try_rect(Vec2::new(8.0, 4.0), Color::RED).unwrap();
    let mesh = nara_asset::add_asset(world, rect).unwrap();
    let entity = world.spawn(Mesh2d::new(mesh)).id();
    app.update_with_delta(Duration::ZERO).unwrap();
    let frame = harness.capture(app.world(), app.world().resource::<ExtractedViews>());
    assert_eq!(harness.draw_pixels(&frame).0, [[RED; 8]; 4]);

    // Force a real backend rejection after material reflection succeeded.
    let pass = harness
        .renderer
        .passes_mut()
        .view_pass_mut::<SpriteTilePass>(nara_render_core::ViewPipelineId::RENDER_2D)
        .unwrap();
    pass.native.as_mut().unwrap().pipelines.next_custom_shader =
        Some("@vertex fn vs_main() -> @builtin(position) vec4f { return vec4f(0.0); }");
    let declaration = Material2dDeclaration::from_parameters::<Tint>(
        "test.mesh-rejection",
        1,
        AlphaMode::Opaque,
        vec![],
    )
    .unwrap();
    let binding = Material2dGeneration::from_shader_source(
        declaration,
        &tint_shader("material_parameters.rgba"),
    )
    .unwrap()
    .bind(&Tint { rgba: Vec4::ONE }, Default::default())
    .unwrap();
    let diagnostics = MaterialDrawDiagnostics2d::default();
    for policy in [WebGpuFallbackPolicy::Stock, WebGpuFallbackPolicy::Require] {
        let material = binding
            .clone()
            .with_webgpu_fallback(policy)
            .with_mesh_extension(Mesh2dMaterialExtension::Fragment)
            .unwrap();
        app.world_mut().unwrap().entity_mut(entity).insert(material);
        app.update_with_delta(Duration::ZERO).unwrap();
        let mut frame = harness.capture(app.world(), app.world().resource::<ExtractedViews>());
        frame.world.insert_resource(diagnostics.clone());
        let result = harness.renderer.render_to_view(
            &frame.world,
            &frame.input,
            RenderTargetView {
                view: &harness.view,
                format: NativeSceneTest::FORMAT,
                extent: harness.packet_target.extent(),
            },
        );
        match policy {
            WebGpuFallbackPolicy::Stock => {
                result.unwrap();
                assert_eq!(harness.read_pixels(&harness.target), [[RED; 8]; 4]);
            }
            WebGpuFallbackPolicy::Require => assert!(matches!(result,
                Err(WgpuRenderError::Validation(message)) if message.contains("PipelineRejected"))),
        }
        let entries = diagnostics.take();
        assert_eq!(entries.len(), 1);
        assert_eq!(
            entries[0].stage,
            MaterialDrawStage2d::Mesh {
                entity,
                policy,
                reason: MeshMaterialFailure2d::PipelineRejected,
            }
        );
        assert!(matches!(entries[0].error, WgpuRenderError::Validation(_)));
    }
}

#[cfg(feature = "shader-reflect")]
#[test]
#[ignore = "requires a native WGPU adapter"]
fn downlevel_skinning_stops_stock_and_custom_before_pipeline_creation() {
    use crate::gpu::sprite_tile::skin::SkinningLimits;
    use crate::mesh2d::{Mesh2dMaterialExtension, WebGpuFallbackPolicy};
    use crate::{Bone2d, MeshSkin2d, Skeleton2d, SkinWeight2d};

    let mut harness = NativeSceneTest::new();
    let mut app = visual::sprite_scene(&harness, Color::BLACK);
    app.add_plugins((AssetPlugin, ImagePlugin, Mesh2dPlugin))
        .unwrap();
    let world = app.world_mut().unwrap();
    let rect = Mesh2dAsset::try_rect(Vec2::splat(2.0), Color::WHITE).unwrap();
    let skinned = Mesh2dAsset::new_skinned(
        rect.vertices().to_vec(),
        rect.indices().to_vec(),
        vec![SkinWeight2d::rigid(0); rect.vertices().len()],
    )
    .unwrap();
    let mesh = nara_asset::add_asset(world, skinned).unwrap();
    let bone = world.spawn((Bone2d::default(), Transform::IDENTITY)).id();
    let entity = world
        .spawn((
            Mesh2d::new(mesh),
            MeshSkin2d::default(),
            Skeleton2d {
                joints: vec![bone.into()],
            },
        ))
        .id();
    let declaration = Material2dDeclaration::from_parameters::<Tint>(
        "test.downlevel",
        1,
        AlphaMode::Opaque,
        vec![],
    )
    .unwrap();
    let binding = Material2dGeneration::from_shader_source(
        declaration,
        &tint_shader("material_parameters.rgba"),
    )
    .unwrap()
    .bind(&Tint { rgba: Vec4::ONE }, Default::default())
    .unwrap();
    let gpu = harness.renderer.context().clone();
    let pass = harness
        .renderer
        .passes_mut()
        .view_pass_mut::<SpriteTilePass>(nara_render_core::ViewPipelineId::RENDER_2D)
        .unwrap();
    pass.prepare_device(&gpu);
    let scene = pass.native.as_mut().unwrap();
    scene.skinning = SkinningLimits::new(wgpu::DownlevelFlags::empty(), &gpu.device().limits());
    for policy in [
        None,
        Some(WebGpuFallbackPolicy::Stock),
        Some(WebGpuFallbackPolicy::Require),
    ] {
        if let Some(policy) = policy {
            app.world_mut().unwrap().entity_mut(entity).insert(
                binding
                    .clone()
                    .with_webgpu_fallback(policy)
                    .with_mesh_extension(Mesh2dMaterialExtension::Fragment)
                    .unwrap(),
            );
        }
        app.update_with_delta(Duration::ZERO).unwrap();
        let frame = harness.capture(app.world(), app.world().resource::<ExtractedViews>());
        let result = harness.renderer.render_to_view(
            &frame.world,
            &frame.input,
            RenderTargetView {
                view: &harness.view,
                format: NativeSceneTest::FORMAT,
                extent: harness.packet_target.extent(),
            },
        );
        assert!(
            matches!(result, Err(WgpuRenderError::Validation(message)) if message.contains("VERTEX_STORAGE"))
        );
        assert_eq!(promotion::scene(&mut harness).pipelines.counts(), [0; 4]);
        harness.renderer.check_errors().unwrap();
    }
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn mesh_pixels_follow_the_extracted_parallax_switch_after_live_camera_edits() {
    use crate::Camera;
    use nara_render_data::{ParallaxLayer2d, Pickable2d};
    let mut harness = NativeSceneTest::new();
    let mut app = visual::sprite_scene(&harness, Color::BLACK);
    app.add_plugins((AssetPlugin, ImagePlugin, Mesh2dPlugin))
        .unwrap();
    let world = app.world_mut().unwrap();
    let camera = world
        .query::<(nara_ecs::Entity, &Camera)>()
        .single(world)
        .unwrap()
        .0;
    world.entity_mut(camera).insert(Transform::from_xy(2., 0.));
    let rect = Mesh2dAsset::try_rect(Vec2::splat(2.), [0., 1., 0., 1.]).unwrap();
    let handle = nara_asset::add_asset(world, rect).unwrap();
    let mesh = world
        .spawn((
            Mesh2d::new(handle),
            Transform::IDENTITY,
            Pickable2d,
            ParallaxLayer2d {
                factor: Vec2::ONE,
                offset: Vec2::ZERO,
            },
        ))
        .id();
    for enabled in [true, false] {
        app.update_with_delta(Duration::ZERO).unwrap();
        let world = app.world_mut().unwrap();
        world
            .get_mut::<Camera>(camera)
            .unwrap()
            .flat_mut()
            .unwrap()
            .parallax = !enabled;
        let views = world.resource::<ExtractedViews>();
        let frame = harness.capture(world, views);
        harness
            .renderer
            .render_to_view(
                world,
                &frame.input,
                RenderTargetView {
                    view: &harness.view,
                    format: NativeSceneTest::FORMAT,
                    extent: harness.packet_target.extent(),
                },
            )
            .unwrap();
        let pixels = harness.read_pixels(&harness.target);
        for column in [2, 4] {
            let covered = column == if enabled { 4 } else { 2 };
            assert_eq!(pixels[2][column], if covered { GREEN } else { BLACK });
            let view = &views.as_slice()[0];
            let pose = crate::camera::parallax::entity_transform(world, mesh, view).unwrap();
            let center = view.world_to_viewport(pose.translation).unwrap();
            assert_eq!(center.x == column as f32, covered);
        }
    }
    harness.renderer.check_errors().unwrap();
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn water_offscreen_snapshot_reflects_and_refracts() {
    use crate::{WaterSplash2d, WaterSurface2d, water2d::tests::scene};
    use nara_render_host::{OffscreenRunner, OffscreenRunnerConfig};
    let (mut app, target) = scene();
    let world = app.world_mut().unwrap();
    // Vertical amber and turquoise landmarks sit above the line, with a red
    // submerged post for checking that refraction uses screen rather than mesh UVs.
    for (x, y, w, h, color) in [
        (-4., 1.5, 2., 3., Color::rgb(1., 0.36, 0.035)),
        (4., 2., 2., 4., Color::rgb(0.015, 0.9, 0.77)),
        (0., -2.5, 1., 5., Color::RED),
    ] {
        world.spawn((
            Sprite::from_color(Vec2::new(w, h), color),
            Transform::from_xy(x, y),
        ));
    }
    let entity = world
        .spawn(WaterSurface2d {
            reflection_strength: 0.85,
            ..WaterSurface2d::new(16., 5.)
        })
        .id();
    world.write_message(WaterSplash2d {
        entity,
        local_x: -1.,
        velocity: 12.,
        radius: 1.5,
    });
    let gpu = OffscreenRunner::request_gpu(None, None).unwrap();
    let mut runner =
        OffscreenRunner::new(gpu, app, Some(target), OffscreenRunnerConfig::default()).unwrap();
    let frame = runner.step_frames(8, Duration::from_millis(16)).unwrap();
    if let Some(path) = std::env::var_os("NARA_WATER_CAPTURE") {
        runner
            .write_primary_png(&frame, std::path::PathBuf::from(path))
            .unwrap();
    }
    let pixels = runner.readback_primary(&frame).unwrap();
    let pixel = |x: usize, y: usize| &pixels[(y * 640 + x) * 4..(y * 640 + x) * 4 + 3];
    assert!(pixel(160, 232)[0] > pixel(480, 232)[0] + 40);
    assert!(pixel(480, 232)[1] > pixel(160, 232)[1]);
    assert!(pixel(320, 280)[0] > pixel(260, 280)[0] + 30);
    runner.renderer_mut().check_errors().unwrap();
    runner.finish().unwrap();
}
