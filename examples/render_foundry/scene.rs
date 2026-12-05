//! Builds the "Neon Foundry" production 3D scene and drives animation + interactive toggles.

use std::{error::Error, f32::consts::TAU, sync::Arc};

use nara::{
    asset::model::{Material3dAsset, Material3dDescriptor, MaterialAlphaMode, ShadingModel3d},
    core::Mat4,
    ecs::{With, Without},
    prelude::*,
    render_core::{
        Extent2d, PostProcessMode, RenderImage2d, RenderImagePacket, RenderTarget, ViewDimension,
        graph::PassId,
    },
    render_wgpu::{
        Bloom2d, Fxaa, PostProcess2d, PostProcessStage, RenderPassRegistry, SelectionOutline,
        Vignette,
        post_process::{BloomMode, HdrSettings, ToneMapping},
    },
    render3d::{
        Gpu3dPass, RenderFeature3dStage, geometry,
        vfx::{
            Decal3d, DecalCoverage3d, LifetimeCurve, ParticleEmitter3d, ParticleSettings3d,
            ParticleShape3d, Ribbon3d, TrailSettings3d,
        },
    },
    ui::{
        FontFace, Ui, UiDocument, UiSurfaceMode, UiValue,
        binding::{UiBindable, UiBindingAppExt},
        parse_blueprint,
    },
};

use crate::{
    custom_pipeline::ToonCustomPipeline,
    extensions::{
        ForcefieldRingFeature, FoundryConfig, ReactorMaterialParams, ScannerBeamFeature,
        TacticalEdgePostProcess, build_reactor_material,
    },
};

pub const CLUSTER_POINT_LIGHT_COUNT: usize = 122;
pub const RTT_WIDTH: u32 = 512;
pub const RTT_HEIGHT: u32 = 288;

#[derive(Component)]
pub struct MainCamera;

#[derive(Component)]
pub struct SecurityCamera;

#[derive(Component)]
pub struct ReactorCore;

#[derive(Component)]
pub struct ReactorCradle;

#[derive(Component)]
pub struct OrbitLight {
    pub radius: f32,
    pub height: f32,
    pub base_angle: f32,
    pub speed: f32,
    pub base_intensity: f32,
    pub phase: f32,
}

#[derive(Component)]
pub struct EnergyDrone {
    pub radius: f32,
    pub height: f32,
    pub speed: f32,
    pub phase: f32,
}

#[derive(Debug, Clone, Resource)]
pub struct FoundryHudState {
    pub mode: String,
    pub stats: String,
    pub toggles: String,
    pub core_status: String,
    pub light_count: String,
    pub rtt_status: String,
}

impl UiBindable for FoundryHudState {
    const FIELDS: &'static [&'static str] = &[
        "mode",
        "stats",
        "toggles",
        "core_status",
        "light_count",
        "rtt_status",
    ];

    fn ui_field(&self, field: &str) -> Option<UiValue> {
        let value = match field {
            "mode" => self.mode.as_str(),
            "stats" => self.stats.as_str(),
            "toggles" => self.toggles.as_str(),
            "core_status" => self.core_status.as_str(),
            "light_count" => self.light_count.as_str(),
            "rtt_status" => self.rtt_status.as_str(),
            _ => return None,
        };
        Some(UiValue::Str(value.into()))
    }

    fn set_ui_field(&mut self, _field: &str, _value: &UiValue) -> bool {
        false
    }
}

pub struct FoundryHandles {
    pub rtt_packet: RenderImagePacket,
}

fn mat_pbr(
    base_color: Color,
    metallic: f32,
    roughness: f32,
    emissive: Vec3,
) -> Result<StandardMaterial, Box<dyn Error>> {
    Ok(StandardMaterial(Arc::new(Material3dAsset::new(
        Material3dDescriptor {
            base_color,
            metallic,
            roughness,
            emissive,
            ..Default::default()
        },
    )?)))
}

fn make_environment_cubemap(warm: bool) -> Result<EnvironmentMap, Box<dyn Error>> {
    const SIDE: usize = 32;
    let mut faces = std::array::from_fn(|_| {
        if warm {
            vec![[0.08, 0.045, 0.025]; SIDE * SIDE]
        } else {
            vec![[0.025, 0.045, 0.085]; SIDE * SIDE]
        }
    });
    // +Y ceiling light strip
    for row in faces[2].chunks_exact_mut(SIDE).skip(10).take(12) {
        row[4..28].fill(if warm {
            [3.2, 1.8, 0.7]
        } else {
            [0.9, 2.3, 3.6]
        });
    }
    // +X / -X accent panels
    for row in faces[0].chunks_exact_mut(SIDE).skip(8).take(16) {
        row[8..24].fill([2.8, 1.35, 0.45]);
    }
    for row in faces[1].chunks_exact_mut(SIDE).skip(8).take(16) {
        row[8..24].fill([0.38, 1.75, 2.95]);
    }
    // -Y dark industrial floor bounce
    faces[3].fill([0.04, 0.05, 0.065]);
    Ok(EnvironmentMap::cubemap(SIDE as u32, faces)?)
}

