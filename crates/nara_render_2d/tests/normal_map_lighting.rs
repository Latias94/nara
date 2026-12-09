#![cfg(all(
    feature = "sprite-render",
    feature = "wgpu",
    not(target_family = "wasm")
))]

use std::{collections::BTreeMap, f32::consts::FRAC_PI_2, time::Duration};

use nara_app::{App, RuntimeInstance};
use nara_asset::{AssetPlugin, Handle, add_asset};
use nara_core::{Color, Vec2, Vec3};
use nara_ecs::World;
use nara_render_2d::{
    Camera2d, Camera2dPlugin,
    gpu::{MaterialDrawDiagnostics2d, SpriteTilePass},
    lighting::{
        LightOccluder2d, LightShadow2d, Lighting2d, LightingDefaults2d, PointLight2d, SpotLight2d,
    },
    material::{
        AlphaMode2d, Material2dDeclaration, Material2dGeneration, MaterialParameters,
        MaterialTextureDeclaration, Vec4,
    },
    sprite::Sprite,
    sprite_render::SpriteRenderPlugin,
};
use nara_render_core::{
    Extent2d, ExtractedViews, PostProcessMode, RenderImage2d, RenderImagePacket,
    RenderImageTargets, RenderPlugin, RenderTarget, build_image_render_frame_packet,
    gpu::{
        GpuContext, RenderInput, Renderer, WgpuNativeWorkStats, readback_rgba8, write_rgba8_png,
    },
    image::{ImageAsset, ImageColorSpace, ImageExtent, ImageFormat, ImagePreparePlugin},
};
use nara_scene::spatial::{SpatialPlugin, Transform2d};

const WIDTH: u32 = 192;
const HEIGHT: u32 = 160;
const VIEW_HEIGHT: f32 = 8.0;
const PIXELS_PER_UNIT: f32 = HEIGHT as f32 / VIEW_HEIGHT;

