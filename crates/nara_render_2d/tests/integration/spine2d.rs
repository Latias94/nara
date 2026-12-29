//! Synthetic 4.3 export. Positions below are in player-local pixels, Y up.
use nara_app::{App, CoreStage, SimClock};
use nara_asset::{AssetPlugin, add_asset};
use nara_core::{Color, Vec2};
use nara_ecs::{Query, schedule::IntoScheduleConfigs};
use nara_render_2d::{Camera, FlatViewPlugin, sprite::Sprite, sprite_render::SpriteRenderPlugin};
use nara_render_core::{
    Extent2d, PostProcessMode, RenderImage2d, RenderImagePacket, RenderPlugin, RenderTarget,
    image::{ImageAsset, ImageColorSpace, ImageExtent, ImageFormat, ImagePreparePlugin},
};
use nara_render_data::{CameraProjection, Text2d, Text2dAnchor};
use nara_render_host::{OffscreenRunner, OffscreenRunnerConfig};
use nara_scene::spatial::{ChildOf, SpatialPlugin, Transform};
use nara_spine2d::{
    LoadLimits, Spine2dPlugin, SpineAsset, SpineBoneSocket2d, SpinePageTextures, SpinePlayer,
    SpineUpdateSet,
};
use std::{path::PathBuf, time::Duration};

const W: u32 = 800;
const H: u32 = 448;
const CLEAR: Color = Color::rgb(0.009, 0.016, 0.038);
const ATLAS: &str = "foil.png\nsize: 1,1\nfoil\nbounds: 0,0,1,1\n\nink.png\nsize: 4,1\npma: true\nink\nbounds: 0,0,4,1\n";
const EXPORT: &str = r#"{
 "skeleton":{"spine":"4.3.00"},
 "bones":[{"name":"root"},{"name":"head","parent":"root"},{"name":"beacon","parent":"head","x":38,"y":106}],
 "slots":[
  {"name":"fin","bone":"root","attachment":"foil","color":"fd8258ff"},
  {"name":"rib","bone":"root","attachment":"foil","color":"ffbd77ff"},
  {"name":"vent","bone":"root","attachment":"foil","color":"d95650ff"},
  {"name":"jet","bone":"root","attachment":"foil","color":"4bc6e6ff"},
  {"name":"nozzle","bone":"root","attachment":"foil","color":"213959ff"},
  {"name":"chassis","bone":"root","attachment":"foil","color":"33568cff"},
  {"name":"plate","bone":"root","attachment":"foil","color":"6599cfff"},
  {"name":"mast","bone":"head","attachment":"foil","color":"a0cafaff"},
  {"name":"ear","bone":"head","attachment":"foil","color":"46bebeff"},
  {"name":"earLight","bone":"head","attachment":"foil","color":"fda865ff"},
  {"name":"mask","bone":"head","attachment":"octagon"},
  {"name":"shell","bone":"head","attachment":"foil","color":"5fe6d6ff"},
  {"name":"rim","bone":"head","attachment":"foil","color":"c6fff0ff"},
  {"name":"chin","bone":"head","attachment":"foil","color":"2d9ba7ff"},
  {"name":"glass","bone":"head","attachment":"ink","dark":"26356a","color":"825de0cc"},
  {"name":"left","bone":"head","attachment":"foil","color":"adfffaff"},
  {"name":"right","bone":"head","attachment":"foil","color":"adfffaff"},
  {"name":"stripe","bone":"head","attachment":"foil","color":"ffd77cff"},
  {"name":"bar","bone":"root","attachment":"foil","color":"48709aff"},
  {"name":"plus","bone":"root","attachment":"foil","color":"f67842a0","blend":"additive"},
  {"name":"shade","bone":"root","attachment":"foil","color":"f67842a0","blend":"multiply"},
  {"name":"light","bone":"root","attachment":"foil","color":"f67842a0","blend":"screen"}
 ],
 "skins":[{"name":"default","attachments":{
  "fin":{"foil":{"type":"mesh","uvs":[0,0,1,0,1,1,0,1,0,0.8],"triangles":[0,1,2,2,3,0,3,4,0],"vertices":[-112,-12,-30,-34,-30,-62,-86,-62,-112,-48]}},
  "rib":{"foil":{"width":8,"height":24,"x":-86,"y":-40,"rotation":24}},
  "vent":{"foil":{"width":8,"height":24,"x":-71,"y":-40,"rotation":24}},
  "jet":{"foil":{"type":"mesh","uvs":[0,0,1,0,0.5,1],"triangles":[0,1,2],"vertices":[-19,-72,19,-72,0,-94]}},
  "nozzle":{"foil":{"width":56,"height":12,"y":-72}},
  "chassis":{"foil":{"width":98,"height":80,"y":-30}},
  "plate":{"foil":{"width":44,"height":12,"y":-60}},
  "mast":{"foil":{"width":5,"height":72,"x":38,"y":70}},
  "ear":{"foil":{"width":36,"height":64,"rotation":22,"x":-36,"y":47}},
  "earLight":{"foil":{"width":20,"height":16,"rotation":22,"x":-42,"y":63}},
  "mask":{"octagon":{"type":"clipping","end":"chin","vertexCount":8,"vertices":[-72,-24,-49,-48,49,-48,72,-24,72,24,49,48,-49,48,-72,24]}},
  "shell":{"foil":{"width":156,"height":108}},
  "rim":{"foil":{"width":156,"height":8,"y":44}},
  "chin":{"foil":{"width":156,"height":14,"y":-41}},
  "glass":{"ink":{"width":106,"height":46,"x":7,"y":5}},
  "left":{"foil":{"width":10,"height":22,"x":-12,"y":5}},
  "right":{"foil":{"width":10,"height":22,"x":36,"y":5}},
  "stripe":{"foil":{"width":28,"height":6,"x":-26,"y":-26}},
  "bar":{"foil":{"width":300,"height":38,"y":-124}},
  "plus":{"foil":{"width":88,"height":26,"x":-100,"y":-124}},
  "shade":{"foil":{"width":88,"height":26,"y":-124}},
  "light":{"foil":{"width":88,"height":26,"x":100,"y":-124}}
 }}],
 "animations":{"hover":{
  "bones":{"head":{"translate":[{}, {"time":1,"y":48}]}},
  "attachments":{"default":{"fin":{"foil":{"deform":[{}, {"time":1,"vertices":[-64,22,0,0,0,0,-24,0,-64,0]}]}}}}
 }}
}"#;