fn look_at_transform(eye: Vec3, target: Vec3) -> Transform3d {
    let forward = (target - eye).normalize_or(Vec3::NEG_Z);
    let right = forward.cross(Vec3::Y).normalize_or(Vec3::X);
    let up = right.cross(forward).normalize_or(Vec3::Y);
    let rotation = Quat::from_mat3(&nara::core::Mat3::from_cols(right, up, -forward));
    Transform3d {
        translation: eye,
        rotation,
        scale: Vec3::ONE,
    }
}

/// Installs the L1–L3 extensions (or replaces `ViewDimension::ThreeD` with the L4 custom
/// `ToonCustomPipeline`), builds the Neon Foundry scene, and mounts both 2D and 3D Fret UI.
pub fn setup_foundry(
    app: &mut App,
    main_target: RenderTarget,
    custom_pipeline: bool,
    interactive: bool,
) -> Result<FoundryHandles, Box<dyn Error>> {
    let rtt_packet = RenderImagePacket::new(
        RenderImage2d::allocate_handle()?,
        Extent2d::new(RTT_WIDTH, RTT_HEIGHT).expect("non-empty RTT extent"),
    )?
    .with_post_process_mode(PostProcessMode::Disabled);

    app.insert_resource(FoundryConfig::new(custom_pipeline))?
        .insert_resource(HdrSettings {
            tone_mapping: ToneMapping::AgX,
            bloom: BloomMode::MipChain,
        })?
        .insert_resource(PostProcess2d {
            bloom: Some(Bloom2d {
                threshold: 1.05,
                intensity: 0.42,
                radius: 8.0,
            }),
            ..Default::default()
        })?;

    // Wire L2 / L3 / L4 render pipeline extensions on `NonSend<RenderPassRegistry>`.
    {
        let world = app.world_mut()?;
        if !custom_pipeline {
            world
                .resource_mut::<RenderImageTargets>()
                .insert(rtt_packet);
        }
        let mut registry = world.non_send_mut::<RenderPassRegistry>();
        if custom_pipeline {
            registry.remove_view_pass(ViewDimension::ThreeD);
            registry.register_view_pass(ViewDimension::ThreeD, ToonCustomPipeline::default())?;
        } else if let Some(pass3d) = registry.view_pass_mut::<Gpu3dPass>(ViewDimension::ThreeD) {
            pass3d.register_feature(
                RenderFeature3dStage::AfterOpaque,
                ForcefieldRingFeature::default(),
            );
            pass3d.register_feature(
                RenderFeature3dStage::AfterTransparent,
                ScannerBeamFeature::default(),
            );
        }

        // L2 custom depth+normal edge pass (runs before tone mapping on the main target only).
        registry.register_post_process(
            TacticalEdgePostProcess::PASS_ID,
            PostProcessStage::BeforeToneMapping,
            TacticalEdgePostProcess::new(main_target),
        )?;
        // Built-in selection outline driven by `Outline3d::VISIBLE` on the hero reactor.
        if !custom_pipeline {
            registry.register_post_process(
                PassId("foundry.selection_outline"),
                PostProcessStage::AfterToneMapping,
                SelectionOutline::from_view_mask(
                    Color::rgba(1.0, 0.78, 0.18, 0.92),
                    Outline3d::MASK_LABEL,
                ),
            )?;
        }
        registry.register_post_process(
            PassId("foundry.fxaa"),
            PostProcessStage::AfterToneMapping,
            Fxaa::default().with_target_filter(move |frame| frame.logical_target() == main_target),
        )?;
        registry.register_post_process(
            PassId("foundry.vignette"),
            PostProcessStage::AfterToneMapping,
            Vignette::new(0.28, 0.62)
                .with_roundness(0.35)
                .with_target_filter(move |frame| frame.logical_target() == main_target),
        )?;
    }

    // Build shared procedural geometry.
    let floor_mesh = geometry::plane(Vec2::new(34.0, 32.0))?;
    let wall_mesh = geometry::cuboid(Vec3::new(34.0, 11.0, 0.6))?;
    let pillar_mesh = geometry::cuboid(Vec3::new(0.85, 7.6, 0.85))?;
    let trim_mesh = geometry::cuboid(Vec3::new(0.14, 6.2, 0.92))?;
    let beam_mesh = geometry::cuboid(Vec3::new(18.0, 0.48, 0.65))?;
    let pedestal_mesh = geometry::cylinder(1.55, 0.55, 32)?;
    let reactor_sphere = geometry::sphere(0.95, 48, 32)?;
    let reactor_torus = geometry::torus(1.38, 0.11, 48, 16)?;
    let gallery_sphere = geometry::sphere(0.46, 36, 24)?;
    let gallery_base = geometry::cylinder(0.56, 0.35, 24)?;
    let screen_quad = geometry::quad(Vec2::new(3.5, 2.0))?;
    let screen_bezel = geometry::cuboid(Vec3::new(3.75, 2.25, 0.18))?;
    let drone_mesh = geometry::icosphere(0.16, 2)?;
    let translucent_shield = geometry::cylinder(1.82, 0.75, 40)?;

    let floor_mat = mat_pbr(Color::rgb(0.10, 0.12, 0.16), 0.62, 0.34, Vec3::ZERO)?;
    let wall_mat = mat_pbr(Color::rgb(0.08, 0.10, 0.14), 0.35, 0.55, Vec3::ZERO)?;
    let pillar_mat = mat_pbr(Color::rgb(0.14, 0.17, 0.22), 0.72, 0.30, Vec3::ZERO)?;
    let cyan_trim_mat = mat_pbr(
        Color::rgb(0.15, 0.85, 1.0),
        0.1,
        0.2,
        Vec3::new(0.35, 2.2, 3.0),
    )?;
    let amber_trim_mat = mat_pbr(
        Color::rgb(1.0, 0.65, 0.18),
        0.1,
        0.2,
        Vec3::new(2.8, 1.25, 0.22),
    )?;
    let pedestal_mat = mat_pbr(Color::rgb(0.16, 0.20, 0.26), 0.80, 0.22, Vec3::ZERO)?;
    let bezel_mat = mat_pbr(Color::rgb(0.12, 0.14, 0.18), 0.85, 0.24, Vec3::ZERO)?;
    let drone_mat = mat_pbr(
        Color::rgb(0.7, 0.95, 1.0),
        0.2,
        0.15,
        Vec3::new(0.7, 2.5, 3.5),
    )?;
    let shield_mat = StandardMaterial(Arc::new(Material3dAsset::new(Material3dDescriptor {
        base_color: Color::rgba(0.14, 0.72, 1.0, 0.16),
        metallic: 0.0,
        roughness: 0.12,
        emissive: Vec3::new(0.05, 0.35, 0.55),
        alpha_mode: MaterialAlphaMode::Blend,
        double_sided: true,
        ..Default::default()
    })?));

    // L1 custom WESL reactor material (multi-module WESL + typed uniform parameters).
    let reactor_params = ReactorMaterialParams {
        time: 1.25,
        pulse_color: Vec3::new(0.16, 0.92, 1.35),
        scan_density: 11.0,
    };
    let reactor_custom_mat = build_reactor_material(&reactor_params)?;
    let reactor_base_mat = mat_pbr(
        Color::rgb(0.14, 0.36, 0.52),
        0.78,
        0.18,
        if custom_pipeline {
            Vec3::new(0.25, 1.25, 1.75)
        } else {
            Vec3::ZERO
        },
    )?;

    // Showcase material gallery (clearcoat car paint, velvet sheen, chrome, brushed copper).
    let gallery_materials = [
        StandardMaterial(Arc::new(Material3dAsset::new(Material3dDescriptor {
            base_color: Color::rgb(0.84, 0.12, 0.14),
            metallic: 0.15,
            roughness: 0.36,
            clearcoat_factor: 1.0,
            clearcoat_roughness: 0.06,
            ..Default::default()
        })?)),
        StandardMaterial(Arc::new(Material3dAsset::new(Material3dDescriptor {
            base_color: Color::rgb(0.16, 0.22, 0.44),
            metallic: 0.0,
            roughness: 0.72,
            sheen_color: Vec3::new(0.75, 0.88, 1.0),
            sheen_roughness: 0.35,
            ..Default::default()
        })?)),
        mat_pbr(Color::rgb(0.92, 0.94, 0.98), 1.0, 0.08, Vec3::ZERO)?,
        mat_pbr(Color::rgb(0.88, 0.52, 0.26), 0.95, 0.24, Vec3::ZERO)?,
    ];

    let cool_env = make_environment_cubemap(false)?;
    let warm_env = make_environment_cubemap(true)?;

    let world = app.world_mut()?;

    // Main camera (framed architectural perspective).
    let main_cam_transform =
        look_at_transform(Vec3::new(0.0, 4.15, 10.6), Vec3::new(0.4, 2.0, -0.5));
    let mut main_cam = world.spawn((
        Name::new("FoundryMainCamera"),
        MainCamera,
        Camera3d {
            target: main_target,
            projection: Projection3d::Perspective {
                fov_y: 47.0_f32.to_radians(),
                near: 0.1,
                far: None,
            },
            msaa: MsaaSamples::X4,
            ..Default::default()
        },
        main_cam_transform,
        Skybox {
            color: Color::rgb(0.02, 0.03, 0.05),
            image: None,
            procedural: Some(ProceduralSky {
                zenith: Color::rgb(0.015, 0.030, 0.065),
                horizon: Color::rgb(0.045, 0.075, 0.125),
                ground: Color::rgb(0.015, 0.020, 0.032),
            }),
        },
        cool_env.clone(),
        GtaoSettings {
            radius: 0.85,
            intensity: 1.0,
        },
        Fog3d {
            mode: FogMode3d::Exponential { density: 0.024 },
            color: Color::rgb(0.03, 0.055, 0.095),
            base_height: 0.5,
            height_falloff: 0.35,
            sun_scattering: Color::rgb(0.16, 0.11, 0.06),
        },
    ));
    if interactive {
        let mut fly = FlyCamera3d::default();
        fly.speed = 7.5;
        main_cam.insert(fly);
    }

    // Secondary Security Camera targeting the same-frame RTT image (`BaseColorRenderImage`).
    if !custom_pipeline {
        world.spawn((
            Name::new("SecurityRttCamera"),
            SecurityCamera,
            Camera3d {
                target: RenderTarget::Image(rtt_packet.image()),
                projection: Projection3d::Perspective {
                    fov_y: 54.0_f32.to_radians(),
                    near: 0.1,
                    far: None,
                },
                msaa: MsaaSamples::Off,
                ..Default::default()
            },
            look_at_transform(Vec3::new(1.85, 3.6, -1.55), Vec3::new(-1.1, 1.6, 1.5)),
            cool_env.clone(),
        ));
    }

    // Architecture: floor, back bulkhead, overhead beams, 6 industrial ribs with glowing strips.
    world.spawn((
        Name::new("FoundryFloor"),
        Mesh3d(floor_mesh),
        floor_mat,
        Transform3d::IDENTITY,
    ));
    world.spawn((
        Name::new("BackBulkhead"),
        Mesh3d(wall_mesh),
        wall_mat,
        Transform3d::from_translation(Vec3::new(0.0, 4.5, -7.2)),
    ));
    for z in [-4.5_f32, 0.0, 4.5] {
        world.spawn((
            Name::new("OverheadBeam"),
            Mesh3d(Arc::clone(&beam_mesh)),
            pillar_mat.clone(),
            Transform3d::from_translation(Vec3::new(0.0, 7.3, z)),
        ));
        for (side_idx, x) in [-7.2_f32, 7.2].into_iter().enumerate() {
            world.spawn((
                Name::new("FoundryPillar"),
                Mesh3d(Arc::clone(&pillar_mesh)),
                pillar_mat.clone(),
                Transform3d::from_translation(Vec3::new(x, 3.8, z)),
            ));
            let trim_x = x + if side_idx == 0 { 0.45 } else { -0.45 };
            world.spawn((
                Name::new("PillarTrim"),
                Mesh3d(Arc::clone(&trim_mesh)),
                if side_idx == 0 {
                    cyan_trim_mat.clone()
                } else {
                    amber_trim_mat.clone()
                },
                Transform3d::from_translation(Vec3::new(trim_x, 3.6, z)),
            ));
        }
    }

    // Hero Centerpiece: Reactor pedestal + L1 WESL Reactor Core (+ SelectionOutline) + rotating torus + translucent containment shield.
    world.spawn((
        Name::new("ReactorPedestal"),
        Mesh3d(pedestal_mesh),
        pedestal_mat,
        Transform3d::from_translation(Vec3::new(0.0, 0.275, 0.0)),
    ));
    world.spawn((
        Name::new("HeroReactorCore"),
        ReactorCore,
        Mesh3d(reactor_sphere),
        reactor_base_mat,
        reactor_custom_mat,
        Outline3d::VISIBLE,
        Transform3d::from_translation(Vec3::new(0.0, 2.15, 0.0)),
    ));
    world.spawn((
        Name::new("ReactorCradle"),
        ReactorCradle,
        Mesh3d(reactor_torus),
        amber_trim_mat.clone(),
        Transform3d {
            translation: Vec3::new(0.0, 2.15, 0.0),
            rotation: Quat::from_rotation_x(0.75),
            scale: Vec3::ONE,
        },
    ));
    if !custom_pipeline {
        world.spawn((
            Name::new("TranslucentContainmentField"),
            Mesh3d(translucent_shield),
            shield_mat,
            Transform3d::from_translation(Vec3::new(0.0, 0.95, 0.0)),
        ));
    }

    // PBR material gallery (Clearcoat, Sheen, Chrome, Copper) along the foreground arc.
    let gallery_positions = [
        Vec3::new(-3.4, 0.85, 2.2),
        Vec3::new(-1.8, 0.85, 3.1),
        Vec3::new(1.8, 0.85, 3.1),
        Vec3::new(3.4, 0.85, 2.2),
    ];
    for (pos, material) in gallery_positions.into_iter().zip(gallery_materials) {
        world.spawn((
            Name::new("GalleryPedestal"),
            Mesh3d(Arc::clone(&gallery_base)),
            pillar_mat.clone(),
            Transform3d::from_translation(Vec3::new(pos.x, 0.175, pos.z)),
        ));
        world.spawn((
            Name::new("GallerySphere"),
            Mesh3d(Arc::clone(&gallery_sphere)),
            material,
            Transform3d::from_translation(pos),
        ));
    }

    // Live Same-Frame RTT Security Monitor mounted on the right side of the bay.
    let monitor_pos = Vec3::new(4.25, 2.65, -2.55);
    let monitor_rot = Quat::from_rotation_y(-0.42);
    world.spawn((
        Name::new("SecurityMonitorBezel"),
        Mesh3d(screen_bezel),
        bezel_mat,
        Transform3d {
            translation: monitor_pos + monitor_rot * Vec3::new(0.0, 0.0, -0.12),
            rotation: monitor_rot,
            scale: Vec3::ONE,
        },
    ));
    let monitor_material =
        StandardMaterial(Arc::new(Material3dAsset::new(Material3dDescriptor {
            base_color: if custom_pipeline {
                Color::rgb(0.18, 0.68, 0.92)
            } else {
                Color::WHITE
            },
            shading_model: ShadingModel3d::Unlit,
            emissive: if custom_pipeline {
                Vec3::new(0.12, 0.45, 0.65)
            } else {
                Vec3::ZERO
            },
            ..Default::default()
        })?));
    if custom_pipeline {
        world.spawn((
            Name::new("SecurityMonitorDisplay"),
            Mesh3d(screen_quad),
            monitor_material,
            Transform3d {
                translation: monitor_pos,
                rotation: monitor_rot,
                scale: Vec3::ONE,
            },
        ));
    } else {
        world.spawn((
            Name::new("SecurityMonitorDisplay"),
            Mesh3d(screen_quad),
            monitor_material.with_base_color_render_image(rtt_packet.image()),
            Transform3d {
                translation: monitor_pos,
                rotation: monitor_rot,
                scale: Vec3::ONE,
            },
        ));
    }

    // Two localized ReflectionProbe3d boxes (cool reactor bay vs warm forge side).
    world.spawn((
        Name::new("CoolReactorProbe"),
        ReflectionProbe3d {
            environment: cool_env,
            half_extents: Vec3::new(5.0, 4.0, 5.0),
            edge_blend: 0.35,
            priority: 2,
        },
        Transform3d::from_translation(Vec3::new(-2.0, 2.5, 1.0)),
    ));
    world.spawn((
        Name::new("WarmForgeProbe"),
        ReflectionProbe3d {
            environment: warm_env,
            half_extents: Vec3::new(5.5, 4.0, 5.5),
            edge_blend: 0.35,
            priority: 1,
        },
        Transform3d::from_translation(Vec3::new(3.0, 2.5, 0.0)),
    ));

    // Lighting: AmbientLight + 1 shadow-casting DirectionalLight + 4 shadow-casting SpotLights + 2 shadow-casting PointLights + 122 Clustered PointLights = 128 local lights.
    world.spawn((
        Name::new("FoundryAmbientLight"),
        AmbientLight {
            color: Color::rgb(0.45, 0.62, 0.85),
            intensity: if custom_pipeline { 0.34 } else { 0.14 },
        },
    ));
    world.spawn((
        Name::new("FoundryKeySun"),
        DirectionalLight {
            color: Color::rgb(0.95, 0.92, 1.0),
            intensity: 2.3,
            shadows_enabled: true,
        },
        look_at_transform(Vec3::new(-6.0, 11.0, 8.0), Vec3::ZERO),
    ));

    let spot_specs = [
        (
            Vec3::new(-4.5, 6.4, 3.8),
            Vec3::new(0.0, 1.4, 0.0),
            Color::rgb(0.35, 0.85, 1.0),
            42.0,
        ),
        (
            Vec3::new(4.5, 6.4, 3.8),
            Vec3::new(0.0, 1.4, 0.0),
            Color::rgb(1.0, 0.62, 0.25),
            42.0,
        ),
        (
            Vec3::new(0.0, 6.6, 5.2),
            Vec3::new(0.0, 0.8, 2.8),
            Color::rgb(0.92, 0.96, 1.0),
            34.0,
        ),
        (
            Vec3::new(2.2, 5.8, 1.6),
            monitor_pos,
            Color::rgb(0.55, 0.92, 1.0),
            28.0,
        ),
    ];
    for (pos, aim, color, intensity) in spot_specs {
        world.spawn((
            Name::new("FoundrySpot"),
            SpotLight {
                color,
                intensity,
                range: 18.0,
                inner_angle: 0.24,
                outer_angle: 0.56,
                shadows_enabled: true,
            },
            look_at_transform(pos, aim),
        ));
    }

    // 2 shadow-casting hero point lights.
    world.spawn((
        Name::new("ReactorCorePointLight"),
        PointLight {
            color: Color::rgb(0.28, 0.88, 1.0),
            intensity: 18.0,
            range: 12.0,
            shadows_enabled: true,
        },
        Transform3d::from_translation(Vec3::new(0.0, 3.4, 0.5)),
    ));
    world.spawn((
        Name::new("AmberForgePointLight"),
        PointLight {
            color: Color::rgb(1.0, 0.52, 0.16),
            intensity: 15.0,
            range: 11.0,
            shadows_enabled: true,
        },
        Transform3d::from_translation(Vec3::new(3.2, 2.2, 2.8)),
    ));

    // 122 dynamic Clustered Forward point lights orbiting on 3 tiered rings.
    for i in 0..CLUSTER_POINT_LIGHT_COUNT {
        let tier = i % 3;
        let radius = match tier {
            0 => 3.2,
            1 => 5.4,
            _ => 7.4,
        };
        let height = match tier {
            0 => 0.65,
            1 => 2.8,
            _ => 5.1,
        };
        let base_angle = (i as f32 / CLUSTER_POINT_LIGHT_COUNT as f32) * TAU;
        let speed = if i % 2 == 0 { 0.28 } else { -0.22 };
        let color = match i % 4 {
            0 => Color::rgb(0.18, 0.88, 1.0),
            1 => Color::rgb(1.0, 0.56, 0.16),
            2 => Color::rgb(0.62, 0.35, 1.0),
            _ => Color::rgb(0.22, 1.0, 0.68),
        };
        let base_intensity = if tier == 0 { 2.8 } else { 2.1 };
        let (s, c) = base_angle.sin_cos();
        world.spawn((
            Name::new("ClusteredRingLight"),
            OrbitLight {
                radius,
                height,
                base_angle,
                speed,
                base_intensity,
                phase: i as f32 * 0.37,
            },
            PointLight {
                color,
                intensity: base_intensity,
                range: 4.8,
                shadows_enabled: false,
            },
            Transform3d::from_translation(Vec3::new(c * radius, height, s * radius)),
        ));
    }

    // 3D Decals projected onto the floor around the reactor pad.
    let decal_specs = [
        (
            Vec3::new(0.0, 0.02, 0.0),
            Vec3::new(2.5, 2.5, 0.35),
            Color::rgba(0.18, 0.85, 1.0, 0.32),
            DecalCoverage3d::Ellipse { feather: 0.18 },
        ),
        (
            Vec3::new(-2.8, 0.02, 1.8),
            Vec3::new(0.95, 0.95, 0.25),
            Color::rgba(1.0, 0.62, 0.14, 0.42),
            DecalCoverage3d::Box { feather: 0.12 },
        ),
        (
            Vec3::new(2.8, 0.02, 1.8),
            Vec3::new(0.95, 0.95, 0.25),
            Color::rgba(1.0, 0.62, 0.14, 0.42),
            DecalCoverage3d::Box { feather: 0.12 },
        ),
        (
            Vec3::new(0.0, 0.02, 3.7),
            Vec3::new(1.8, 0.45, 0.25),
            Color::rgba(0.24, 0.92, 0.72, 0.38),
            DecalCoverage3d::Box { feather: 0.15 },
        ),
    ];
    for (order, (pos, half_extents, color, coverage)) in decal_specs.into_iter().enumerate() {
        world.spawn((
            Name::new("FloorHazardDecal"),
            Decal3d {
                half_extents,
                color,
                coverage,
                order: order as i32,
            },
            Transform3d {
                translation: pos,
                rotation: Quat::from_rotation_x(-std::f32::consts::FRAC_PI_2),
                scale: Vec3::ONE,
            },
        ));
    }

    // 3D VFX: Soft-depth plasma spark emitters and orbiting Ribbon3d drones.
    for (idx, offset) in [Vec3::new(-0.9, 0.7, 0.2), Vec3::new(0.9, 0.7, -0.2)]
        .into_iter()
        .enumerate()
    {
        let mut emitter = ParticleEmitter3d::new(ParticleSettings3d {
            shape: ParticleShape3d::VelocityStretched {
                stretch_seconds: 0.08,
            },
            rate: 60.0,
            lifetime: 0.65,
            velocity: Vec3::new(0.0, 2.4, 0.0),
            velocity_spread: Vec3::new(0.9, 0.6, 0.9),
            gravity: Vec3::new(0.0, -0.8, 0.0),
            drag: 0.35,
            size: LifetimeCurve::linear(0.11, 0.02),
            color: LifetimeCurve::linear(
                if idx == 0 {
                    Color::rgba(0.35, 1.6, 2.4, 0.95)
                } else {
                    Color::rgba(2.2, 1.1, 0.25, 0.95)
                },
                Color::rgba(0.2, 0.4, 0.8, 0.0),
            ),
            texture: None,
            soft_depth: 0.35,
            max_particles: 96,
            seed: 42 + idx as u64,
        });
        emitter.burst(28);
        world.spawn((
            Name::new("PlasmaSparkEmitter"),
            emitter,
            Transform3d::from_translation(offset),
        ));
    }

    for (idx, (radius, height, speed, phase, head_color)) in [
        (
            2.45_f32,
            2.65_f32,
            1.35_f32,
            0.0_f32,
            Color::rgba(0.3, 1.9, 2.8, 0.92),
        ),
        (
            2.75_f32,
            1.65_f32,
            -1.15_f32,
            2.4_f32,
            Color::rgba(2.6, 1.15, 0.25, 0.92),
        ),
    ]
    .into_iter()
    .enumerate()
    {
        let (s, c) = phase.sin_cos();
        world.spawn((
            Name::new(format!("EnergyDrone{idx}")),
            EnergyDrone {
                radius,
                height,
                speed,
                phase,
            },
            Mesh3d(Arc::clone(&drone_mesh)),
            drone_mat.clone(),
            Ribbon3d::new(TrailSettings3d {
                emitting: true,
                lifetime: 0.55,
                min_distance: 0.04,
                width: LifetimeCurve::linear(0.16, 0.0),
                color: LifetimeCurve::linear(head_color, Color::rgba(0.1, 0.3, 0.6, 0.0)),
                texture: None,
                soft_depth: 0.25,
                max_points: 56,
            }),
            Transform3d::from_translation(Vec3::new(c * radius, height, s * radius)),
        ));
    }

    // Mount Fret 2D ScreenOverlay HUD + 3D WorldSpace3d diegetic telemetry console.
    let templates = parse_blueprint(include_str!("foundry.fret"))?;
    let font = FontFace::from_bytes(
        include_bytes!("../../reference-game/assets/fonts/NotoSansSC-Callsign.otf").to_vec(),
        0,
    )?;

    let mut hud_doc = UiDocument::new(templates.clone(), "FoundryHud")?;
    hud_doc.register_font_face(&font);
    let mut world_doc = UiDocument::new(templates, "ReactorTelemetry")?;
    world_doc.register_font_face(&font);

    let (hud_id, world_ui_id) = {
        let mut ui = world.non_send_mut::<Ui>();
        let hud_id = ui.mount(
            hud_doc,
            UiSurfaceMode::ScreenOverlay {
                target: main_target,
            },
        );
        let world_transform = Mat4::from_scale_rotation_translation(
            Vec3::ONE,
            Quat::from_rotation_y(0.45),
            Vec3::new(-4.15, 2.45, -2.35),
        );
        let world_ui_id = ui.mount(
            world_doc,
            UiSurfaceMode::WorldSpace3d {
                transform: world_transform,
                size_meters: Vec2::new(2.8, 1.7),
                resolution: Extent2d::new(560, 340).expect("non-empty world UI resolution"),
                double_sided: true,
                depth_test: true,
            },
        );
        (hud_id, world_ui_id)
    };

    let initial_hud = FoundryHudState {
        mode: if custom_pipeline {
            "MODE: L4 Custom Toon RenderViewPass + Shared Depth/Normal Ink".to_owned()
        } else {
            "MODE: L1 WESL + L2 Depth/Normal Edge + L3 Features & Same-Frame RTT".to_owned()
        },
        stats: if custom_pipeline {
            "L4 Custom Toon Pass | Shared Depth+Normal Ink | Bloom + AgX | FXAA".to_owned()
        } else {
            "128 Clustered Lights | 4x MSAA | GTAO | Bloom MipChain + AgX".to_owned()
        },
        toggles: if custom_pipeline {
            "EdgeInk: ON | RimLit: ON | WorldSpace3d UI: LIVE".to_owned()
        } else {
            "EdgeScan: ON | Forcefield: ON | Scanner: ON | RTT Monitor: LIVE".to_owned()
        },
        core_status: if custom_pipeline {
            "RENDERER: L4 CUSTOM TOON".to_owned()
        } else {
            "CORE: L1 WESL PLASMA ONLINE".to_owned()
        },
        light_count: "ACTIVE LOCAL LIGHTS: 128".to_owned(),
        rtt_status: if custom_pipeline {
            "SHARED DEPTH/NORMAL: ACTIVE".to_owned()
        } else {
            "RTT SECURITY FEED: 512x288".to_owned()
        },
    };

    app.insert_resource(initial_hud)?
        .bind_ui_resource::<FoundryHudState>(hud_id, "")?
        .bind_ui_resource::<FoundryHudState>(world_ui_id, "")?
        .add_systems(Update, (animate_foundry, handle_toggles))?;

    Ok(FoundryHandles { rtt_packet })
}

