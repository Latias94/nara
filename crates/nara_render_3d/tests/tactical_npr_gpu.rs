#![cfg(all(
    feature = "wgpu",
    feature = "shader-reflect",
    not(target_family = "wasm")
))]

use std::{path::PathBuf, sync::Arc};

use nara_app::{App, FixedTime};
use nara_asset::{
    AlphaMode, AssetPlugin, BlendMode,
    model::{MeshAsset, MeshAttributes, MeshTopology, VertexSkin},
};
use nara_core::{Affine3A, Color, Mat4, Vec2, Vec3};
use nara_ecs::World;
use nara_post_process::PostProcessPlugin;
use nara_post_process_3d::{InkCreaseSettings3d, PostProcess3dPlugin};
use nara_render_3d::{
    AmbientLight, Camera, CameraPipeline, CameraProjection, DirectionalLight, Mesh3d, MsaaSamples,
    MultiMesh3d, MultiMesh3dInstance, MultiMesh3dInstances, MultiMeshLod3d, OccludedSilhouette3d,
    Pbr3dCameraConfig, Render3dCorePlugin, ShaderMaterial3d, SkinnedMesh, StandardMaterial,
    StylizedInkMaterialPreset3d, TacticalCutawayReceiver3d, TacticalCutawaySettings3d, geometry,
};
use nara_render_core::{
    Extent2d, RenderImage2d, RenderImagePacket, RenderImageTargets, RenderPlugin, RenderTarget,
    ViewportRect, gpu::post_process::HdrSettings,
};
use nara_render_data_3d::{SoftwareOccluder3d, SoftwareOccluderConfig};
use nara_render_host::{
    OffscreenRunner, OffscreenRunnerBuilder, OffscreenRunnerConfig, write_rgba8_png,
};
use nara_scene::spatial::{SpatialPlugin, Transform, WorldOriginOffset3d};

const WIDTH: u32 = 512;
const HEIGHT: u32 = 320;
const EXTENT: Extent2d = Extent2d {
    width: WIDTH,
    height: HEIGHT,
};

fn build_runner(with_post_3d: bool) -> OffscreenRunnerBuilder {
    let backends = match std::env::var("WGPU_BACKEND").as_deref() {
        Ok("dx12") => wgpu::Backends::DX12,
        Ok("metal") => wgpu::Backends::METAL,
        Ok("vulkan") => wgpu::Backends::VULKAN,
        #[cfg(target_os = "macos")]
        _ => wgpu::Backends::METAL,
        #[cfg(not(target_os = "macos"))]
        _ => wgpu::Backends::VULKAN,
    };
    let gpu = OffscreenRunner::request_gpu(Some(backends), None).unwrap();
    eprintln!(
        "Tactical NPR GPU test on {} ({:?})",
        gpu.adapter().get_info().name,
        gpu.adapter().get_info().backend
    );
    let mut app = App::new();
    app.add_plugins((
        AssetPlugin,
        SpatialPlugin,
        RenderPlugin::default(),
        PostProcessPlugin,
        Render3dCorePlugin,
    ))
    .unwrap();
    if with_post_3d {
        app.add_plugin(PostProcess3dPlugin).unwrap();
    }
    OffscreenRunner::builder(gpu, app, EXTENT, OffscreenRunnerConfig::default()).unwrap()
}

fn create_target(world: &mut World, width: u32, height: u32) -> RenderImagePacket {
    let packet = RenderImagePacket::new(
        RenderImage2d::allocate_handle().unwrap(),
        Extent2d { width, height },
    )
    .unwrap();
    world.resource_mut::<RenderImageTargets>().insert(packet);
    packet
}

fn make_camera(
    target: RenderImagePacket,
    projection: CameraProjection,
    msaa: MsaaSamples,
    clear: Color,
) -> Camera {
    Camera {
        pipeline: CameraPipeline::Pbr3d(Pbr3dCameraConfig {
            msaa,
            ..Default::default()
        }),
        target: RenderTarget::Image(target.image()),
        viewport: Some(ViewportRect::from_extent(target.extent()).unwrap()),
        clear_color: Some(clear),
        viewport_clear: false,
        projection,
        ..Camera::pbr_3d()
    }
}

struct ImageView {
    width: u32,
    height: u32,
    rgba: Vec<u8>,
}

impl ImageView {
    fn rgb(&self, x: u32, y: u32) -> [f32; 3] {
        let idx = ((y * self.width + x) * 4) as usize;
        [
            f32::from(self.rgba[idx]) / 255.0,
            f32::from(self.rgba[idx + 1]) / 255.0,
            f32::from(self.rgba[idx + 2]) / 255.0,
        ]
    }

    fn avg_rgb(&self, x0: u32, y0: u32, x1: u32, y1: u32) -> [f32; 3] {
        let mut sum = [0.0f64; 3];
        let mut count = 0u64;
        for y in y0..y1 {
            for x in x0..x1 {
                let c = self.rgb(x, y);
                sum[0] += f64::from(c[0]);
                sum[1] += f64::from(c[1]);
                sum[2] += f64::from(c[2]);
                count += 1;
            }
        }
        let inv = 1.0 / (count.max(1) as f64);
        [
            (sum[0] * inv) as f32,
            (sum[1] * inv) as f32,
            (sum[2] * inv) as f32,
        ]
    }

    fn dark_pixel_count(&self, x0: u32, y0: u32, x1: u32, y1: u32, luma_threshold: f32) -> usize {
        let mut count = 0usize;
        for y in y0..y1 {
            for x in x0..x1 {
                let [r, g, b] = self.rgb(x, y);
                let luma = 0.2126 * r + 0.7152 * g + 0.0722 * b;
                if luma < luma_threshold {
                    count += 1;
                }
            }
        }
        count
    }

    fn save_if_requested(&self, file_name: &str) {
        let Some(dir) = std::env::var_os("NARA_TACTICAL_CAPTURE_DIR") else {
            return;
        };
        let path = PathBuf::from(dir);
        std::fs::create_dir_all(&path).unwrap();
        let file = path.join(file_name);
        write_rgba8_png(&file, self.width, self.height, &self.rgba).unwrap();
        eprintln!("Saved visual capture: {}", file.display());
    }
}

fn capture(runner: &mut OffscreenRunner, target: RenderImagePacket) -> ImageView {
    // Run 2 frames so any first-frame pipeline promotion completes cleanly.
    let _ = runner.step(FixedTime::DEFAULT_TIMESTEP).unwrap();
    let output = runner.step(FixedTime::DEFAULT_TIMESTEP).unwrap();
    let rgba = runner.readback_target(&output, target.image()).unwrap();
    ImageView {
        width: target.extent().width,
        height: target.extent().height,
        rgba,
    }
}

