//! Native pixel oracles. The reference computes straight color first and performs
//! source-over coverage independently of the renderer's PMA shader and blend state.
use nara_app::App;
use nara_asset::{AssetPlugin, AssetSlot, Handle, add_asset};
use nara_core::{Color, Vec2, Vec3};
use nara_ecs::{Entity, World};
use nara_render_2d::{
    Camera, CanvasGroup2d, ClipMask2d, FlatViewPlugin, RenderLayers,
    lighting::Lighting2d,
    mesh2d::{
        AlphaEncoding2d as Encoding, DynamicBlend2d as Blend, DynamicDraw2d, DynamicMesh2d,
        DynamicVertex2d,
    },
    sprite::Sprite,
    sprite_render::SpriteRenderPlugin,
};
use nara_render_core::{
    Extent2d, PostProcessMode, RenderImage2d, RenderImagePacket, RenderPlugin, RenderTarget,
    image::{ImageAsset, ImageColorSpace, ImageExtent, ImageFormat, ImagePreparePlugin},
};
use nara_render_data::{CameraProjection, DirectionalLight2d};
use nara_render_host::{OffscreenRunner, OffscreenRunnerConfig};
use nara_scene::spatial::{ChildOf, RenderOrder2d, SpatialPlugin, Transform, Visibility};
use std::{path::PathBuf, time::Duration};