#[test]
#[ignore = "requires a native Vulkan adapter"]
fn point_light_reverses_relief_and_respects_sprite_orientation() {
    let (mut app, image) = fixture();
    let world = app.world_mut().unwrap();
    let (albedo, sphere) = sphere_images(world);
    let side = image_asset(
        world,
        2,
        1,
        [
            normal_pixel(Vec3::new(-0.96, 0.0, 0.28)),
            normal_pixel(Vec3::new(0.96, 0.0, 0.28)),
        ],
    );
    let tilted = image_asset(world, 1, 1, [normal_pixel(Vec3::new(-0.96, 0.0, 0.28))]);
    let up = image_asset(world, 1, 1, [normal_pixel(Vec3::new(0.0, 0.96, 0.28))]);
    let sprite = world
        .spawn(Sprite::from_texture(albedo, Vec2::splat(5.0)).with_normal_map(sphere))
        .id();
    let light = world
        .spawn((
            PointLight2d {
                radius: 10.0,
                intensity: 2.1,
                ..Default::default()
            },
            Transform2d::from_xy(-3.8, 0.0),
        ))
        .id();
    let mut probe = Probe::new(app, image);
    let (left, _) = probe.frame();
    probe.edit(|world| world.get_mut::<Transform2d>(light).unwrap().translation.x = 3.8);
    let (right, _) = probe.frame();
    let left_pair = [red(&left, -1.5, 0.0), red(&left, 1.5, 0.0)];
    let right_pair = [red(&right, -1.5, 0.0), red(&right, 1.5, 0.0)];
    assert!(
        left_pair[0].saturating_sub(left_pair[1]) > 60,
        "left light: {left_pair:?}"
    );
    assert!(
        right_pair[1].saturating_sub(right_pair[0]) > 60,
        "right light: {right_pair:?}"
    );
    assert!(left_pair[0].abs_diff(right_pair[1]) <= 4);
    assert!(left_pair[1].abs_diff(right_pair[0]) <= 4);

    // A uniform tilted map isolates the normal transform from the UV reversal itself.
    probe.edit(|world| {
        *world.get_mut::<Sprite>(sprite).unwrap() =
            Sprite::from_color(Vec2::splat(4.8), Color::rgb(0.65, 0.43, 0.20))
                .with_normal_map(tilted);
        world.get_mut::<Transform2d>(light).unwrap().translation.x = -3.8;
    });
    let (facing, _) = probe.frame();
    probe.edit(|world| world.get_mut::<Sprite>(sprite).unwrap().flip_x = true);
    let (flip_x, _) = probe.frame();
    let horizontal = [red(&facing, 0.0, 0.0), red(&flip_x, 0.0, 0.0)];
    assert!(
        horizontal[0].saturating_sub(horizontal[1]) > 60,
        "flip X: {horizontal:?}"
    );

    probe.edit(|world| {
        let mut sprite = world.get_mut::<Sprite>(sprite).unwrap();
        sprite.flip_x = false;
        sprite.normal_map = Some(up);
        world.get_mut::<Transform2d>(light).unwrap().translation = Vec2::new(0.0, 3.8);
    });
    let (facing, _) = probe.frame();
    probe.edit(|world| world.get_mut::<Sprite>(sprite).unwrap().flip_y = true);
    let (flip_y, _) = probe.frame();
    let vertical = [red(&facing, 0.0, 0.0), red(&flip_y, 0.0, 0.0)];
    assert!(
        vertical[0].saturating_sub(vertical[1]) > 60,
        "flip Y: {vertical:?}"
    );

    probe.edit(|world| {
        let mut sprite = world.get_mut::<Sprite>(sprite).unwrap();
        sprite.flip_y = false;
        sprite.normal_map = Some(side);
        world.get_mut::<Transform2d>(light).unwrap().translation = Vec2::new(0.0, -3.8);
    });
    let (unrotated, _) = probe.frame();
    probe.edit(|world| world.get_mut::<Transform2d>(sprite).unwrap().rotation = FRAC_PI_2);
    let (rotated, _) = probe.frame();
    let before = red(&unrotated, 0.0, -1.3);
    let rotated_pair = [red(&rotated, 0.0, -1.3), red(&rotated, 0.0, 1.3)];
    assert!(
        rotated_pair[0].saturating_sub(rotated_pair[1]) > 60,
        "90° rotation: {rotated_pair:?}"
    );
    assert!(
        rotated_pair[0].saturating_sub(before) > 30,
        "rotated {rotated_pair:?}, original {before}"
    );
    eprintln!(
        "point light red probes left={left_pair:?} right={right_pair:?} flip_x={horizontal:?} flip_y={vertical:?} rotated_bottom_top={rotated_pair:?} (unrotated bottom={before})"
    );

    if let Some(path) = std::env::var_os("NARA_2D_NORMAL_MAP_CAPTURE") {
        let stride = WIDTH as usize * 4;
        let mut pixels = Vec::new();
        for row in 0..HEIGHT as usize {
            for panel in [&left, &right, &rotated] {
                pixels.extend_from_slice(&panel[row * stride..(row + 1) * stride]);
            }
        }
        write_rgba8_png(path, 3 * WIDTH, HEIGHT, &pixels).unwrap();
    }
    probe.runtime.finish().unwrap();
}