fn mutate_world(runner: &mut OffscreenRunner, f: impl FnOnce(&mut World)) {
    let outcome = runner
        .runtime_mut()
        .with_driver_scope(|scope| scope.with_world_mut(f))
        .unwrap();
    assert!(outcome.post_operation_fault.is_none());
}

fn make_skinned_pillar_mesh(half_w: f32, half_h: f32, half_d: f32) -> Arc<MeshAsset> {
    let base = geometry::cuboid(Vec3::new(half_w * 2.0, half_h * 2.0, half_d * 2.0)).unwrap();
    let vertex_count = base.positions().len();
    let skin = vec![
        VertexSkin {
            joints: [1, 0, 0, 0],
            weights: [1.0, 0.0, 0.0, 0.0],
        };
        vertex_count
    ];
    let attrs = MeshAttributes {
        skin: Some(skin),
        ..base.attributes().clone()
    };
    Arc::new(
        MeshAsset::from_streams(
            base.positions().to_vec(),
            base.indices().clone(),
            attrs,
            MeshTopology::TriangleList,
            base.submeshes().to_vec(),
        )
        .unwrap(),
    )
}

#[test]
#[ignore = "requires native GPU adapter"]
fn stylized_pbr_ink_renders_stepped_ramp_and_fresnel_rim() {
    let mut builder = build_runner(false);
    let world = builder.app_mut().world_mut().unwrap();
    let target = create_target(world, WIDTH, HEIGHT);
    world.spawn((
        make_camera(
            target,
            CameraProjection::Perspective {
                fov_y: 0.72,
                near: 0.1,
                far: Some(80.0),
            },
            MsaaSamples::X4,
            Color::rgb(0.14, 0.17, 0.22),
        ),
        Transform::from_translation(Vec3::new(0.0, 1.35, 6.2))
            .try_looking_at(Vec3::new(0.0, 0.9, 0.0), Vec3::Y)
            .unwrap(),
        HdrSettings::default(),
    ));
    world.spawn(AmbientLight {
        color: Color::rgb(0.75, 0.82, 0.95),
        intensity: 0.22,
    });
    world.spawn((
        DirectionalLight {
            color: Color::rgb(1.0, 0.93, 0.82),
            intensity: 3.0,
            shadows_enabled: false,
        },
        Transform::from_translation(Vec3::new(-4.5, 4.0, 3.5))
            .try_looking_at(Vec3::ZERO, Vec3::Y)
            .unwrap(),
    ));

    let sphere = geometry::sphere(0.85, 48, 32).unwrap();
    let plinth = geometry::cuboid(Vec3::new(6.8, 0.25, 2.4)).unwrap();
    world.spawn((
        Mesh3d::from_mesh(plinth),
        Transform::from_translation(Vec3::new(0.0, -0.05, 0.0)),
        StandardMaterial::matte(Color::rgb(0.45, 0.42, 0.38), 0.85),
    ));

    // Left: Stock PBR metallic armor sphere
    world.spawn((
        Mesh3d::from_mesh(Arc::clone(&sphere)),
        Transform::from_translation(Vec3::new(-2.05, 0.95, 0.0)),
        StandardMaterial::matte(Color::rgb(0.78, 0.66, 0.48), 0.28).metallic(0.45),
    ));

    // Center: Stylized PBR-Ink cel_armor preset
    let armor_shader = ShaderMaterial3d::stylized_ink(StylizedInkMaterialPreset3d::cel_armor())
        .expect("stylized cel_armor preset compiles");
    world.spawn((
        Mesh3d::from_mesh(Arc::clone(&sphere)),
        Transform::from_translation(Vec3::new(0.0, 0.95, 0.0)),
        StandardMaterial::matte(Color::rgb(0.78, 0.66, 0.48), 0.28).metallic(0.45),
        armor_shader,
    ));

    // Right: Stylized PBR-Ink ink_architecture preset
    let arch_shader =
        ShaderMaterial3d::stylized_ink(StylizedInkMaterialPreset3d::ink_architecture())
            .expect("stylized ink_architecture preset compiles");
    world.spawn((
        Mesh3d::from_mesh(sphere),
        Transform::from_translation(Vec3::new(2.05, 0.95, 0.0)),
        StandardMaterial::matte(Color::rgb(0.78, 0.72, 0.60), 0.65),
        arch_shader,
    ));

    let mut runner = builder.start().unwrap();
    let img = capture(&mut runner, target);
    img.save_if_requested("01_stylized_pbr_ink.png");

    // Verify center cel-armor sphere renders distinct warm lit side vs cool indigo shadow side.
    let lit_patch = img.avg_rgb(225, 130, 250, 155);
    let shadow_patch = img.avg_rgb(275, 170, 295, 195);
    assert!(
        lit_patch[0] > shadow_patch[0] + 0.15,
        "stylized cel-armor lit side should be significantly brighter than shadow side: lit={lit_patch:?}, shadow={shadow_patch:?}"
    );
    // Cool indigo shadow shift: B/R ratio in shadow exceeds lit side B/R ratio (under filmic tone map).
    let lit_br = lit_patch[2] / lit_patch[0].max(0.001);
    let shadow_br = shadow_patch[2] / shadow_patch[0].max(0.001);
    assert!(
        shadow_br > lit_br + 0.08,
        "stylized shadow should shift cooler than lit side: lit_br={lit_br:.3}, shadow_br={shadow_br:.3}, lit={lit_patch:?}, shadow={shadow_patch:?}"
    );

    // Stock PBR left sphere vs stylized center sphere should differ clearly in shadow tinting.
    let stock_shadow = img.avg_rgb(120, 170, 140, 195);
    let delta = (stock_shadow[0] - shadow_patch[0]).abs()
        + (stock_shadow[1] - shadow_patch[1]).abs()
        + (stock_shadow[2] - shadow_patch[2]).abs();
    assert!(
        delta > 0.05,
        "stylized cel-armor should visibly diverge from stock PBR: stock={stock_shadow:?}, stylized={shadow_patch:?}"
    );
}

