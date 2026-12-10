#![cfg(not(target_family = "wasm"))]

mod common;

use std::{f32::consts::PI, sync::Arc};

use nara_asset::{
    AssetProductRef, AssetServer, Assets,
    image::{ImageAsset, ImageColorSpace, ImageExtent, ImageFormat},
    model::{Material3dAsset, Material3dDescriptor, MeshAsset, MeshAttributes},
};
use nara_core::{Color, Mat4, Quat, Vec2, Vec3};
use nara_ecs::{Entity, Schedule, World};
use nara_render_3d::{
    AreaLight3d, Camera3d, DirectionalLight, Gpu3dPass, LightCookie3d, Lightmap3d, LightmapAtlas3d,
    Mesh3d, MsaaSamples, PointLight, Projection3d, RenderLayers, SpotLight, StandardMaterial,
};
use nara_render_core::{
    Extent2d, ExtractedView, ExtractedViews, RenderFrameSourceGeneration, RenderImage2d,
    RenderImagePacket, RenderTarget, RenderViewId, ViewDimension, ViewLoadOp, ViewportRect,
    build_image_render_frame_packet,
    gpu::{
        GpuContext, GpuDeviceRequirements, OffscreenRunner, RenderInput, RenderReport, Renderer,
        post_process::HdrSettings,
    },
};
use nara_scene::spatial::{
    ChildOf, GlobalTransform3d, InheritedVisibility, Transform3d, Visibility, propagate_spatial_3d,
    register_spatial_3d,
};

use common::{ImageReadback, capture_pixels};

const SIDE: u32 = 128;
const VIEW_HEIGHT: f32 = 4.0;
const RED: [u8; 4] = [255, 0, 0, 255];
const GREEN: [u8; 4] = [0, 255, 0, 255];
const BLACK: [u8; 4] = [0, 0, 0, 255];

struct Fixture {
    gpu: GpuContext,
    renderer: Renderer,
    world: World,
    image: RenderImagePacket,
    readback: ImageReadback,
    view: ExtractedView,
    generation: RenderFrameSourceGeneration,
    frame: u64,
    receiver: Entity,
}

impl Fixture {
    fn new(texture_limit: u32) -> Self {
        let gpu = OffscreenRunner::request_gpu(
            Some(wgpu::Backends::VULKAN),
            Some(GpuDeviceRequirements {
                required_limits: wgpu::Limits {
                    max_sampled_textures_per_shader_stage: texture_limit,
                    ..Default::default()
                },
                ..Default::default()
            }),
        )
        .unwrap();
        assert_eq!(
            gpu.device().limits().max_sampled_textures_per_shader_stage,
            texture_limit
        );
        let mut renderer = Renderer::new(gpu.clone());
        renderer
            .passes_mut()
            .register_view_pass(ViewDimension::ThreeD, Gpu3dPass::default())
            .unwrap();
        let extent = Extent2d::new(SIDE, SIDE).unwrap();
        let image =
            RenderImagePacket::new(RenderImage2d::allocate_handle().unwrap(), extent).unwrap();
        let mut world = World::new();
        world.insert_resource(HdrSettings::default());
        let projection = Projection3d::Orthographic {
            viewport_height: VIEW_HEIGHT,
            near: 0.1,
            far: 20.0,
        };
        let pose = Mat4::from_translation(Vec3::Z * 5.0);
        let camera = world
            .spawn((Camera3d {
                projection,
                msaa: MsaaSamples::Off,
                ..Default::default()
            },))
            .id();
        let viewport = ViewportRect::from_extent(extent).unwrap();
        let view = ExtractedView {
            id: RenderViewId::try_acquire().unwrap(),
            camera_entity: camera,
            target: RenderTarget::Image(image.image()),
            order: 0,
            viewport,
            mapping: projection.view_mapping(pose, viewport).unwrap().into(),
            load: ViewLoadOp::Clear(Color::BLACK),
        };
        let attrs = MeshAttributes {
            normals: Some(vec![Vec3::Z; 4]),
            tex_coords_0: Some(vec![Vec2::Y, Vec2::ONE, Vec2::X, Vec2::ZERO]),
            ..Default::default()
        };
        let positions = vec![
            Vec3::new(-1.9, -1.9, 0.0),
            Vec3::new(1.9, -1.9, 0.0),
            Vec3::new(1.9, 1.9, 0.0),
            Vec3::new(-1.9, 1.9, 0.0),
        ];
        let mesh = Mesh3d(Arc::new(
            MeshAsset::new(positions, vec![0, 1, 2, 0, 2, 3], attrs).unwrap(),
        ));
        let receiver = world
            .spawn((
                mesh,
                material(Color::WHITE, 0.0, 1.0),
                GlobalTransform3d::IDENTITY,
                InheritedVisibility::VISIBLE,
            ))
            .id();
        Self {
            readback: ImageReadback::new(&gpu, extent),
            gpu,
            renderer,
            world,
            image,
            view,
            generation: RenderFrameSourceGeneration::try_acquire().unwrap(),
            frame: 0,
            receiver,
        }
    }