#[test]
#[ignore = "requires a native Vulkan adapter"]
fn spotlight_penumbra_and_flat_sprites_survive_normal_lighting() {
    let (mut app, image) = fixture();
    let world = app.world_mut().unwrap();
    let normal = image_asset(world, 1, 1, [normal_pixel(Vec3::new(-0.68, 0.0, 0.73))]);
    world.spawn(Sprite::from_color(
        Vec2::splat(12.0),
        Color::rgb(0.36, 0.38, 0.42),
    ));
    let sprite = world
        .spawn((
            Sprite::from_color(Vec2::new(4.7, 7.8), Color::rgba(0.8, 0.55, 0.32, 0.72))
                .with_layer(1),
            Transform2d::from_xy(2.0, 0.0),
        ))
        .id();
    let light = world
        .spawn((
            SpotLight2d {
                radius: 13.0,
                intensity: 1.8,
                inner_angle: 0.38,
                outer_angle: 0.55,
                ..Default::default()
            },
            LightShadow2d {
                source_radius: 0.65,
                ..Default::default()
            },
            Transform2d::from_xy(-3.6, 0.0),
        ))
        .id();
    world.spawn((
        LightOccluder2d {
            half_extents: Vec2::new(0.18, 0.39),
        },
        Transform2d::from_xy(-1.6, 0.0),
    ));
    let mut probe = Probe::new(app, image);
    let (baseline, _) = probe.frame();
    for _ in 0..3 {
        let (warm, work) = probe.frame();
        assert_eq!(warm, baseline);
        assert_no_allocations(work);
    }
    probe.edit(|world| world.get_mut::<Sprite>(sprite).unwrap().normal_map = Some(normal));
    let (shadowed, _) = probe.frame();
    for (flat_row, mixed_row) in baseline
        .chunks_exact(WIDTH as usize * 4)
        .zip(shadowed.chunks_exact(WIDTH as usize * 4))
    {
        assert_eq!(flat_row[..80 * 4], mixed_row[..80 * 4]);
    }
    for _ in 0..3 {
        let (warm, work) = probe.frame();
        assert_eq!(warm, shadowed);
        assert_no_allocations(work);
    }
    probe.edit(|world| world.get_mut::<LightShadow2d>(light).unwrap().casts_shadows = false);
    let (open, _) = probe.frame();
    let blocked = red(&shadowed, 2.5, 0.0);
    let unblocked = red(&open, 2.5, 0.0);
    let outside = red(&open, 0.0, 3.7);
    let ambient = red(&shadowed, 0.0, 3.7);
    assert_eq!(ambient, outside);
    assert!(
        unblocked.saturating_sub(blocked) > 60,
        "umbra={blocked}, open={unblocked}"
    );
    let partial = (0..49)
        .filter(|step| {
            let y = *step as f32 * 0.05;
            let shaded = red(&shadowed, 2.5, y);
            shaded.saturating_sub(blocked) > 10 && red(&open, 2.5, y).saturating_sub(shaded) > 10
        })
        .count();
    assert!(
        partial >= 2,
        "expected a smooth shadow edge, got {partial} intermediate pixels"
    );
    let lit_and_open = [red(&shadowed, 2.5, 3.4), red(&open, 2.5, 3.4)];
    assert!(
        lit_and_open[0].abs_diff(lit_and_open[1]) <= 2,
        "fully lit probes {lit_and_open:?}"
    );
    probe.edit(|world| {
        world.get_mut::<LightShadow2d>(light).unwrap().casts_shadows = true;
        world.get_mut::<Sprite>(sprite).unwrap().normal_map = None;
    });
    assert_eq!(probe.frame().0, baseline);
    eprintln!(
        "spotlight red probes umbra={blocked} open={unblocked} outside_cone={outside} penumbra_pixels={partial}; flat pixels identical; 3 flat and 3 normal/JFA warm frames each allocated 0 GPU buffers and 0 textures"
    );
    probe.runtime.finish().unwrap();
}

#[derive(MaterialParameters)]
#[material(crate = nara_render_2d::material)]
struct OverlayParameters {
    #[material(id = "color")]
    color: Vec4,
}