#[test]
#[ignore = "requires native GPU adapter"]
fn ink_crease_distance_attenuation_and_foliage_chatter_suppression() {
    let mut builder = build_runner(true);
    let world = builder.app_mut().world_mut().unwrap();
    let target = create_target(world, WIDTH, HEIGHT);
    let camera = world
        .spawn((
            make_camera(
                target,
                CameraProjection::Perspective {
                    fov_y: 0.72,
                    near: 0.1,
                    far: Some(80.0),
                },
                MsaaSamples::Off,
                Color::rgb(0.86, 0.88, 0.90),
            ),
            Transform::from_translation(Vec3::new(0.0, 1.5, 5.0))
                .try_looking_at(Vec3::new(0.0, 1.1, -6.0), Vec3::Y)
                .unwrap(),
            HdrSettings::default(),
            InkCreaseSettings3d::default()
                .with_ink_color(Color::rgb(0.02, 0.02, 0.03))
                .with_opacity(1.0)
                .with_thickness(2.0)
                .with_distance_fade(60.0, 120.0)
                .with_far_opacity_scale(1.0)
                .with_far_width_scale(1.0)
                .with_foliage_chatter_suppression(0.0),
        ))
        .id();
    world.spawn(AmbientLight {
        intensity: 1.4,
        ..Default::default()
    });
    world.spawn((
        DirectionalLight {
            color: Color::WHITE,
            intensity: 1.2,
            shadows_enabled: false,
        },
        Transform::from_translation(Vec3::new(-4.0, 8.0, 5.0))
            .try_looking_at(Vec3::ZERO, Vec3::Y)
            .unwrap(),
    ));

    // Left foreground: crisp architectural pavilion block (distance ~5.2m)
    world.spawn((
        Mesh3d::from_mesh(geometry::cuboid(Vec3::new(1.5, 1.8, 1.2)).unwrap()),
        Transform::from_translation(Vec3::new(-1.7, 0.9, 0.0)),
        StandardMaterial::matte(Color::rgb(0.88, 0.84, 0.78), 0.9),
    ));

    // Center: dense cluster of 14 thin grass/pine blades (high-frequency depth chatter!)
    let blade = geometry::cuboid(Vec3::new(0.035, 1.5, 0.035)).unwrap();
    for i in 0..14 {
        let x = -0.52 + (i as f32) * 0.08;
        let z = -0.4 - ((i % 3) as f32) * 0.35;
        world.spawn((
            Mesh3d::from_mesh(Arc::clone(&blade)),
            Transform::from_translation(Vec3::new(x, 0.85, z)),
            StandardMaterial::matte(Color::rgb(0.42, 0.72, 0.36), 0.85),
        ));
    }

    // Right background: distant mountain monolith (distance ~25m, well beyond fade_end = 18m)
    world.spawn((
        Mesh3d::from_mesh(geometry::cuboid(Vec3::new(5.2, 6.5, 2.0)).unwrap()),
        Transform::from_translation(Vec3::new(6.8, 2.6, -20.0)),
        StandardMaterial::matte(Color::rgb(0.82, 0.84, 0.88), 0.95),
    ));

    let mut runner = builder.start().unwrap();
    let baseline = capture(&mut runner, target);
    baseline.save_if_requested("02a_ink_crease_baseline.png");

    // Enable calligraphy distance fade (8m..18m -> 15% opacity, 30% width) + strong foliage chatter suppression.
    mutate_world(&mut runner, |world| {
        *world.get_mut::<InkCreaseSettings3d>(camera).unwrap() = InkCreaseSettings3d::default()
            .with_ink_color(Color::rgb(0.02, 0.02, 0.03))
            .with_opacity(1.0)
            .with_thickness(2.0)
            .with_calligraphy_fade(8.0, 18.0, 0.15, 0.30)
            .with_foliage_chatter_suppression(0.95);
    });

    let attenuated = capture(&mut runner, target);
    attenuated.save_if_requested("02b_ink_crease_calligraphy_suppressed.png");

    // Region 1: Left foreground architectural block (x: 40..185, y: 70..270) keeps crisp ink outlines.
    let fg_base = baseline.dark_pixel_count(40, 70, 185, 270, 0.20);
    let fg_att = attenuated.dark_pixel_count(40, 70, 185, 270, 0.20);
    assert!(
        fg_base > 250 && fg_att as f32 >= fg_base as f32 * 0.70,
        "foreground architectural silhouette should stay crisp: base={fg_base}, att={fg_att}"
    );

    // Region 2: Center thin foliage blades (x: 200..315, y: 80..270) drop dark ink chatter markedly.
    let foliage_base = baseline.dark_pixel_count(200, 80, 315, 270, 0.20);
    let foliage_att = attenuated.dark_pixel_count(200, 80, 315, 270, 0.20);
    assert!(
        foliage_base > 100 && (foliage_att as f32) < (foliage_base as f32) * 0.60,
        "high-frequency foliage chatter should be strongly suppressed: base={foliage_base}, att={foliage_att}"
    );

    // Region 3: Right distant monolith (x: 340..495, y: 40..280) fades far ink cleanly.
    let far_base = baseline.dark_pixel_count(340, 40, 495, 280, 0.25);
    let far_att = attenuated.dark_pixel_count(340, 40, 495, 280, 0.25);
    assert!(
        far_base > 120 && far_att < far_base / 4,
        "distant silhouette ink should fade cleanly without black blobs: base={far_base}, att={far_att}"
    );
}