fn follow_beacon(
    players: Query<&SpinePlayer>,
    mut markers: Query<(&ChildOf, &SpineBoneSocket2d, &mut Transform)>,
) {
    for (parent, socket, mut transform) in &mut markers {
        let pose = socket.local(players.get(parent.parent()).unwrap()).unwrap();
        transform.translation = pose.translation.extend(0.);
    }
}

fn scene() -> (App, RenderImagePacket) {
    let mut app = App::new();
    app.add_plugins((
        AssetPlugin,
        SpatialPlugin,
        RenderPlugin::default(),
        FlatViewPlugin,
        ImagePreparePlugin,
        SpriteRenderPlugin,
        Spine2dPlugin,
    ))
    .unwrap();
    app.add_systems(CoreStage::Update, follow_beacon.after(SpineUpdateSet))
        .unwrap();
    let world = app.world_mut().unwrap();
    let target = RenderImagePacket::new(
        RenderImage2d::allocate_handle().unwrap(),
        Extent2d::new(W, H).unwrap(),
    )
    .unwrap()
    .with_post_process_mode(PostProcessMode::Disabled);
    world.spawn(
        Camera::default()
            .with_target(RenderTarget::Image(target.image()))
            .try_with_projection(CameraProjection::Orthographic {
                height: H as f32,
                zoom: 1.,
                near: 0.1,
                far: 1000.,
            })
            .unwrap()
            .with_clear_color(CLEAR),
    );
    // Two constant bands leave room for bilinear filtering at each probe.
    let black = [0, 0, 0, 192];
    let violet = [144, 48, 120, 192];
    let pages = [vec![255; 4], [black, black, violet, violet].concat()].map(|pixels| {
        add_asset(
            world,
            ImageAsset::new(
                ImageExtent::new((pixels.len() / 4) as u32, 1),
                ImageFormat::Rgba8,
                ImageColorSpace::Linear,
                pixels,
            )
            .unwrap(),
        )
        .unwrap()
    });
    let asset = SpineAsset::from_json(EXPORT, ATLAS, LoadLimits::default(), |p| {
        Some(SpinePageTextures::new(pages[p.index]))
    })
    .unwrap();
    let socket = SpineBoneSocket2d::new(&asset, "beacon").unwrap();
    let accent = Color::from_hex(0x70eadf);
    for sign in [1., -1.] {
        let cx = -190. * sign;
        let mut player = SpinePlayer::new(asset.clone(), SimClock::Virtual);
        player.skeleton_mut().set_scale_x(sign);
        player.set_animation(0, "hover", true);
        let parent = world.spawn((player, Transform::from_xy(cx, 0.))).id();
        world.spawn((
            ChildOf(parent),
            socket,
            Sprite::from_color(Vec2::splat(16.), Color::from_hex(0xffda68)).with_layer(2),
            Transform::from_rotation_z(std::f32::consts::FRAC_PI_4),
        ));
        for (offset, label) in [(-100., "ADD"), (0., "MULTIPLY"), (100., "SCREEN")] {
            world.spawn((
                Text2d {
                    anchor: Text2dAnchor::Center,
                    color: Color::from_hex(0xaec6df),
                    layer: 2,
                    ..Text2d::new(label)
                },
                Transform::from_xy(cx + sign * offset, -166.),
            ));
        }
        let title = if sign > 0. {
            "01   /   SPINE 4.3"
        } else {
            "02   /   MIRROR X"
        };
        world.spawn((
            Text2d {
                anchor: Text2dAnchor::Center,
                color: accent,
                layer: 2,
                font_size: 20.,
                ..Text2d::new(title)
            },
            Transform::from_xy(cx, 181.),
        ));
        for y in [-196., 156.] {
            world.spawn((
                Sprite::from_color(Vec2::new(300., 2.), Color::from_hex(0x284060)),
                Transform::from_xy(cx, y),
            ));
        }
    }
    (app, target)
}