    fn render(&mut self, capture: &str) -> (Vec<[u8; 4]>, RenderReport) {
        let mut views = ExtractedViews::default();
        views.push(self.view);
        let packet =
            build_image_render_frame_packet(self.generation, self.frame, &views, self.image)
                .unwrap()
                .unwrap();
        self.frame += 1;
        let input = RenderInput::capture(&self.world, packet);
        let (output, report) = self.renderer.render_to_image(&self.world, &input).unwrap();
        let pixels = self.readback.read(&self.gpu, &output);
        self.renderer.check_errors().unwrap();
        if !capture.is_empty() {
            capture_pixels(capture, MsaaSamples::Off, self.image.extent(), &pixels);
        }
        (pixels, report)
    }
}

fn material(base_color: Color, metallic: f32, roughness: f32) -> StandardMaterial {
    StandardMaterial(Arc::new(
        Material3dAsset::new(Material3dDescriptor {
            base_color,
            metallic,
            roughness,
            ..Default::default()
        })
        .unwrap(),
    ))
}

fn image_rgba(extent: ImageExtent, pixels: &[[u8; 4]]) -> ImageAsset {
    ImageAsset::new(
        extent,
        ImageFormat::Rgba8,
        ImageColorSpace::Srgb,
        pixels.as_flattened().to_vec(),
    )
    .unwrap()
}

fn transform(translation: Vec3, rotation: Quat) -> GlobalTransform3d {
    GlobalTransform3d::from_transform(Transform3d {
        translation,
        rotation,
        ..Default::default()
    })
}

fn pixel(pixels: &[[u8; 4]], x: f32, y: f32) -> [u8; 4] {
    let index = |component| ((component / VIEW_HEIGHT + 0.5) * SIDE as f32) as usize;
    pixels[index(-y) * SIDE as usize + index(x)]
}

fn assert_checker(pixels: &[[u8; 4]], top_left: usize, baked: bool) {
    for (x, y, channel) in [
        (-0.55, 0.55, top_left),
        (0.55, 0.55, 1 - top_left),
        (-0.55, -0.55, 1 - top_left),
        (0.55, -0.55, top_left),
    ] {
        let channels = pixel(pixels, x, y);
        assert!(
            channels[channel] > 100 && channels[1 - channel] < 20,
            "{x}, {y}: {channels:?}"
        );
        if baked {
            assert!(
                channels[2] > 30 && channels[2] < 110,
                "retained baked blue: {channels:?}"
            );
        } else {
            assert!(channels[2] < 10, "cookie-only blue: {channels:?}");
        }
    }
}