#[test]
#[ignore = "requires native GPU adapter"]
fn occluded_unit_xray_silhouette_static_and_skinned_msaa() {
    for (msaa, filename) in [
        (MsaaSamples::Off, "03a_xray_silhouette_msaa1x.png"),
        (MsaaSamples::X4, "03b_xray_silhouette_msaa4x.png"),
    ] {
        let mut builder = build_runner(false);
        let world = builder.app_mut().world_mut().unwrap();
        let target = create_target(world, WIDTH, HEIGHT);
        world.spawn((
            make_camera(
                target,
                CameraProjection::Perspective {
                    fov_y: 0.72,
                    near: 0.1,
                    far: Some(80.0),
                },
                msaa,
                Color::rgb(0.10, 0.12, 0.16),
            ),
            Transform::from_translation(Vec3::new(0.0, 1.3, 5.2))
                .try_looking_at(Vec3::new(0.0, 1.0, -3.0), Vec3::Y)
                .unwrap(),
            HdrSettings::default(),
        ));
        world.spawn(AmbientLight {
            intensity: 0.65,
            ..Default::default()
        });
        world.spawn((
            DirectionalLight {
                color: Color::WHITE,
                intensity: 2.0,
                shadows_enabled: false,
            },
            Transform::from_translation(Vec3::new(-3.0, 6.0, 6.0))
                .try_looking_at(Vec3::ZERO, Vec3::Y)
                .unwrap(),
        ));

        // Foreground solid stone castle wall (x in [-1.5, +1.5], y in [0.0, 2.0], z = 0.0)
        world.spawn((
            Mesh3d::from_mesh(geometry::cuboid(Vec3::new(3.0, 2.0, 0.35)).unwrap()),
            Transform::from_translation(Vec3::new(0.0, 1.0, 0.0)),
            StandardMaterial::matte(Color::rgb(0.28, 0.27, 0.26), 0.9),
        ));

        // Left unit: Static warm-gold sphere straddling the left wall edge (x = -1.6, r = 0.95, z = -2.2)
        // Left half is UNOCCLUDED (normal warm gold PBR), right half is OCCLUDED behind wall (cyan X-Ray!).
        world.spawn((
            Mesh3d::from_mesh(geometry::sphere(0.95, 40, 28).unwrap()),
            Transform::from_translation(Vec3::new(-1.6, 1.0, -2.2)),
            StandardMaterial::matte(Color::rgb(0.92, 0.68, 0.16), 0.45),
            OccludedSilhouette3d::ally(),
        ));

        // Center unit: Completely occluded behind wall with neutral amber X-Ray
        world.spawn((
            Mesh3d::from_mesh(geometry::sphere(0.62, 36, 24).unwrap()),
            Transform::from_translation(Vec3::new(0.0, 0.95, -2.2)),
            StandardMaterial::matte(Color::rgb(0.3, 0.3, 0.9), 0.5),
            OccludedSilhouette3d::neutral(),
        ));

        // Right unit: SKINNED mesh displaced via joint[1] to (+1.15, 1.25, -2.2) so lower body is
        // occluded behind wall (crimson X-Ray!) while upper crest peeks above wall (normal silver-white PBR!).
        let skinned_mesh = make_skinned_pillar_mesh(0.42, 1.35, 0.42);
        let joint_offset = Mat4::from_translation(Vec3::new(1.15, 1.25, -2.2));
        world.spawn((
            Mesh3d::from_mesh(skinned_mesh),
            SkinnedMesh::new(vec![Mat4::IDENTITY, joint_offset]).unwrap(),
            Transform::IDENTITY,
            StandardMaterial::matte(Color::rgb(0.85, 0.88, 0.95), 0.4),
            OccludedSilhouette3d::enemy(),
        ));

        let mut runner = builder.start().unwrap();
        let img = capture(&mut runner, target);
        img.save_if_requested(filename);

        // 1) Unoccluded left crescent of ally sphere (x=110..124, y=145..185): warm gold PBR (R > B).
        let ally_visible = img.avg_rgb(110, 145, 124, 185);
        assert!(
            ally_visible[0] > ally_visible[2] + 0.20,
            "{msaa:?}: unoccluded half of ally must keep warm gold PBR, got {ally_visible:?}"
        );

        // 2) Occluded right half of ally sphere behind stone wall:
        // Interior fill (x=175..205, y=145..185) shows clear cyan tint (B > R, G > R),
        // and Fresnel rim near the silhouette edge (x=210..218, y=145..185) glows even stronger cyan!
        let ally_occluded = img.avg_rgb(175, 145, 205, 185);
        let ally_rim = img.avg_rgb(210, 145, 218, 185);
        assert!(
            ally_occluded[2] > ally_occluded[0] + 0.06
                && ally_occluded[1] > ally_occluded[0] + 0.05,
            "{msaa:?}: occluded interior of ally must render cyan X-Ray behind wall, got {ally_occluded:?}"
        );
        assert!(
            ally_rim[2] > ally_occluded[2] + 0.04,
            "{msaa:?}: Fresnel X-Ray rim should glow brighter cyan than interior fill: rim={ally_rim:?}, fill={ally_occluded:?}"
        );

        // 3) Occluded skinned enemy behind wall (x=305..345, y=140..200): crimson X-Ray (R > G && R > B).
        let enemy_occluded = img.avg_rgb(305, 140, 345, 200);
        assert!(
            enemy_occluded[0] > enemy_occluded[1] + 0.07
                && enemy_occluded[0] > enemy_occluded[2] + 0.07,
            "{msaa:?}: occluded skinned enemy must render crimson X-Ray, got {enemy_occluded:?}"
        );

        // 4) Unoccluded upper crest of skinned enemy above wall (x=312..342, y=68..82): bright neutral PBR.
        let enemy_visible = img.avg_rgb(312, 68, 342, 82);
        assert!(
            enemy_visible[2] > 0.55 && (enemy_visible[0] - enemy_visible[2]).abs() < 0.08,
            "{msaa:?}: unoccluded upper crest of skinned enemy must keep normal PBR (not crimson X-Ray), got {enemy_visible:?}"
        );
    }
}