const WIDTH: u32 = 800;
const HEIGHT: u32 = 480;
const STEP: Duration = Duration::from_millis(16);
const BLENDS: [Blend; 4] = [
    Blend::Normal,
    Blend::Additive,
    Blend::Multiply,
    Blend::Screen,
];
const BG: [f32; 4] = [0.04, 0.085, 0.145, 1.];
const TEXEL: [u8; 4] = [210, 60, 135, 170];
const PMA: [u8; 4] = [140, 40, 90, 170];
const INDICES: [u32; 6] = [0, 1, 2, 2, 1, 3];
type Rgba = [f32; 4];
fn scene(clear: Color) -> (App, RenderImagePacket, Entity) {
    let mut app = App::new();
    app.add_plugins((
        AssetPlugin,
        SpatialPlugin,
        RenderPlugin::default(),
        FlatViewPlugin,
        ImagePreparePlugin,
        SpriteRenderPlugin,
    ))
    .unwrap();
    let target = RenderImagePacket::new(
        RenderImage2d::allocate_handle().unwrap(),
        Extent2d::new(WIDTH, HEIGHT).unwrap(),
    )
    .unwrap()
    .with_post_process_mode(PostProcessMode::Disabled);
    let camera = Camera::default()
        .with_target(RenderTarget::Image(target.image()))
        .try_with_projection(CameraProjection::Orthographic {
            height: HEIGHT as f32,
            zoom: 1.,
            near: 0.1,
            far: 1000.,
        })
        .unwrap()
        .with_clear_color(clear);
    let id = app.world_mut().unwrap().spawn(camera).id();
    (app, target, id)
}
fn start(app: App, target: RenderImagePacket) -> OffscreenRunner {
    let backend = match std::env::var("WGPU_BACKEND").as_deref() {
        Ok("dx12") => wgpu::Backends::DX12,
        _ if cfg!(target_os = "macos") => wgpu::Backends::METAL,
        _ => wgpu::Backends::VULKAN,
    };
    let gpu = OffscreenRunner::request_gpu(Some(backend), None).unwrap();
    let info = gpu.adapter().get_info();
    eprintln!("{:?} {}", info.backend, info.name);
    assert!(gpu.capabilities().compute_shaders);
    OffscreenRunner::new(gpu, app, Some(target), OffscreenRunnerConfig::default()).unwrap()
}
fn edit(runner: &mut OffscreenRunner, edit: impl FnOnce(&mut World)) {
    let result = runner
        .runtime_mut()
        .with_driver_scope(|scope| scope.with_world_mut(edit))
        .unwrap();
    assert!(result.post_operation_fault.is_none());
}
fn texture(world: &mut World, texels: &[[u8; 4]]) -> Handle<ImageAsset> {
    add_asset(
        world,
        ImageAsset::new(
            ImageExtent::new(texels.len() as u32, 1),
            ImageFormat::Rgba8,
            ImageColorSpace::Linear,
            texels.as_flattened().to_vec(),
        )
        .unwrap(),
    )
    .unwrap()
}
fn pixel(pixels: &[u8], x: u32, y: u32) -> [u8; 4] {
    let i = ((y * WIDTH + x) * 4) as usize;
    pixels[i..i + 4].try_into().unwrap()
}
fn encode(linear: Rgba) -> [u8; 4] {
    std::array::from_fn(|i| {
        let v = linear[i].clamp(0., 1.);
        let encoded = if i == 3 {
            v
        } else if v <= 0.0031308 {
            12.92 * v
        } else {
            1.055 * v.powf(1. / 2.4) - 0.055
        };
        (encoded * 255.).round() as u8
    })
}
#[track_caller]
fn check(pixels: &[u8], x: u32, y: u32, expected: Rgba) {
    let actual = pixel(pixels, x, y);
    let expected = encode(expected);
    assert!(
        actual.iter().zip(expected).all(|(a, b)| a.abs_diff(b) <= 2),
        "({x},{y}) actual {actual:?}, expected {expected:?}"
    );
}
fn composite(mode: Blend, src: Rgba, dst: Rgba) -> Rgba {
    let a = src[3];
    std::array::from_fn(|i| {
        if i == 3 {
            return a + dst[3] * (1. - a);
        }
        let s = src[i] * a;
        let d = dst[i];
        match mode {
            Blend::Normal => s + d * (1. - a),
            Blend::Additive => s + d,
            Blend::Multiply => d * (1. - a + s),
            Blend::Screen => 1. - (1. - d) * (1. - s),
        }
    })
}
fn quad(center: [f32; 2], size: [f32; 2], color: Rgba) -> [DynamicVertex2d; 4] {
    [[0., 0.], [1., 0.], [0., 1.], [1., 1.]].map(|[u, v]| DynamicVertex2d {
        position: [
            center[0] + size[0] * (u - 0.5),
            center[1] + size[1] * (0.5 - v),
        ],
        uv: [u, v],
        color,
        dark_color: [0.; 4],
    })
}
fn gradient(u: f32, v: f32) -> (Rgba, [f32; 3]) {
    (
        [
            1. - 0.84 * u,
            0.24 + 0.7 * u,
            0.12 + 0.86 * u,
            0.9 - 0.55 * v,
        ],
        [0.08 + 0.5 * v, 0.95 - 0.74 * v, 0.32 + 0.35 * u],
    )
}
fn reference(u: f32, v: f32, two: bool) -> Rgba {
    let (light, dark) = gradient(u, v);
    let tex = TEXEL.map(|v| v as f32 / 255.);
    std::array::from_fn(|i| {
        if i == 3 {
            light[i] * tex[i]
        } else {
            light[i] * tex[i] + if two { (1. - tex[i]) * dark[i] } else { 0. }
        }
    })
}