// Independent sample locations follow the authored translation and deform
// slopes. None are derived from a mesh, pose or renderer readback.
fn verify(pixels: &[u8], frame: i32) {
    for sign in [1, -1] {
        let cx = W as i32 / 2 - 190 * sign;
        let check = |x: i32, y: i32, expected: Color| {
            let px = cx + x * sign;
            let py = H as i32 / 2 - y;
            let offset = 4 * (py * W as i32 + px) as usize;
            let actual = &pixels[offset..offset + 4];
            let target = expected.to_srgb_u8();
            assert!(
                actual.iter().zip(target).all(|(a, b)| a.abs_diff(b) <= 2),
                "frame {frame} at ({px},{py}) got {actual:?}, expected {target:?}"
            );
        };
        let y = frame * 3 / 2;
        let shell = Color::from_hex(0x5fe6d6);
        check(68, 18 + y, shell);
        check(68, 39 + y, CLEAR); // inside the region, outside its clipping polygon
        check(-26, -26 + y, Color::from_hex(0xffd77c));
        check(38, 106 + y, Color::from_hex(0xffda68));
        check(38, 120 + y, CLEAR);
        check(-112 - 2 * frame + 3, -43, Color::from_hex(0xfd8258));
        check(-112 - 2 * frame - 3, -43, CLEAR);
        // Work in straight linear RGB independently of the shader's PMA math.
        // The black band isolates dark tint, the colored band exercises both.
        let light = Color::from_hex(0x825de0);
        let dark = Color::from_hex(0x26356a);
        let a = 192. / 255. * 0.8;
        for (x, [r, g, b]) in [(-28, [0.; 3]), (46, [0.75, 0.25, 0.625])] {
            let over = |texel: f32, light: f32, dark: f32, dst: f32| {
                let tint = dark + texel * (light - dark);
                tint * a + dst * (1. - a)
            };
            check(
                x,
                5 + y,
                Color::rgb(
                    over(r, light.r, dark.r, shell.r),
                    over(g, light.g, dark.g, shell.g),
                    over(b, light.b, dark.b, shell.b),
                ),
            );
        }
        let base = Color::from_hex(0x48709a);
        let tint = Color::from_hex(0xf67842);
        let alpha = 160. / 255.;
        for x in [-100, 0, 100] {
            let blend = |src: f32, dst: f32| match x {
                -100 => dst + src * alpha,
                0 => dst * (1. - alpha + src * alpha),
                _ => 1. - (1. - dst) * (1. - src * alpha),
            };
            check(
                x,
                -124,
                Color::rgb(
                    blend(tint.r, base.r),
                    blend(tint.g, base.g),
                    blend(tint.b, base.b),
                ),
            );
        }
    }
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn spine2d_showcase() {
    let (app, target) = scene();
    let backend = match std::env::var("WGPU_BACKEND").as_deref() {
        Ok("dx12") => wgpu::Backends::DX12,
        _ if cfg!(target_os = "macos") => wgpu::Backends::METAL,
        _ => wgpu::Backends::VULKAN,
    };
    let gpu = OffscreenRunner::request_gpu(Some(backend), None).unwrap();
    let info = gpu.adapter().get_info();
    eprintln!("{:?} {}", info.backend, info.name);
    let mut runner = OffscreenRunner::new(
        gpu,
        app,
        Some(target),
        OffscreenRunnerConfig {
            warmup_frames: 4,
            assert_zero_steady_allocations: true,
            ..Default::default()
        },
    )
    .unwrap();
    let mut steady = 0;
    for frame in 1..=16 {
        let output = runner.step(Duration::from_micros(31250)).unwrap();
        if frame > 4 {
            let work = &output.report.work;
            assert_eq!(
                (work.created_buffer_calls, work.created_texture_calls),
                (0, 0)
            );
            assert!(work.total_uploaded_bytes > 0);
            steady += 1;
        }
        verify(&runner.readback_primary(&output).unwrap(), frame);
        if frame == 16
            && let Some(dir) = std::env::var_os("NARA_W120_ARTIFACT_DIR")
        {
            let dir = PathBuf::from(dir);
            std::fs::create_dir_all(&dir).unwrap();
            let filename = if info.backend == wgpu::Backend::Dx12 {
                "spine2d_showcase_dx12.png"
            } else {
                "spine2d_showcase.png"
            };
            runner
                .write_primary_png(&output, dir.join(filename))
                .unwrap();
        }
    }
    assert_eq!(steady, 12);
    eprintln!("{steady} animated steady frames, zero buffer and texture creations");
    runner.finish().unwrap();
}