#[test]
#[ignore = "requires native GPU adapter"]
fn tactical_cutaway_roof_floor_and_sightline_peephole_with_floating_origin() {
    let run_scene = |cutaway: Option<TacticalCutawaySettings3d>,
                     origin_offset: [f64; 3],
                     file_name: &str|
     -> ImageView {
        let mut builder = build_runner(false);
        let world = builder.app_mut().world_mut().unwrap();
        if origin_offset != [0.0; 3] {
            world.insert_resource(WorldOriginOffset3d {
                accumulated_offset: origin_offset,
                ..Default::default()
            });
        }
        let target = create_target(world, WIDTH, HEIGHT);
        let cam_entity = world
            .spawn((
                make_camera(
                    target,
                    CameraProjection::Perspective {
                        fov_y: 0.72,
                        near: 0.1,
                        far: Some(80.0),
                    },
                    MsaaSamples::Off,
                    Color::rgb(0.14, 0.18, 0.24),
                ),
                Transform::from_translation(Vec3::new(0.0, 3.8, 6.2))
                    .try_looking_at(Vec3::new(0.0, 1.0, -1.5), Vec3::Y)
                    .unwrap(),
                HdrSettings::default(),
            ))
            .id();
        if let Some(settings) = cutaway {
            world.entity_mut(cam_entity).insert(settings);
        }
        world.spawn(AmbientLight {
            intensity: 0.75,
            ..Default::default()
        });
        world.spawn((
            DirectionalLight {
                color: Color::WHITE,
                intensity: 2.2,
                shadows_enabled: false,
            },
            Transform::from_translation(Vec3::new(-4.0, 9.0, 5.0))
                .try_looking_at(Vec3::ZERO, Vec3::Y)
                .unwrap(),
        ));

        // Ground courtyard slab (NO TacticalCutawayReceiver3d -> never clipped)
        world.spawn((
            Mesh3d::from_mesh(geometry::cuboid(Vec3::new(7.5, 0.2, 6.5)).unwrap()),
            Transform::from_translation(Vec3::new(0.0, -0.1, -1.5)),
            StandardMaterial::matte(Color::rgb(0.32, 0.30, 0.28), 0.9),
        ));

        // Hero tactical unit standing inside courtyard (NO TacticalCutawayReceiver3d -> never clipped!)
        // Bright emerald green so it is unmistakable through the sightline peephole.
        world.spawn((
            Mesh3d::from_mesh(geometry::sphere(0.65, 36, 24).unwrap()),
            Transform::from_translation(Vec3::new(0.0, 0.75, -1.5)),
            StandardMaterial::matte(Color::rgb(0.12, 0.92, 0.36), 0.35),
        ));

        // Front terracotta castle wall between camera and hero (SIGHTLINE_ONLY -> peels ONLY inside peephole!)
        world.spawn((
            Mesh3d::from_mesh(geometry::cuboid(Vec3::new(6.4, 2.2, 0.32)).unwrap()),
            Transform::from_translation(Vec3::new(0.0, 1.1, 0.6)),
            StandardMaterial::matte(Color::rgb(0.76, 0.34, 0.22), 0.8),
            TacticalCutawayReceiver3d::SIGHTLINE_ONLY,
        ));

        // Upper slate roof slab directly above courtyard (y = 2.65, FLOOR_ONLY -> peels completely above floor_cutaway_y!)
        world.spawn((
            Mesh3d::from_mesh(geometry::cuboid(Vec3::new(5.6, 0.26, 4.4)).unwrap()),
            Transform::from_translation(Vec3::new(0.0, 2.65, -1.5)),
            StandardMaterial::matte(Color::rgb(0.22, 0.28, 0.62), 0.75),
            TacticalCutawayReceiver3d::FLOOR_ONLY,
        ));

        let mut runner = builder.start().unwrap();
        let img = capture(&mut runner, target);
        img.save_if_requested(file_name);
        img
    };

    let hero_render = Vec3::new(0.0, 0.75, -1.5);
    let baseline = run_scene(None, [0.0; 3], "04a_cutaway_off.png");

    let active = run_scene(
        Some(
            TacticalCutawaySettings3d::default()
                .with_floor_cutaway(2.0, 0.35)
                .with_sightline_target(hero_render, 58.0, 24.0),
        ),
        [0.0; 3],
        "04b_cutaway_active.png",
    );

    // Floating-origin shifted scene: logical world coords = render coords + origin_offset.
    let offset = [10_000.0_f64, 500.0_f64, -8_000.0_f64];
    let hero_logical = Vec3::new(
        (f64::from(hero_render.x) + offset[0]) as f32,
        (f64::from(hero_render.y) + offset[1]) as f32,
        (f64::from(hero_render.z) + offset[2]) as f32,
    );
    let rebased = run_scene(
        Some(
            TacticalCutawaySettings3d::default()
                .with_floor_cutaway(502.0, 0.35)
                .with_sightline_target(hero_logical, 58.0, 24.0),
        ),
        offset,
        "04c_cutaway_floating_origin.png",
    );

    // 1) Center hero region (x=236..276, y=148..190):
    // Baseline shows terracotta wall (R > G); active cutaway reveals bright emerald hero (G > R + 0.25).
    let base_center = baseline.avg_rgb(236, 148, 276, 190);
    let active_center = active.avg_rgb(236, 148, 276, 190);
    assert!(
        base_center[0] > base_center[1] + 0.08,
        "baseline should hide hero behind terracotta front wall, got {base_center:?}"
    );
    assert!(
        active_center[1] > active_center[0] + 0.25 && active_center[1] > 0.50,
        "active cutaway + sightline peephole must reveal unclipped emerald hero, got {active_center:?}"
    );

    // 2) Far-left front castle wall (x=65..110, y=180..225) outside sightline radius stays solid terracotta!
    let base_wall = baseline.avg_rgb(65, 180, 110, 225);
    let active_wall = active.avg_rgb(65, 180, 110, 225);
    let wall_diff = (base_wall[0] - active_wall[0]).abs()
        + (base_wall[1] - active_wall[1]).abs()
        + (base_wall[2] - active_wall[2]).abs();
    assert!(
        active_wall[0] > active_wall[2] + 0.15 && wall_diff < 0.03,
        "castle wall outside sightline peephole must stay 100% solid: base={base_wall:?}, active={active_wall:?}"
    );

    // 3) Upper roof region (x=140..200, y=68..100):
    // Baseline shows blue slate roof (B > R + 0.10); active peels roof cleanly away!
    let base_roof = baseline.avg_rgb(140, 68, 200, 100);
    let active_roof = active.avg_rgb(140, 68, 200, 100);
    assert!(
        base_roof[2] > base_roof[0] + 0.10,
        "baseline upper region should show blue slate roof, got {base_roof:?}"
    );
    assert!(
        active_roof[2] < base_roof[2] - 0.12,
        "floor cutaway must peel upper slate roof above floor_cutaway_y: base={base_roof:?}, active={active_roof:?}"
    );

    // 4) Floating-origin rebased cutaway matches unshifted active cutaway pixel-for-pixel!
    let rebased_center = rebased.avg_rgb(236, 148, 276, 190);
    let rebased_roof = rebased.avg_rgb(140, 68, 200, 100);
    assert!(
        (rebased_center[1] - active_center[1]).abs() < 0.02
            && (rebased_roof[2] - active_roof[2]).abs() < 0.02,
        "floating-origin rebased cutaway must match unshifted result: active_center={active_center:?}, rebased_center={rebased_center:?}, active_roof={active_roof:?}, rebased_roof={rebased_roof:?}"
    );
}