fn matrix_labels(world: &mut World) {
    use nara_render_data::{Text2d, Text2dAnchor};
    let mut label = |text: &str, x: f32, y: f32, color: Color| {
        world.spawn((
            Text2d {
                anchor: Text2dAnchor::TopLeft,
                color,
                layer: 2,
                ..Text2d::new(text)
            },
            Transform::from_xy(x - 400., 240. - y),
        ));
    };
    let accent = Color::rgb(0.24, 0.9, 0.84);
    label("DYNAMIC MESH 2D", 20., 18., accent);
    label("LINEAR RGB  /  RGBA8", 540., 18., Color::WHITE);
    for (col, name) in ["NORMAL", "ADDITIVE", "MULTIPLY", "SCREEN"]
        .into_iter()
        .enumerate()
    {
        label(name, 164. + 158. * col as f32, 58., Color::WHITE);
    }
    for row in 0..4 {
        let y = 106. + row as f32 * 96.;
        label(if row < 2 { "LIGHT" } else { "LIGHT+DARK" }, 20., y, accent);
        label(
            if row % 2 == 0 { "STRAIGHT" } else { "PMA" },
            20.,
            y + 22.,
            Color::WHITE,
        );
    }
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn dynamic_mesh2d_gradient_matrix() {
    let (mut app, target, camera) = scene(Color::rgb(BG[0], BG[1], BG[2]));
    let world = app.world_mut().unwrap();
    matrix_labels(world);
    let textures = [texture(world, &[TEXEL]), texture(world, &[PMA])];
    let mut mesh = DynamicMesh2d::default();
    mesh.begin_write();
    for row in 0..4 {
        for (column, mode) in BLENDS.into_iter().enumerate() {
            let id = (4 * row + column) as u32;
            let mut vertices = quad(
                [column as f32 * 158. - 164., 112. - row as f32 * 96.],
                [144., 84.],
                [0.; 4],
            );
            for vertex in &mut vertices {
                let [u, v] = vertex.uv;
                let (light, [r, g, b]) = gradient(u, v);
                vertex.color = light;
                vertex.dark_color = [r, g, b, 0.];
            }
            mesh.extend_vertices(&vertices);
            mesh.extend_indices(&INDICES.map(|i| i + 4 * id));
            let mut draw = DynamicDraw2d::new(textures[row % 2], id * 6, 6);
            draw.alpha_encoding = [Encoding::Straight, Encoding::Premultiplied][row % 2];
            draw.blend = mode;
            draw.two_color = row >= 2;
            mesh.push_draw(draw);
        }
    }
    mesh.finish_write().unwrap();
    world.spawn(mesh);
    let mut runner = start(app, target);
    for background in [BG, [0.; 4]] {
        if background[3] == 0. {
            edit(&mut runner, |w| {
                w.get_mut::<Camera>(camera).unwrap().clear_color = Some(Color::TRANSPARENT)
            });
        }
        let output = runner.step(STEP).unwrap();
        let pixels = runner.readback_primary(&output).unwrap();
        for row in 0..4 {
            for (column, mode) in BLENDS.into_iter().enumerate() {
                for x in [2, 37, 70, 109, 141] {
                    for y in [3, 43, 80] {
                        let source =
                            reference((x as f32 + 0.5) / 144., (y as f32 + 0.5) / 84., row >= 2);
                        check(
                            &pixels,
                            164 + column as u32 * 158 + x,
                            86 + row * 96 + y,
                            composite(mode, source, background),
                        );
                    }
                }
            }
        }
        if background == BG
            && let Some(dir) = std::env::var_os("NARA_W120_ARTIFACT_DIR")
        {
            let dir = PathBuf::from(dir);
            std::fs::create_dir_all(&dir).unwrap();
            runner
                .write_primary_png(&output, dir.join("dynamic_mesh2d_matrix.png"))
                .unwrap();
        }
    }
    runner.finish().unwrap();
}
const A: Rgba = [0.86, 0.42, 0.25, 1.];
const B: Rgba = [0.4, 0.8, 0.55, 0.77];
const C: Rgba = [0.12, 0.58, 0.92, 0.42];
fn illuminated([r, g, b, a]: Rgba, f: f32) -> Rgba {
    [r * f, g * f, b * f, a]
}
fn sprite([r, g, b, a]: Rgba) -> Sprite {
    Sprite::from_color(Vec2::splat(300.), Color::rgba(r, g, b, a))
}
fn middle(
    texture: Handle<ImageAsset>,
    mode: Blend,
    normal: Option<Handle<ImageAsset>>,
    flipped: bool,
) -> DynamicMesh2d {
    let mut mesh = DynamicMesh2d::default();
    mesh.begin_write();
    let mut vertices = quad([0.; 2], [300.; 2], B);
    let mut draw = DynamicDraw2d::new(texture, 0, 6);
    draw.blend = mode;
    if let Some(map) = normal {
        draw.lit = true;
        draw.normal_texture = Some(AssetSlot::handle(map));
        draw.normal_uv_bounds = [0., 0., 0.5, 1.];
        // Sample right against the atlas boundary. The second texel faces away.
        for vertex in &mut vertices {
            vertex.uv[0] = 0.45
                + 0.05
                    * if flipped {
                        1. - vertex.uv[0]
                    } else {
                        vertex.uv[0]
                    };
        }
    }
    mesh.extend_vertices(&vertices);
    mesh.extend_indices(&INDICES);
    mesh.push_draw(draw);
    mesh.finish_write().unwrap();
    mesh
}
fn middle_source(factor: f32) -> Rgba {
    let t = TEXEL.map(|x| x as f32 / 255.);
    illuminated(std::array::from_fn(|i| t[i] * B[i]), factor)
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn dynamic_mesh2d_destination_blends_force_painter_order() {
    // No canvas, normal, MSAA or receiver surface to independently force forward rendering.
    let (mut app, target, camera) = scene(Color::TRANSPARENT);
    let world = app.world_mut().unwrap();
    world.entity_mut(camera).insert(Lighting2d {
        ambient: Color::rgb(0.5, 0.5, 0.5),
    });
    let tex = texture(world, &[TEXEL]);
    world.spawn(sprite(A));
    let id = world.spawn(middle(tex, Blend::Multiply, None, false)).id();
    world.spawn(sprite(C));
    let mut runner = start(app, target);
    for mode in [Blend::Multiply, Blend::Screen] {
        edit(&mut runner, |w| {
            w.entity_mut(id).insert(middle(tex, mode, None, false));
        });
        let output = runner.step(STEP).unwrap();
        let pixels = runner.readback_primary(&output).unwrap();
        let ab = composite(mode, middle_source(1.), illuminated(A, 0.5));
        check(
            &pixels,
            400,
            240,
            composite(Blend::Normal, illuminated(C, 0.5), ab),
        );
    }
    runner.finish().unwrap();
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn dynamic_mesh2d_canvas_atlas_tangent_and_lighting() {
    let (mut app, target, camera) = scene(Color::TRANSPARENT);
    let world = app.world_mut().unwrap();
    world.entity_mut(camera).insert(Lighting2d {
        ambient: Color::rgb(0.2, 0.2, 0.2),
    });
    world.spawn(DirectionalLight2d {
        direction: Vec2::NEG_X,
        elevation: 0.,
        casts_shadows: false,
        intensity: 0.6,
        ..Default::default()
    });
    let tex = texture(world, &[TEXEL]);
    let normal = texture(world, &[[255, 128, 128, 255], [0, 128, 128, 255]]);
    let group = world
        .spawn(CanvasGroup2d {
            opacity: 0.65,
            ..Default::default()
        })
        .id();
    let clip = world
        .spawn((
            ClipMask2d {
                size: Vec2::splat(180.),
                corner_radius: 32.,
                inverted: false,
            },
            ChildOf(group),
        ))
        .id();
    // Deliberately spawn C first. The inherited painter coordinates must win.
    world.spawn((sprite(C).with_layer(2), ChildOf(clip)));
    let id = world
        .spawn((
            middle(tex, Blend::Multiply, Some(normal), false),
            RenderOrder2d {
                layer: 1,
                ..Default::default()
            },
            ChildOf(clip),
        ))
        .id();
    world.spawn((sprite(A), ChildOf(clip)));
    let mut runner = start(app, target);
    for flip in [false, true] {
        for negative in [false, true] {
            let x = if negative { -1. } else { 1. };
            edit(&mut runner, |w| {
                w.entity_mut(id).insert((
                    middle(tex, Blend::Multiply, Some(normal), flip),
                    Transform::IDENTITY.with_scale(Vec3::new(x, 1., 1.)),
                ));
            });
            let output = runner.step(STEP).unwrap();
            let pixels = runner.readback_primary(&output).unwrap();
            let factor = if flip == negative { 0.8 } else { 0.2 };
            let ab = composite(Blend::Multiply, middle_source(factor), illuminated(A, 0.8));
            let expected = composite(Blend::Normal, illuminated(C, 0.8), ab).map(|v| v * 0.65);
            check(&pixels, 400, 240, expected);
            check(&pixels, 470, 240, expected);
            check(&pixels, 485, 325, [0.; 4]);
            check(&pixels, 502, 240, [0.; 4]);
        }
    }
    runner.finish().unwrap();
}

fn animate(mesh: &mut DynamicMesh2d, textures: [Handle<ImageAsset>; 2], step: u32) {
    let shift = step as f32 * 3.;
    mesh.begin_write();
    for i in 0..2 {
        let mut vertices = quad([i as f32 * 110. - 55., 0.], [138., 112.], B);
        vertices[0].position[0] += shift;
        vertices[1].position[1] -= shift * 0.5;
        mesh.extend_vertices(&vertices);
        mesh.extend_indices(&INDICES.map(|v| v + 4 * i));
    }
    // Reversed ranges overlap in the middle. Texture sorting changes the result.
    mesh.push_draw(DynamicDraw2d::new(textures[1], 6, 6));
    mesh.push_draw(DynamicDraw2d::new(textures[0], 0, 6));
    mesh.finish_write().unwrap();
}
#[test]
#[ignore = "requires a native WGPU adapter"]
fn dynamic_mesh2d_shared_ranges_deform_without_gpu_allocations() {
    let (mut app, target, _) = scene(Color::TRANSPARENT);
    let world = app.world_mut().unwrap();
    let other = [36, 212, 108, 165];
    let tex = [texture(world, &[TEXEL]), texture(world, &[other])];
    let ids = [-180., 180.].map(|x| {
        let mut mesh = DynamicMesh2d::default();
        animate(&mut mesh, tex, 0);
        world.spawn((mesh, Transform::from_xy(x, 0.))).id()
    });
    let mut runner = start(app, target);
    runner.step_frames(6, STEP).unwrap();
    for frame in 1..=16 {
        edit(&mut runner, |w| {
            for (i, id) in ids.into_iter().enumerate() {
                animate(
                    &mut w.get_mut::<DynamicMesh2d>(id).unwrap(),
                    tex,
                    if i == 0 { frame } else { 17 - frame },
                );
            }
        });
        let output = runner.step(STEP).unwrap();
        let work = &output.report.work;
        assert_eq!(
            (work.created_buffer_calls, work.created_texture_calls),
            (0, 0),
            "frame {frame}"
        );
        // FrameRingBuffer tracks all three streams in the submission upload total.
        assert_eq!(work.total_uploaded_bytes, 16 * 48 + 24 * 4 + 4 * 64);
        assert_eq!(work.issued_buffer_write_calls, 3);
        if frame == 16 {
            eprintln!("steady frame {frame} {work:?}");
        }
        let pixels = runner.readback_primary(&output).unwrap();
        let red = middle_source(1.);
        let green = std::array::from_fn(|i| other[i] as f32 / 255. * B[i]);
        let left = composite(Blend::Normal, red, [0.; 4]);
        let right = composite(Blend::Normal, green, [0.; 4]);
        for center in [220, 580] {
            check(&pixels, center - 60, 240, left);
            check(&pixels, center + 60, 240, right);
            check(&pixels, center, 272, composite(Blend::Normal, red, right));
        }
        if frame == 1 || frame == 16 {
            check(&pixels, 112, 196, if frame == 1 { left } else { [0.; 4] });
            check(&pixels, 472, 196, if frame == 1 { [0.; 4] } else { left });
        }
    }
    edit(&mut runner, |w| {
        w.get_mut::<DynamicMesh2d>(ids[0])
            .unwrap()
            .begin_write()
            .finish_write()
            .unwrap();
        w.entity_mut(ids[1]).insert(Transform::from_xy(1200., 0.));
    });
    let culled = runner.step(STEP).unwrap();
    assert_eq!(culled.report.work.total_uploaded_bytes, 0);
    assert!(
        runner
            .readback_primary(&culled)
            .unwrap()
            .iter()
            .all(|&v| v == 0)
    );
    drop(culled);
    edit(&mut runner, |w| {
        animate(&mut w.get_mut::<DynamicMesh2d>(ids[0]).unwrap(), tex, 0);
        w.entity_mut(ids[1]).insert(Transform::IDENTITY);
        w.entity_mut(ids[0]).insert(Visibility::Hidden);
        w.entity_mut(ids[1]).insert(RenderLayers::layer(3));
    });
    let output = runner.step(STEP).unwrap();
    let pixels = runner.readback_primary(&output).unwrap();
    assert!(pixels.iter().all(|&v| v == 0));
    drop(output);
    runner.finish().unwrap();
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn dynamic_mesh2d_preserves_split_sprite_mask_cutoff() {
    use nara_render_2d::material::AlphaMode;

    let (mut app, target, _) = scene(Color::TRANSPARENT);
    let world = app.world_mut().unwrap();
    let mask = texture(world, &[[255, 0, 0, 64], [0, 255, 0, 192]]);
    // Sub-order changes painter depth without changing the sprite batch key.
    for sub_order in [-1., 1.] {
        world.spawn((
            Sprite::from_image(mask, Vec2::splat(200.))
                .with_alpha_mode(AlphaMode::Mask { cutoff: 0.5 }),
            Transform::from_xy(sub_order * 250., 0.),
            RenderOrder2d {
                sub_order,
                ..Default::default()
            },
        ));
    }
    let tex = texture(world, &[TEXEL]);
    world.spawn(middle(tex, Blend::Normal, None, false));
    let mut runner = start(app, target);
    let output = runner.step(STEP).unwrap();
    let pixels = runner.readback_primary(&output).unwrap();
    check(
        &pixels,
        400,
        240,
        composite(Blend::Normal, middle_source(1.), [0.; 4]),
    );
    assert_eq!(pixel(&pixels, 90, 240), [0; 4]);
    assert_eq!(pixel(&pixels, 210, 240), [0, 255, 0, 255]);
    for x in 50..250 {
        assert_eq!(
            pixel(&pixels, x, 240),
            pixel(&pixels, x + 500, 240),
            "x={x}"
        );
    }
    runner.finish().unwrap();
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn dynamic_mesh2d_rejects_partial_pool_under_sprite_pressure() {
    use nara_render_core::gpu::{RenderMemoryBudget, WgpuRenderError, poll_gpu};
    use nara_render_host::OffscreenRunnerError;

    let (mut app, target, _) = scene(Color::TRANSPARENT);
    let world = app.world_mut().unwrap();
    world.insert_resource(RenderMemoryBudget {
        frame_ring_max_slots: Some(3),
        ..RenderMemoryBudget::for_target()
    });
    let tex = texture(world, &[TEXEL]);
    let sprite_id = world.spawn(sprite(A)).id();
    world.spawn(middle(tex, Blend::Normal, None, false));
    let mut runner = start(app, target);
    let error = runner
        .step(STEP)
        .err()
        .expect("sprite must occupy a pooled slot");
    assert!(
        matches!(
            error,
            OffscreenRunnerError::Gpu(WgpuRenderError::Capacity(_))
        ),
        "{error:?}"
    );
    // Only the sprite's 56-byte instance (one rounded staging/destination pair)
    // may be retained. The failed frame retires that upload asynchronously.
    assert_eq!(
        runner.renderer().vram_ledger().frame_ring.value(),
        Some(&128)
    );
    poll_gpu(runner.renderer().context(), None, Duration::from_secs(20)).unwrap();
    // The same three slots suffice for the mesh alone after retirement.
    edit(&mut runner, |world| {
        world.entity_mut(sprite_id).insert(Visibility::Hidden);
    });
    runner.step(STEP).unwrap();
    let output = runner.step(STEP).unwrap();
    assert_eq!(output.report.work.created_buffer_calls, 0);
    assert_eq!(output.report.work.issued_buffer_write_calls, 3);
    assert_eq!(output.report.work.total_uploaded_bytes, 4 * 48 + 6 * 4 + 64);
    let pixels = runner.readback_primary(&output).unwrap();
    check(
        &pixels,
        400,
        240,
        composite(Blend::Normal, middle_source(1.), [0.; 4]),
    );
    runner.finish().unwrap();
}

fn single_quad(draw: DynamicDraw2d, dark: Rgba) -> DynamicMesh2d {
    let mut mesh = DynamicMesh2d::default();
    let mut vertices = quad([0.; 2], [200.; 2], [1.; 4]);
    for vertex in &mut vertices {
        vertex.dark_color = dark;
    }
    mesh.begin_write();
    mesh.extend_vertices(&vertices);
    mesh.extend_indices(&INDICES);
    mesh.push_draw(draw);
    mesh.finish_write().unwrap();
    mesh
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn dynamic_mesh2d_matches_sprite_sampling_translucent_render_target() {
    use nara_render_core::RenderImageTargets;

    let (mut app, target, _) = scene(Color::TRANSPARENT);
    let source = RenderImagePacket::new(RenderImage2d::allocate_handle().unwrap(), target.extent())
        .unwrap()
        .with_post_process_mode(PostProcessMode::Disabled);
    let world = app.world_mut().unwrap();
    world.resource_mut::<RenderImageTargets>().insert(source);
    world.spawn(
        Camera::default()
            .with_target(RenderTarget::Image(source.image()))
            .with_render_layers(RenderLayers::layer(1))
            .with_clear_color(Color::rgba(1., 0.5, 0.25, 0.5)),
    );
    world.spawn((
        Sprite::from_image(source.image(), Vec2::splat(200.)),
        Transform::from_xy(-150., 0.),
    ));
    world.spawn((
        single_quad(DynamicDraw2d::new(source.image(), 0, 6), [0.; 4]),
        Transform::from_xy(150., 0.),
    ));
    let mut runner = start(app, target);
    let output = runner.step(STEP).unwrap();
    let pixels = runner.readback_primary(&output).unwrap();
    check(&pixels, 250, 240, [0.5, 0.25, 0.125, 0.5]);
    assert_eq!(pixel(&pixels, 550, 240), pixel(&pixels, 250, 240));
    runner.finish().unwrap();
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn dynamic_mesh2d_transparent_pma_has_no_dark_tint() {
    let (mut app, target, _) = scene(Color::TRANSPARENT);
    let world = app.world_mut().unwrap();
    let tex = texture(world, &[[0; 4], [255; 4]]);
    let mut draw = DynamicDraw2d::new(tex, 0, 6);
    draw.two_color = true;
    draw.alpha_encoding = Encoding::Premultiplied;
    world.spawn(single_quad(draw, [1., 0.5, 0.25, 0.]));
    let mut runner = start(app, target);
    let output = runner.step(STEP).unwrap();
    let pixels = runner.readback_primary(&output).unwrap();
    assert_eq!(pixel(&pixels, 340, 240), [0; 4]);
    assert_eq!(pixel(&pixels, 460, 240), [255; 4]);
    runner.finish().unwrap();
}