#[test]
#[ignore = "requires a native Vulkan adapter"]
fn normal_lighting_keeps_custom_texture_slots_discard_and_blending() {
    let (mut app, image) = fixture();
    let world = app.world_mut().unwrap();
    let normal = image_asset(world, 1, 1, [normal_pixel(Vec3::new(-0.8, 0.0, 0.6))]);
    let red_texture = image_asset(world, 1, 1, [[255, 0, 0, 255]]);
    let mut textures = Vec::new();
    let mut bindings = BTreeMap::new();
    let mut samples = Vec::new();
    for slot in 1..=8 {
        let id = format!("tex-{slot}");
        let name = format!("tex_{slot}");
        samples.push(format!("textureSample({name}, sprite_sampler, uv)"));
        textures.push(MaterialTextureDeclaration::new(&id, name, slot).unwrap());
        bindings.insert(id, red_texture);
    }
    let source = format!(
        "fn material_fragment(sampled: vec4f, tint: vec4f, uv: vec2f) -> vec4f {{
            let color = ({}) * 0.125;
            if uv.x < 0.5 || nara_view.viewport.z < 1.0 {{ discard; }}
            return color * sampled * tint * material_parameters.color;
        }}",
        samples.join(" + "),
    );
    let declaration = Material2dDeclaration::from_parameters::<OverlayParameters>(
        "test.normal-overlay",
        1,
        AlphaMode2d::Blend,
        textures,
    )
    .unwrap();
    let binding = Material2dGeneration::from_shader_source(declaration, &source)
        .unwrap()
        .bind(
            &OverlayParameters {
                color: Vec4::new(1.0, 1.0, 1.0, 0.5),
            },
            bindings,
        )
        .unwrap();
    world.spawn(Sprite::from_color(
        Vec2::splat(12.0),
        Color::rgb(0.0, 0.0, 0.8),
    ));
    world.spawn((
        PointLight2d {
            radius: 10.0,
            intensity: 2.0,
            ..Default::default()
        },
        Transform2d::from_xy(-3.6, 0.0),
    ));
    let mut probe = Probe::new(app, image);
    let (background, _) = probe.frame();
    probe.edit(|world| {
        world.spawn((
            Sprite::from_color(Vec2::splat(5.0), Color::WHITE)
                .with_layer(1)
                .with_normal_map(normal),
            binding,
        ));
    });
    let (blended, _) = probe.frame();
    let rejected = probe
        .runtime
        .world()
        .resource::<MaterialDrawDiagnostics2d>()
        .take();
    assert!(
        rejected.is_empty(),
        "custom pipeline rejected: {rejected:?}"
    );
    assert_eq!(pixel(&blended, -1.0, 0.0), pixel(&background, -1.0, 0.0));
    let blend_pixel = pixel(&blended, 1.0, 0.0);
    assert!(blend_pixel[0] > 100, "{blend_pixel:?}");
    assert!(blend_pixel[2] < pixel(&background, 1.0, 0.0)[2]);

    probe.edit(|world| {
        world.spawn(
            Sprite::from_color(Vec2::splat(5.0), Color::rgba(0.45, 0.0, 0.0, 0.5))
                .with_layer(2)
                .with_alpha_mode(AlphaMode2d::Additive)
                .with_normal_map(normal),
        );
    });
    let (added, _) = probe.frame();
    let add_pixel = pixel(&added, 1.0, 0.0);
    assert!(
        add_pixel[0].saturating_sub(blend_pixel[0]) > 12,
        "{blend_pixel:?} to {add_pixel:?}"
    );
    assert_eq!(add_pixel[1..], blend_pixel[1..]);
    eprintln!(
        "eight-texture material red/green/blue/alpha probes: blended={blend_pixel:?} additive={add_pixel:?}"
    );
    probe.runtime.finish().unwrap();
}

fn fixture() -> (App, RenderImagePacket) {
    let packet = RenderImagePacket::new(
        RenderImage2d::allocate_handle().unwrap(),
        Extent2d::new(WIDTH, HEIGHT).unwrap(),
    )
    .unwrap()
    .with_post_process_mode(PostProcessMode::Disabled);
    let mut app = App::new();
    app.add_plugins((
        AssetPlugin,
        SpatialPlugin,
        RenderPlugin::default(),
        Camera2dPlugin,
        ImagePreparePlugin,
        SpriteRenderPlugin,
    ))
    .unwrap();
    let world = app.world_mut().unwrap();
    world.resource_mut::<RenderImageTargets>().insert(packet);
    world.insert_resource(LightingDefaults2d(Lighting2d {
        ambient: Color::rgb(0.035, 0.035, 0.035),
    }));
    world.spawn(
        Camera2d::default()
            .with_target(RenderTarget::Image(packet.image()))
            .with_viewport_height(VIEW_HEIGHT)
            .with_clear_color(Some(Color::rgb(0.009, 0.013, 0.021))),
    );
    (app, packet)
}

fn image_asset(
    world: &mut World,
    width: u32,
    height: u32,
    pixels: impl IntoIterator<Item = [u8; 4]>,
) -> Handle<ImageAsset> {
    let image = ImageAsset::new(
        ImageExtent::new(width, height),
        ImageFormat::Rgba8,
        ImageColorSpace::Linear,
        pixels.into_iter().flatten().collect(),
    )
    .unwrap();
    add_asset(world, image).unwrap()
}