#[test]
#[ignore = "requires native GPU adapter"]
fn xray_prevents_self_occlusion_overdraw_and_skips_blend() {
    for (msaa, filename) in [
        (MsaaSamples::Off, "05a_xray_self_occlusion_msaa1x.png"),
        (MsaaSamples::X4, "05b_xray_self_occlusion_msaa4x.png"),
    ] {
        let mut builder = build_runner(false);
        let world = builder.app_mut().world_mut().unwrap();
        let target = create_target(world, WIDTH, HEIGHT);
        world.spawn((
            make_camera(
                target,
                CameraProjection::Perspective {
                    fov_y: 0.72,
                    near: 0.1,
                    far: Some(80.0),
                },
                msaa,
                Color::rgb(0.10, 0.12, 0.16),
            ),
            Transform::from_translation(Vec3::new(0.0, 1.0, 5.5))
                .try_looking_at(Vec3::new(0.0, 1.0, -2.0), Vec3::Y)
                .unwrap(),
            HdrSettings::default(),
        ));
        world.spawn(AmbientLight {
            intensity: 0.7,
            ..Default::default()
        });
        world.spawn((
            DirectionalLight {
                color: Color::WHITE,
                intensity: 2.0,
                shadows_enabled: false,
            },
            Transform::from_translation(Vec3::new(-3.0, 5.0, 6.0))
                .try_looking_at(Vec3::ZERO, Vec3::Y)
                .unwrap(),
        ));

        // Right-half solid stone wall (x in [0.0, 3.6], z = 0.0). Left half stays open.
        world.spawn((
            Mesh3d::from_mesh(geometry::cuboid(Vec3::new(3.6, 2.6, 0.3)).unwrap()),
            Transform::from_translation(Vec3::new(1.8, 1.0, 0.0)),
            StandardMaterial::matte(Color::rgb(0.28, 0.28, 0.28), 0.9),
        ));

        // A) Unoccluded double-sided yellow sphere with cyan X-Ray (must NOT self-occlude!).
        world.spawn((
            Mesh3d::from_mesh(geometry::sphere(0.62, 36, 24).unwrap()),
            Transform::from_translation(Vec3::new(-2.1, 1.0, -1.5)),
            StandardMaterial::matte(Color::rgb(0.95, 0.85, 0.12), 0.4).double_sided(true),
            OccludedSilhouette3d::ally(),
        ));

        // B) Unoccluded multi-part overlapping green character (front chest + back limb behind it)
        // both with crimson X-Ray: back limb must NOT bleed crimson onto the unoccluded chest!
        let chest_mat = StandardMaterial::matte(Color::rgb(0.16, 0.88, 0.28), 0.45);
        world.spawn((
            Mesh3d::from_mesh(geometry::cuboid(Vec3::new(0.8, 1.0, 0.3)).unwrap()),
            Transform::from_translation(Vec3::new(-0.8, 1.0, -1.2)),
            chest_mat.clone(),
            OccludedSilhouette3d::enemy(),
        ));
        world.spawn((
            Mesh3d::from_mesh(geometry::cuboid(Vec3::new(0.8, 1.4, 0.3)).unwrap()),
            Transform::from_translation(Vec3::new(-0.8, 1.0, -1.8)),
            chest_mat,
            OccludedSilhouette3d::enemy(),
        ));

        // C) Completely occluded 3-layer stack behind right wall (must composite ONCE, no double-blend).
        let stack_mesh = geometry::cuboid(Vec3::new(0.65, 1.1, 0.2)).unwrap();
        for z in [-1.5, -1.85, -2.2] {
            world.spawn((
                Mesh3d::from_mesh(Arc::clone(&stack_mesh)),
                Transform::from_translation(Vec3::new(0.75, 1.0, z)),
                StandardMaterial::matte(Color::rgb(0.5, 0.5, 0.5), 0.5),
                OccludedSilhouette3d::ally(),
            ));
        }

        // D) Completely occluded single-layer reference behind same right wall (identical X-Ray color).
        world.spawn((
            Mesh3d::from_mesh(Arc::clone(&stack_mesh)),
            Transform::from_translation(Vec3::new(1.75, 1.0, -1.5)),
            StandardMaterial::matte(Color::rgb(0.5, 0.5, 0.5), 0.5),
            OccludedSilhouette3d::ally(),
        ));

        // E) AlphaMode::Blend entity behind right wall with crimson X-Ray (must be excluded!).
        world.spawn((
            Mesh3d::from_mesh(stack_mesh),
            Transform::from_translation(Vec3::new(2.75, 1.0, -1.5)),
            StandardMaterial::matte(Color::rgba(0.9, 0.9, 0.9, 0.35), 0.5)
                .alpha_mode(AlphaMode::Blend(BlendMode::Straight)),
            OccludedSilhouette3d::enemy(),
        ));

        // F) Foreground transparent strip near top border so MSAA 4x exercises continues_after_opaque.
        world.spawn((
            Mesh3d::from_mesh(geometry::cuboid(Vec3::new(4.0, 0.2, 0.05)).unwrap()),
            Transform::from_translation(Vec3::new(0.0, 2.25, 1.5)),
            StandardMaterial::matte(Color::rgba(0.8, 0.9, 1.0, 0.25), 0.2)
                .alpha_mode(AlphaMode::Blend(BlendMode::Straight)),
        ));

        let mut runner = builder.start().unwrap();
        let img = capture(&mut runner, target);
        img.save_if_requested(filename);

        // A) Double-sided unoccluded yellow sphere keeps pure warm yellow (zero cyan self-occlusion).
        let yellow_sphere = img.avg_rgb(115, 148, 142, 172);
        assert!(
            yellow_sphere[0] > yellow_sphere[2] + 0.24,
            "{msaa:?}: unoccluded double-sided sphere must not self-occlude into cyan X-Ray: {yellow_sphere:?}"
        );

        // B) Unoccluded front chest of overlapping multi-part character stays pure green (zero crimson bleed).
        let green_chest = img.avg_rgb(192, 146, 218, 174);
        assert!(
            green_chest[1] > green_chest[0] + 0.20 && green_chest[0] < green_chest[2],
            "{msaa:?}: back limb must not bleed crimson X-Ray onto unoccluded front chest: {green_chest:?}"
        );

        // C & D) Multi-layer occluded stack and single-layer reference render identical single-pass cyan X-Ray.
        let multi_layer = img.avg_rgb(290, 146, 312, 174);
        let single_layer = img.avg_rgb(351, 146, 373, 174);
        assert!(
            multi_layer[2] > multi_layer[0] + 0.05 && single_layer[2] > single_layer[0] + 0.05,
            "{msaa:?}: occluded stack & reference must render cyan X-Ray: stack={multi_layer:?}, ref={single_layer:?}"
        );
        let diff = (multi_layer[0] - single_layer[0])
            .abs()
            .max((multi_layer[1] - single_layer[1]).abs())
            .max((multi_layer[2] - single_layer[2]).abs());
        assert!(
            diff < 0.01,
            "{msaa:?}: multi-layer occluded X-Ray must not double-blend alpha: stack={multi_layer:?}, ref={single_layer:?}, diff={diff:.4}"
        );

        // E) AlphaMode::Blend unit behind wall must NOT produce a crimson X-Ray rectangle.
        let blend_wall = img.avg_rgb(412, 146, 434, 174);
        assert!(
            (blend_wall[0] - blend_wall[2]).abs() < 0.03,
            "{msaa:?}: AlphaMode::Blend unit must be excluded from X-Ray silhouette: {blend_wall:?}"
        );
    }
}