type CradleQuery<'w, 's> = Query<
    'w,
    's,
    &'static mut Transform3d,
    (
        With<ReactorCradle>,
        Without<OrbitLight>,
        Without<EnergyDrone>,
        Without<SecurityCamera>,
    ),
>;
type OrbitLightQuery<'w, 's> = Query<
    'w,
    's,
    (
        &'static OrbitLight,
        &'static mut Transform3d,
        &'static mut PointLight,
    ),
    (
        Without<ReactorCradle>,
        Without<EnergyDrone>,
        Without<SecurityCamera>,
    ),
>;
type DroneQuery<'w, 's> = Query<
    'w,
    's,
    (&'static EnergyDrone, &'static mut Transform3d),
    (
        Without<ReactorCradle>,
        Without<OrbitLight>,
        Without<SecurityCamera>,
    ),
>;
type SecurityCamQuery<'w, 's> = Query<
    'w,
    's,
    &'static mut Transform3d,
    (
        With<SecurityCamera>,
        Without<ReactorCradle>,
        Without<OrbitLight>,
        Without<EnergyDrone>,
    ),
>;

fn animate_foundry(
    time: Res<VirtualTime>,
    mut config: ResMut<FoundryConfig>,
    mut reactor_q: Query<&mut Material3d, With<ReactorCore>>,
    mut cradle_q: CradleQuery<'_, '_>,
    mut lights_q: OrbitLightQuery<'_, '_>,
    mut drones_q: DroneQuery<'_, '_>,
    mut sec_cam_q: SecurityCamQuery<'_, '_>,
) {
    let dt = time.delta_seconds().clamp(0.0, 0.05);
    config.time_seconds += dt;
    let t = config.time_seconds;

    if let Ok(mut mat) = reactor_q.single_mut() {
        let _ = mat.set_parameters(&ReactorMaterialParams {
            time: t,
            pulse_color: Vec3::new(0.16, 0.92, 1.35),
            scan_density: 11.0,
        });
    }

    if let Ok(mut cradle) = cradle_q.single_mut() {
        cradle.rotation =
            Quat::from_rotation_y(t * 0.75) * Quat::from_rotation_x(0.75 + 0.15 * (t * 0.9).sin());
    }

    if config.lights_animated {
        for (orbit, mut tr, mut light) in &mut lights_q {
            let angle = orbit.base_angle + t * orbit.speed;
            let (s, c) = angle.sin_cos();
            tr.translation = Vec3::new(
                c * orbit.radius,
                orbit.height + 0.12 * (t * 1.7 + orbit.phase).sin(),
                s * orbit.radius,
            );
            light.intensity = orbit.base_intensity * (0.72 + 0.28 * (t * 2.4 + orbit.phase).sin());
        }
    }

    for (drone, mut tr) in &mut drones_q {
        let angle = drone.phase + t * drone.speed;
        let (s, c) = angle.sin_cos();
        tr.translation = Vec3::new(
            c * drone.radius,
            drone.height + 0.35 * (t * 2.1 + drone.phase).sin(),
            s * drone.radius,
        );
    }

    if let Ok(mut cam_tr) = sec_cam_q.single_mut() {
        let sway = (t * 0.45).sin();
        let eye = Vec3::new(1.85 + sway * 0.25, 3.6 + sway * 0.1, -1.55);
        *cam_tr = look_at_transform(eye, Vec3::new(-1.1, 1.6, 1.5));
    }
}