fn normal_pixel(normal: Vec3) -> [u8; 4] {
    let [r, g, b] = normal
        .normalize()
        .to_array()
        .map(|channel| ((channel * 0.5 + 0.5) * 255.0).round() as u8);
    [r, g, b, 255]
}

fn sphere_images(world: &mut World) -> (Handle<ImageAsset>, Handle<ImageAsset>) {
    const SIDE: u32 = 128;
    let mut albedo = Vec::new();
    let mut normals = Vec::new();
    for y in 0..SIDE {
        for x in 0..SIDE {
            let xy = Vec2::new(x as f32 + 0.5, SIDE as f32 - y as f32 - 0.5) * (2.0 / SIDE as f32)
                - Vec2::ONE;
            let radius_squared = xy.length_squared();
            let alpha = ((1.0 - xy.length()) * SIDE as f32 * 0.5).clamp(0.0, 1.0);
            albedo.push([178, 200, 227, (alpha * 255.0).round() as u8]);
            normals.push(normal_pixel(
                xy.extend((1.0 - radius_squared).max(0.0).sqrt()),
            ));
        }
    }
    (
        image_asset(world, SIDE, SIDE, albedo),
        image_asset(world, SIDE, SIDE, normals),
    )
}

fn red(pixels: &[u8], x: f32, y: f32) -> u8 {
    pixel(pixels, x, y)[0]
}

fn pixel(pixels: &[u8], x: f32, y: f32) -> [u8; 4] {
    let column = (WIDTH as f32 * 0.5 + x * PIXELS_PER_UNIT).floor() as usize;
    let row = (HEIGHT as f32 * 0.5 - y * PIXELS_PER_UNIT).floor() as usize;
    let offset = (row * WIDTH as usize + column) * 4;
    pixels[offset..offset + 4].try_into().unwrap()
}

fn assert_no_allocations(work: WgpuNativeWorkStats) {
    assert_eq!(work.created_buffer_calls, 0, "{work:?}");
    assert_eq!(work.created_texture_calls, 0, "{work:?}");
}

struct Probe {
    runtime: RuntimeInstance,
    renderer: Renderer,
    image: RenderImagePacket,
    frame: u64,
}

impl Probe {
    fn new(app: App, image: RenderImagePacket) -> Self {
        let mut descriptor = wgpu::InstanceDescriptor::new_without_display_handle_from_env();
        descriptor.backends = wgpu::Backends::VULKAN;
        let gpu = GpuContext::request(wgpu::Instance::new(descriptor), None).unwrap();
        let adapter = gpu.adapter().get_info();
        assert_eq!(adapter.backend, wgpu::Backend::Vulkan);
        let limits = gpu.device().limits();
        eprintln!(
            "2D normal lighting adapter: {adapter:?}; stage limits textures/samplers/storage buffers: {}/{}/{}",
            limits.max_sampled_textures_per_shader_stage,
            limits.max_samplers_per_shader_stage,
            limits.max_storage_buffers_per_shader_stage,
        );
        let mut renderer = Renderer::new(gpu);
        SpriteTilePass::register(renderer.passes_mut()).unwrap();
        Self {
            runtime: RuntimeInstance::start(app).unwrap(),
            renderer,
            image,
            frame: 0,
        }
    }

    fn edit(&mut self, edit: impl FnOnce(&mut World)) {
        self.runtime
            .with_driver_scope(|scope| scope.with_world_mut(edit))
            .unwrap();
    }

    fn frame(&mut self) -> (Vec<u8>, WgpuNativeWorkStats) {
        self.frame += 1;
        self.runtime.drive(Duration::from_millis(17)).unwrap();
        let world = self.runtime.world();
        let packet = build_image_render_frame_packet(
            self.runtime.generation().into(),
            self.frame,
            world.resource::<ExtractedViews>(),
            self.image,
        )
        .unwrap()
        .unwrap();
        let (output, report) = self
            .renderer
            .render_to_image(world, &RenderInput::capture(world, packet))
            .unwrap();
        let pixels =
            readback_rgba8(self.renderer.context(), output.native_texture().unwrap()).unwrap();
        (pixels, report.work)
    }
}