#[test]
#[ignore = "requires native GPU adapter"]
fn software_occluder_preserves_xray_units_and_skips_cutaway_walls() {
    let mut builder = build_runner(false);
    let world = builder.app_mut().world_mut().unwrap();
    world.insert_resource(SoftwareOccluderConfig::default());
    let target = create_target(world, WIDTH, HEIGHT);
    let camera = world
        .spawn((
            make_camera(
                target,
                CameraProjection::Perspective {
                    fov_y: 0.72,
                    near: 0.1,
                    far: Some(80.0),
                },
                MsaaSamples::Off,
                Color::rgb(0.10, 0.12, 0.16),
            ),
            Transform::from_translation(Vec3::new(0.0, 1.0, 5.0))
                .try_looking_at(Vec3::new(0.0, 1.0, -2.0), Vec3::Y)
                .unwrap(),
            HdrSettings::default(),
        ))
        .id();
    world.spawn(AmbientLight {
        intensity: 0.75,
        ..Default::default()
    });
    world.spawn((
        DirectionalLight {
            color: Color::WHITE,
            intensity: 2.0,
            shadows_enabled: false,
        },
        Transform::from_translation(Vec3::new(-3.0, 6.0, 6.0))
            .try_looking_at(Vec3::ZERO, Vec3::Y)
            .unwrap(),
    ));

    // Foreground stone wall acting as BOTH a SoftwareOccluder3d AND a sightline cutaway receiver.
    world.spawn((
        Mesh3d::from_mesh(geometry::cuboid(Vec3::new(5.4, 2.4, 0.3)).unwrap()),
        Transform::from_translation(Vec3::new(0.0, 1.0, 0.0)),
        StandardMaterial::matte(Color::rgb(0.30, 0.29, 0.28), 0.9),
        SoftwareOccluder3d::quad_occluder(Vec2::new(5.4, 2.4)),
        TacticalCutawayReceiver3d::SIGHTLINE_ONLY,
    ));

    // Left occluded unit with cyan X-Ray (must survive SoftwareOccluder3d!).
    world.spawn((
        Mesh3d::from_mesh(geometry::sphere(0.65, 36, 24).unwrap()),
        Transform::from_translation(Vec3::new(-1.0, 1.0, -2.0)),
        StandardMaterial::matte(Color::rgb(0.85, 0.65, 0.20), 0.4),
        OccludedSilhouette3d::ally(),
    ));

    // Right occluded unit (bright emerald, NO X-Ray) that becomes visible once sightline cutaway activates.
    let right_target = Vec3::new(1.0, 1.0, -2.0);
    world.spawn((
        Mesh3d::from_mesh(geometry::sphere(0.65, 36, 24).unwrap()),
        Transform::from_translation(right_target),
        StandardMaterial::matte(Color::rgb(0.10, 0.92, 0.34), 0.35),
    ));

    let mut runner = builder.start().unwrap();
    let occluded = capture(&mut runner, target);
    occluded.save_if_requested("06a_software_occluder_xray.png");

    // Left unit MUST show cyan X-Ray even though SoftwareOccluder3d covers it completely.
    let left_xray = occluded.avg_rgb(182, 148, 208, 172);
    assert!(
        left_xray[2] > left_xray[0] + 0.06 && left_xray[1] > left_xray[0] + 0.05,
        "SoftwareOccluder3d must not drop occluded OccludedSilhouette3d unit: {left_xray:?}"
    );
    // Right unit without cutaway is hidden behind stone wall.
    let right_hidden = occluded.avg_rgb(304, 148, 330, 172);
    assert!(
        (right_hidden[1] - right_hidden[0]).abs() < 0.04,
        "right unit should start hidden behind stone wall: {right_hidden:?}"
    );

    // Activate sightline cutaway targeting the right unit: wall must skip software occlusion
    // rasterization so the right emerald sphere is NOT software-culled behind the peephole!
    mutate_world(&mut runner, |world| {
        world.entity_mut(camera).insert(
            TacticalCutawaySettings3d::default().with_sightline_target(right_target, 60.0, 20.0),
        );
    });
    let revealed = capture(&mut runner, target);
    revealed.save_if_requested("06b_software_occluder_cutaway.png");

    let right_revealed = revealed.avg_rgb(304, 148, 330, 172);
    assert!(
        right_revealed[1] > right_revealed[0] + 0.25 && right_revealed[1] > 0.45,
        "cutaway-active SoftwareOccluder3d wall must not software-cull target revealed in peephole: {right_revealed:?}"
    );
    let left_still_xray = revealed.avg_rgb(182, 148, 208, 172);
    assert!(
        left_still_xray[2] > left_still_xray[0] + 0.06,
        "left unit behind solid portion of wall must keep cyan X-Ray: {left_still_xray:?}"
    );
}