#[test]
#[ignore = "requires a native Vulkan adapter"]
fn vulkan_projects_cookies_and_reuses_the_shared_lightmap_array() {
    let mut fixture = Fixture::new(16);
    let extent = ImageExtent::new(2, 2);
    let baked =
        LightmapAtlas3d::from_hdr_pixels(extent, vec![vec![[0.0, 0.0, 0.06, 1.0]; 4]]).unwrap();
    fixture
        .world
        .entity_mut(fixture.receiver)
        .insert(Lightmap3d::new(Arc::new(baked), 0));

    let product = AssetProductRef::from_bytes([11; 32]).unwrap();
    let mut server = AssetServer::new();
    let handle = server.reserve_product::<ImageAsset>(product).unwrap();
    fixture.world.insert_resource(server);
    let mut images = Assets::default();
    images.insert(handle, image_rgba(extent, &[RED, GREEN, GREEN, RED]));
    fixture.world.insert_resource(images);

    let light = fixture
        .world
        .spawn((
            DirectionalLight::default(),
            LightCookie3d {
                directional_tile_size: Vec2::splat(2.0),
                ..LightCookie3d::from_asset(product)
            },
            GlobalTransform3d::IDENTITY,
        ))
        .id();
    // This cookie neighbors the checker in its shelf. Its light is outside the cluster grid.
    let guard = image_rgba(extent, &[[255, 255, 255, 255]; 4]);
    fixture.world.spawn((
        PointLight {
            range: 1.0,
            ..Default::default()
        },
        LightCookie3d::from_image(guard),
        transform(Vec3::X * 100.0, Quat::IDENTITY),
    ));
    let (directional, _) = fixture.render("cookie-directional");
    assert_checker(&directional, 0, true);
    let repeated = pixel(&directional, 1.44, 0.55);
    assert!(
        repeated[0] > 100 && repeated[1] < 20,
        "repeated tile: {repeated:?}"
    );
    for &(x, channel) in &[(-0.98, 0), (0.98, 1)] {
        let edge = pixel(&directional, x, 0.55);
        assert!(
            edge[channel] > 100 && edge[1 - channel] < 20,
            "cookie edge: {edge:?}"
        );
    }

    fixture.render("");
    let (_, steady) = fixture.render("");
    assert_eq!(steady.work.created_texture_calls, 0);
    fixture
        .world
        .resource_mut::<Assets<ImageAsset>>()
        .insert(handle, image_rgba(extent, &[GREEN, RED, RED, GREEN]));
    let (reloaded, reload) = fixture.render("cookie-reloaded");
    assert_checker(&reloaded, 1, true);
    assert_eq!(reload.work.created_texture_calls, 0);
    assert_eq!(
        reload.work.issued_texture_write_calls,
        steady.work.issued_texture_write_calls + 1
    );
    let (_, reused) = fixture.render("");
    assert_eq!(
        reused.work.issued_texture_write_calls,
        steady.work.issued_texture_write_calls
    );

    {
        let mut cookie = fixture.world.get_mut::<LightCookie3d>(light).unwrap();
        cookie.uv_scale = Vec2::new(-1.0, 1.0);
        cookie.uv_offset = Vec2::X;
        cookie.intensity = 0.5;
    }
    let (adjusted, _) = fixture.render("cookie-adjusted");
    let adjusted = pixel(&adjusted, -0.55, 0.55);
    assert!(
        adjusted[0] > adjusted[1].saturating_add(25) && adjusted[1] > 70,
        "mirrored half-strength cookie: {adjusted:?}"
    );

    fixture
        .world
        .entity_mut(light)
        .remove::<DirectionalLight>()
        .insert((
            SpotLight {
                intensity: 4.5,
                inner_angle: 0.4,
                outer_angle: 0.5_f32.atan(),
                range: 8.0,
                ..Default::default()
            },
            LightCookie3d::from_handle(handle),
            transform(Vec3::Z * 2.0, Quat::IDENTITY),
        ));
    fixture
        .world
        .entity_mut(fixture.receiver)
        .remove::<Lightmap3d>();
    let (spot, _) = fixture.render("cookie-spot");
    assert_checker(&spot, 1, false);
    let outside = pixel(&spot, 1.5, 0.5);
    assert!(
        outside[0] < 10 && outside[1] < 10,
        "outside the spotlight: {outside:?}"
    );

    let longitude = image_rgba(ImageExtent::new(4, 1), &[BLACK, RED, GREEN, BLACK]);
    fixture
        .world
        .entity_mut(light)
        .remove::<SpotLight>()
        .insert((
            PointLight {
                intensity: 5.0,
                range: 8.0,
                ..Default::default()
            },
            LightCookie3d::from_image(longitude),
            transform(Vec3::Z, Quat::IDENTITY),
        ));
    let (point, _) = fixture.render("cookie-point");
    for (x, channel) in [(-1.0, 0), (1.0, 1)] {
        let rgb = pixel(&point, x, 0.0);
        assert!(
            rgb[channel] > 100 && rgb[1 - channel] < 35,
            "point longitude {x}: {rgb:?}"
        );
    }
}