fn handle_toggles(
    keys: Res<ButtonInput<KeyCode>>,
    mut config: ResMut<FoundryConfig>,
    mut post: ResMut<PostProcess2d>,
    mut hud: ResMut<FoundryHudState>,
    mut cameras: Query<(&mut Camera3d, &mut GtaoSettings), With<MainCamera>>,
) {
    let mut dirty = false;
    if let Ok((mut camera, mut gtao)) = cameras.single_mut() {
        for (key, mode) in [
            (KeyCode::Digit1, CameraShading3d::Lit),
            (KeyCode::Digit2, CameraShading3d::Unlit),
            (KeyCode::Digit3, CameraShading3d::Wireframe),
            (KeyCode::Digit4, CameraShading3d::Normals),
            (KeyCode::Digit5, CameraShading3d::AmbientOcclusion),
        ] {
            if keys.just_pressed(key) {
                camera.shading = mode;
                dirty = true;
            }
        }
        if keys.just_pressed(KeyCode::KeyM) {
            config.msaa_x4 = !config.msaa_x4;
            camera.msaa = if config.msaa_x4 {
                MsaaSamples::X4
            } else {
                MsaaSamples::Off
            };
            dirty = true;
        }
        if keys.just_pressed(KeyCode::KeyG) {
            config.gtao_enabled = !config.gtao_enabled;
            gtao.intensity = if config.gtao_enabled { 1.0 } else { 0.0 };
            dirty = true;
        }
    }
    if keys.just_pressed(KeyCode::KeyT) {
        config.edge_scan_enabled = !config.edge_scan_enabled;
        dirty = true;
    }
    if keys.just_pressed(KeyCode::KeyB) {
        config.bloom_enabled = !config.bloom_enabled;
        post.bloom = config.bloom_enabled.then_some(Bloom2d {
            threshold: 1.05,
            intensity: 0.42,
            radius: 8.0,
        });
        dirty = true;
    }
    if keys.just_pressed(KeyCode::KeyL) {
        config.lights_animated = !config.lights_animated;
        dirty = true;
    }

    if dirty {
        hud.stats = format!(
            "128 Clustered Lights ({}) | MSAA: {} | GTAO: {} | Bloom: {}",
            if config.lights_animated {
                "LIVE"
            } else {
                "PAUSED"
            },
            if config.msaa_x4 { "4x" } else { "Off" },
            if config.gtao_enabled { "ON" } else { "OFF" },
            if config.bloom_enabled { "ON" } else { "OFF" },
        );
        hud.toggles = format!(
            "EdgeScan: {} | Forcefield: {} | Scanner: {} | RTT Monitor: {}",
            if config.edge_scan_enabled {
                "ON"
            } else {
                "OFF"
            },
            if config.forcefield_enabled {
                "ON"
            } else {
                "OFF"
            },
            if config.scanner_enabled { "ON" } else { "OFF" },
            if config.custom_pipeline {
                "L4 MODE"
            } else {
                "LIVE"
            },
        );
    }
}