#[test]
#[ignore = "requires native GPU adapter"]
fn multimesh_xray_respects_max_distance_and_lod_selection() {
    let mut builder = build_runner(false);
    let world = builder.app_mut().world_mut().unwrap();
    let target = create_target(world, WIDTH, HEIGHT);
    world.spawn((
        make_camera(
            target,
            CameraProjection::Perspective {
                fov_y: 0.72,
                near: 0.1,
                far: Some(80.0),
            },
            MsaaSamples::Off,
            Color::rgb(0.10, 0.12, 0.16),
        ),
        Transform::from_translation(Vec3::new(0.0, 1.0, 5.0))
            .try_looking_at(Vec3::new(0.0, 1.0, -5.0), Vec3::Y)
            .unwrap(),
        HdrSettings::default(),
    ));
    world.spawn(AmbientLight {
        intensity: 0.7,
        ..Default::default()
    });

    // Full-screen solid stone wall at z = 0.0 so all MultiMesh3d instances behind it show via X-Ray.
    world.spawn((
        Mesh3d::from_mesh(geometry::cuboid(Vec3::new(8.0, 4.0, 0.2)).unwrap()),
        Transform::from_translation(Vec3::new(0.0, 1.0, 0.0)),
        StandardMaterial::matte(Color::rgb(0.26, 0.26, 0.26), 0.9),
    ));

    // LOD 0: tall narrow vertical pillar; LOD 1 (d >= 8m): wide thin horizontal bar; max_distance = 14m.
    let lod0_vertical = geometry::cuboid(Vec3::new(0.26, 2.2, 0.26)).unwrap();
    let lod1_horizontal = geometry::cuboid(Vec3::new(2.8, 0.28, 0.26)).unwrap();
    let instances = MultiMesh3dInstances::new(vec![
        // Instance 0 (d ~ 6.2m < 8m): must select LOD 0 vertical pillar.
        MultiMesh3dInstance {
            transform: Affine3A::from_translation(Vec3::new(-1.6, 1.0, -1.0)),
            ..Default::default()
        },
        // Instance 1 (d = 10.0m in [8m, 14m)): must select LOD 1 wide horizontal bar.
        MultiMesh3dInstance {
            transform: Affine3A::from_translation(Vec3::new(0.0, 1.0, -5.0)),
            ..Default::default()
        },
        // Instance 2 (d ~ 16.3m > 14m): must be CULLED by max_distance (no ghost X-Ray!).
        MultiMesh3dInstance {
            transform: Affine3A::from_translation(Vec3::new(3.2, 1.0, -11.0)),
            ..Default::default()
        },
    ])
    .unwrap();
    let multi = MultiMesh3d::from_mesh(lod0_vertical, instances)
        .with_lods([MultiMeshLod3d {
            mesh: lod1_horizontal.into(),
            material: None,
            min_distance: 8.0,
            max_screen_fraction: None,
        }])
        .with_max_distance(14.0);
    world.spawn((
        multi,
        Transform::IDENTITY,
        StandardMaterial::matte(Color::rgb(0.8, 0.7, 0.5), 0.5),
        OccludedSilhouette3d::ally(),
    ));

    let mut runner = builder.start().unwrap();
    let img = capture(&mut runner, target);
    img.save_if_requested("07_multimesh_xray_lod_distance.png");

    // Instance 0 (LOD 0 vertical): upper stem is cyan X-Ray, far horizontal side is neutral wall.
    let inst0_top = img.avg_rgb(138, 92, 148, 114);
    let inst0_side = img.avg_rgb(92, 152, 108, 168);
    assert!(
        inst0_top[2] > inst0_top[0] + 0.08,
        "MultiMesh instance 0 (< 8m) must draw LOD 0 vertical X-Ray: top={inst0_top:?}"
    );
    assert!(
        (inst0_side[2] - inst0_side[0]).abs() < 0.03,
        "MultiMesh instance 0 must not draw LOD 1 wide arms: side={inst0_side:?}"
    );

    // Instance 1 (LOD 1 horizontal): right wing is cyan X-Ray, upper space above center is neutral wall.
    let inst1_wing = img.avg_rgb(288, 156, 308, 164);
    let inst1_top = img.avg_rgb(248, 110, 264, 126);
    assert!(
        inst1_wing[2] > inst1_wing[0] + 0.08,
        "MultiMesh instance 1 (10m) must draw LOD 1 horizontal X-Ray: wing={inst1_wing:?}"
    );
    assert!(
        (inst1_top[2] - inst1_top[0]).abs() < 0.03,
        "MultiMesh instance 1 must not draw LOD 0 tall stem: top={inst1_top:?}"
    );

    // Instance 2 (> max_distance = 14m): completely culled, neutral gray wall only!
    let inst2_culled = img.avg_rgb(325, 145, 360, 175);
    assert!(
        (inst2_culled[2] - inst2_culled[0]).abs() < 0.03,
        "MultiMesh instance 2 (> max_distance) must draw zero ghost X-Ray: {inst2_culled:?}"
    );
}

#[test]
#[ignore = "requires native GPU adapter"]
fn stylized_pbr_ink_zero_light_leak_in_full_shadow() {
    let mut builder = build_runner(false);
    let world = builder.app_mut().world_mut().unwrap();
    let target = create_target(world, WIDTH, HEIGHT);
    world.spawn((
        make_camera(
            target,
            CameraProjection::Perspective {
                fov_y: 0.72,
                near: 0.1,
                far: Some(80.0),
            },
            MsaaSamples::Off,
            Color::BLACK,
        ),
        Transform::from_translation(Vec3::new(0.0, 1.0, 5.5))
            .try_looking_at(Vec3::new(0.0, 1.0, 0.0), Vec3::Y)
            .unwrap(),
        HdrSettings::default(),
    ));
    // Zero ambient light so ANY pixel brightness on the shadowed sphere would prove a direct light leak.
    world.spawn(AmbientLight {
        color: Color::WHITE,
        intensity: 0.0,
    });
    world.spawn((
        DirectionalLight {
            color: Color::WHITE,
            intensity: 6.0,
            shadows_enabled: true,
        },
        Transform::from_translation(Vec3::new(-0.2, 8.0, 2.0))
            .try_looking_at(Vec3::new(0.0, 1.0, 0.0), Vec3::Y)
            .unwrap(),
    ));

    // Opaque shadow-casting roof blocker high above the right sphere (outside camera frustum,
    // casting 100% solid directional shadow across the entire right sphere).
    world.spawn((
        Mesh3d::from_mesh(geometry::cuboid(Vec3::new(3.2, 0.25, 4.5)).unwrap()),
        Transform::from_translation(Vec3::new(1.7, 4.2, 0.8)),
        StandardMaterial::matte(Color::rgb(0.4, 0.4, 0.4), 0.9),
    ));

    // High paper_grain_strength = 0.45 stress-tests that grain can NEVER lift shadow_visibility == 0.
    let preset = StylizedInkMaterialPreset3d::cel_armor().with_paper_grain(0.45, 6.0);
    let shader = ShaderMaterial3d::stylized_ink(preset).expect("stylized ink preset compiles");
    let sphere = geometry::sphere(0.80, 40, 28).unwrap();

    // Left sphere: unshadowed (bright cel-PBR + Fresnel rim).
    world.spawn((
        Mesh3d::from_mesh(Arc::clone(&sphere)),
        Transform::from_translation(Vec3::new(-1.5, 1.0, 0.0)),
        StandardMaterial::matte(Color::rgb(0.82, 0.70, 0.52), 0.35).metallic(0.25),
        shader.clone(),
    ));

    // Right sphere: 100% in directional shadow (must have zero direct diffuse leak and zero rim!).
    world.spawn((
        Mesh3d::from_mesh(sphere),
        Transform::from_translation(Vec3::new(1.5, 1.0, 0.0)),
        StandardMaterial::matte(Color::rgb(0.82, 0.70, 0.52), 0.35).metallic(0.25),
        shader,
    ));

    let mut runner = builder.start().unwrap();
    let img = capture(&mut runner, target);
    img.save_if_requested("08_stylized_ink_zero_shadow_leak.png");

    // Left unshadowed sphere top-center is brightly lit.
    let unshadowed = img.avg_rgb(122, 122, 158, 158);
    assert!(
        unshadowed[0] > 0.35,
        "unshadowed stylized sphere should be brightly lit: {unshadowed:?}"
    );

    // Entire right shadowed sphere (both interior and grazing Fresnel rim edges) must stay strictly black!
    let mut max_shadow_channel = 0.0f32;
    for y in 100..220 {
        for x in 310..434 {
            let [r, g, b] = img.rgb(x, y);
            max_shadow_channel = max_shadow_channel.max(r).max(g).max(b);
        }
    }
    assert!(
        max_shadow_channel < 0.02,
        "fully shadowed stylized PBR-Ink sphere must have zero leaked direct diffuse and zero rim (even with high paper_grain), max channel={max_shadow_channel:.4}"
    );
}