#[cfg(feature = "shader-wesl")]
#[test]
#[ignore = "requires a native Vulkan adapter"]
fn vulkan_lean_pbr_samples_cookies_at_thirteen_texture_slots() {
    use nara_render_3d::{Material3d, Material3dOptions, MaterialLayoutTier};
    use nara_render_core::shader::WeslSource;

    let mut fixture = Fixture::new(13);
    let shader = WeslSource::new(
        "tests/lean_cookie.3d.wesl",
        "@if(PASSTHROUGH) fn lighting_custom(input: LightingCustomInput) -> vec3f {
             return input.shaded_color;
         }",
    )
    .with_features(&[("PASSTHROUGH", true)]);
    let lean = Material3d::from_wesl_with_options(
        shader,
        Material3dOptions {
            tier: MaterialLayoutTier::LeanPbr,
            ..Default::default()
        },
        |path, _| Err(format!("unexpected project import {path}")),
    )
    .unwrap();
    fixture.world.entity_mut(fixture.receiver).insert(lean);
    let checker = image_rgba(ImageExtent::new(2, 2), &[RED, GREEN, GREEN, RED]);
    fixture.world.spawn((
        DirectionalLight::default(),
        LightCookie3d {
            directional_tile_size: Vec2::splat(2.0),
            ..LightCookie3d::from_image(checker)
        },
        GlobalTransform3d::IDENTITY,
    ));
    let (pixels, _) = fixture.render("cookie-lean");
    assert_checker(&pixels, 0, false);
}

#[test]
#[ignore = "requires a native Vulkan adapter"]
fn vulkan_area_light_resolves_roughness_sidedness_layers_and_visibility() {
    let mut fixture = Fixture::new(16);
    let center = Vec3::Z * 2.0;
    let local = Transform3d::from_translation(center);
    let parent = fixture.world.spawn(Transform3d::IDENTITY).id();
    let emitter = fixture
        .world
        .spawn((
            AreaLight3d {
                width: 1.0,
                height: 0.68,
                range: 6.0,
                ..Default::default()
            },
            local,
            ChildOf(parent),
        ))
        .id();
    register_spatial_3d(&mut fixture.world);
    let mut spatial = Schedule::default();
    spatial.add_systems(propagate_spatial_3d);
    spatial.run(&mut fixture.world);

    let metal = Color::rgb(0.75, 0.75, 0.75);
    fixture
        .world
        .entity_mut(fixture.receiver)
        .insert(material(metal, 1.0, 0.74));
    let (rough, _) = fixture.render("area-rough");
    fixture
        .world
        .entity_mut(fixture.receiver)
        .insert(material(metal, 1.0, 0.23));
    let (glossy, _) = fixture.render("area-glossy");
    let peak = |image: &[[u8; 4]]| pixel(image, 0.30, 0.20)[0];
    let shoulder = |image: &[[u8; 4]]| pixel(image, 1.10, 0.20)[0];
    assert!(peak(&rough) > 20 && peak(&glossy) > peak(&rough).saturating_add(80));
    assert!(shoulder(&rough) > shoulder(&glossy).saturating_add(8));

    fixture
        .world
        .entity_mut(emitter)
        .insert(local.with_rotation(Quat::from_rotation_y(PI)));
    spatial.run(&mut fixture.world);
    let (back, _) = fixture.render("area-one-sided-back");
    assert!(peak(&back) < 5);
    fixture
        .world
        .get_mut::<AreaLight3d>(emitter)
        .unwrap()
        .two_sided = true;
    let (two_sided, _) = fixture.render("area-two-sided-back");
    assert!(peak(&two_sided).abs_diff(peak(&glossy)) <= 2);

    fixture
        .world
        .get_mut::<AreaLight3d>(emitter)
        .unwrap()
        .layers = RenderLayers::layer(2);
    let (layer, _) = fixture.render("");
    assert!(peak(&layer) < 5);
    fixture
        .world
        .entity_mut(emitter)
        .insert(RenderLayers::DEFAULT);
    let (overridden_layers, _) = fixture.render("");
    assert!(peak(&overridden_layers).abs_diff(peak(&two_sided)) <= 2);
    fixture
        .world
        .get_mut::<AreaLight3d>(emitter)
        .unwrap()
        .visible = false;
    let (disabled, _) = fixture.render("");
    assert!(peak(&disabled) < 5);
    fixture
        .world
        .get_mut::<AreaLight3d>(emitter)
        .unwrap()
        .visible = true;
    fixture.world.entity_mut(parent).insert(Visibility::Hidden);
    spatial.run(&mut fixture.world);
    assert_eq!(
        fixture.world.get::<InheritedVisibility>(emitter),
        Some(&InheritedVisibility::HIDDEN),
    );
    let (hidden, _) = fixture.render("");
    assert!(peak(&hidden) < 5);
}
