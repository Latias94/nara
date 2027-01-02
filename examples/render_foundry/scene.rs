//! Builds the "Neon Foundry" production 3D scene and drives animation + interactive toggles.

#[cfg(not(target_arch = "wasm32"))]
use crate::prewarm::PsoCounts;

use std::{error::Error, f32::consts::TAU, sync::Arc};

use nara::{prelude::*, render_wgpu::RenderPassRegistry, render3d::Gpu3dPass};

use crate::{
    custom_pipeline::{TOON_PIPELINE, ToonCustomPipeline, install_stock_features},
    exhibits::{REACTOR_CENTER, ReactorCore, spawn_lod_beacons, spawn_material_exhibits},
    extensions::{FoundryConfig, TacticalEdgePostProcess},
    gallery::{self, Gallery},
    materials::FoundryMaterials,
    prewarm::FoundryPrewarm,
};

pub const CLUSTER_POINT_LIGHT_COUNT: usize = 122;
pub const RTT_WIDTH: u32 = 1280;
pub const RTT_HEIGHT: u32 = 720;
const DISPLAY_LAYER: RenderLayers = RenderLayers::layer(1);

#[derive(Component)]
pub struct MainCamera;

const BLOOM_INTENSITY: f32 = 0.23;

#[derive(Component)]
pub struct SecurityCamera;

#[derive(Component)]
struct SafetyGlass;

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
    pub exhibit: String,
    pub materials: String,
    pub feed: String,
    punctual_lights: usize,
    area_lights: usize,
}

impl UiBindable for FoundryHudState {
    const FIELDS: &'static [&'static str] =
        &["mode", "stats", "toggles", "exhibit", "materials", "feed"];

    fn ui_field(&self, field: &str) -> Option<UiValue> {
        let value = match field {
            "mode" => self.mode.as_str(),
            "stats" => self.stats.as_str(),
            "toggles" => self.toggles.as_str(),
            "exhibit" => self.exhibit.as_str(),
            "materials" => self.materials.as_str(),
            "feed" => self.feed.as_str(),
            _ => return None,
        };
        Some(UiValue::Str(value.into()))
    }

    fn set_ui_field(&mut self, _field: &str, _value: &UiValue) -> bool {
        false
    }
}

#[cfg_attr(
    target_arch = "wasm32",
    expect(dead_code, reason = "native probes inspect these scene handles")
)]
pub struct FoundryHandles {
    pub rtt_packet: RenderImagePacket,
    pub prewarm: Option<FoundryPrewarm>,
    pub gallery: Option<Gallery>,
}

impl FoundryHudState {
    fn update_modes(&mut self, shadows: ShadowFilterMode, transparency: TransparencyMode) {
        let filter = match shadows {
            ShadowFilterMode::Pcf => "PCF",
            ShadowFilterMode::Pcss { .. } => "PCSS",
        };
        let glass = match transparency {
            TransparencyMode::Sorted => "Sorted",
            TransparencyMode::WeightedBlendedOit => "Weighted OIT",
        };
        self.mode = format!("PRODUCTION PBR  /  [P] Shadows {filter}  /  [O] Glass {glass}");
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub fn report_prewarm(&mut self, counts: PsoCounts) {
        self.stats = format!(
            "PSO compiled {}  |  Cache hits {}",
            counts.compiled, counts.cache_hits
        );
    }

    fn update_stats(&mut self, config: &FoundryConfig) {
        self.stats = if config.custom_pipeline {
            "Custom RenderViewPass  |  Depth + normal ink".to_owned()
        } else {
            format!(
                "{} Punctual + {} Area | Orbits: {} | MSAA: {} | GTAO: {} | Bloom: {}",
                self.punctual_lights,
                self.area_lights,
                if config.lights_animated {
                    "LIVE"
                } else {
                    "PAUSED"
                },
                if config.msaa_x4 { "4x" } else { "Off" },
                if config.gtao_enabled { "ON" } else { "OFF" },
                if config.bloom_enabled { "ON" } else { "OFF" },
            )
        };
    }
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
    for row in faces[2]
        .as_chunks_mut::<SIDE>()
        .0
        .iter_mut()
        .skip(10)
        .take(12)
    {
        row[4..28].fill(if warm {
            [3.2, 1.8, 0.7]
        } else {
            [0.9, 2.3, 3.6]
        });
    }
    // +X / -X accent panels
    for row in faces[0]
        .as_chunks_mut::<SIDE>()
        .0
        .iter_mut()
        .skip(8)
        .take(16)
    {
        row[8..24].fill([2.8, 1.35, 0.45]);
    }
    for row in faces[1]
        .as_chunks_mut::<SIDE>()
        .0
        .iter_mut()
        .skip(8)
        .take(16)
    {
        row[8..24].fill([0.38, 1.75, 2.95]);
    }
    // -Y dark industrial floor bounce
    faces[3].fill([0.04, 0.05, 0.065]);
    Ok(EnvironmentMap::try_cubemap(SIDE as u32, faces)?)
}

fn security_camera_transform(t: f32) -> Transform {
    let sway = (t * 0.56).sin();
    Transform::from_translation(Vec3::new(6.20 + sway * 0.11, 3.22 + sway * 0.05, 6.18))
        .looking_at(Vec3::new(1.70, 1.37, -0.44), Vec3::Y)
}

/// Builds Neon Foundry with the stock extensions or the custom Toon pipeline and mounts Fret UI.
pub fn setup_foundry(
    app: &mut App,
    main_target: RenderTarget,
    custom_pipeline: bool,
    interactive: bool,
) -> Result<FoundryHandles, Box<dyn Error>> {
    let rtt_packet = RenderImagePacket::new(
        RenderImage2d::allocate_handle()?,
        Extent2d::new(RTT_WIDTH, RTT_HEIGHT).expect("non-empty RTT extent"),
    )?;

    let config = FoundryConfig::new(custom_pipeline);
    if !custom_pipeline {
        use nara::render_wgpu::{RenderBudgetPreset, RenderConfigCustomizer};
        // The depth-writing rings require three 4x HDR reflection MRTs alongside
        // MSAA color. UHD plus the security feed leases 1.93 GiB of physical slots.
        // Reserve another 256 MiB for newly allocated SSR and bloom history pairs.
        app.insert_resource(RenderConfigCustomizer(Arc::new(|_, config| {
            if config.memory.preset == RenderBudgetPreset::Desktop {
                config.total_target_bytes = 4 << 30;
                config.memory.idle_texture_budget_bytes = 2 << 30;
                config.memory.max_active_texture_bytes = Some((2 << 30) + (256 << 20));
            }
        })))?;
    }
    let time = config.time_seconds;
    let (materials, mut prewarm) = (!custom_pipeline)
        .then(FoundryMaterials::new)
        .transpose()?
        .unzip();
    app.insert_resource(config)?
        .init_resource::<TransparencyMode>()?;

    // Wire L2 / L3 / L4 render pipeline extensions on `NonSend<RenderPassRegistry>`.
    {
        let world = app.world_mut()?;
        if !custom_pipeline {
            world
                .resource_mut::<RenderImageTargets>()
                .insert(rtt_packet);
        }
        let mut registry = world.non_send_mut::<RenderPassRegistry>();
        #[cfg(not(target_arch = "wasm32"))]
        pbr_policy::configure(&mut registry)?;
        if custom_pipeline {
            registry.register_view_pass(TOON_PIPELINE, ToonCustomPipeline::default())?;
        } else {
            let pass3d = registry
                .view_pass_mut::<Gpu3dPass>(nara::render_core::ViewPipelineId::RENDER_3D)
                .ok_or("missing stock 3D view pass")?;
            install_stock_features(pass3d);
            if interactive && let Some(inventory) = prewarm.take() {
                inventory.queue_for_window(pass3d);
            }
        }

        // L2 custom depth+normal edge pass (runs before tone mapping on the main target only).
        registry.register_post_process(
            TacticalEdgePostProcess::PASS_ID,
            PostProcessStage::BeforeToneMapping,
            TacticalEdgePostProcess::new(main_target, custom_pipeline),
        )?;
    }

    // Build shared procedural geometry.
    let floor_mesh = geometry::plane(Vec2::new(34.0, 32.0))?;
    let wall_mesh = geometry::cuboid(Vec3::new(34.0, 11.0, 0.6))?;
    let pillar_mesh = geometry::cuboid(Vec3::new(0.85, 7.6, 0.85))?;
    let trim_mesh = geometry::cuboid(Vec3::new(0.14, 6.2, 0.92))?;
    let beam_mesh = geometry::cuboid(Vec3::new(18.0, 0.48, 0.65))?;
    let pedestal_mesh = geometry::cylinder(1.65, 0.50, 12)?;
    let reactor_torus = geometry::torus(1.35, 0.065, 64, 16)?;
    let gallery_sphere = geometry::sphere(0.46, 36, 24)?;
    let gallery_base = geometry::cylinder(0.56, 0.35, 24)?;
    let screen_quad = geometry::quad(Vec2::new(3.84, 2.16))?;
    let screen_bezel = geometry::cuboid(Vec3::new(4.08, 2.38, 0.22))?;
    let drone_mesh = geometry::icosphere(0.16, 2)?;
    let translucent_shield = geometry::cylinder(1.58, 0.32, 48)?;

    let floor_mat = if custom_pipeline {
        StandardMaterial::matte(Color::rgb(0.060, 0.082, 0.112), 0.57).metallic(0.40)
    } else {
        StandardMaterial::matte(Color::rgb(0.021, 0.028, 0.036), 0.82)
    };
    let wall_mat = StandardMaterial::from_color(Color::rgb(0.035, 0.046, 0.071))
        .metallic(0.32)
        .roughness(0.71);
    let pillar_mat = StandardMaterial::from_color(Color::rgb(0.11, 0.15, 0.205))
        .metallic(0.56)
        .roughness(0.34);
    let cyan_trim_mat = StandardMaterial::from_color(Color::rgb(0.15, 0.85, 1.0))
        .metallic(0.1)
        .roughness(0.2)
        .emissive(Vec3::new(0.058, 0.62, 1.02));
    let amber_trim_mat = StandardMaterial::from_color(Color::rgb(1.0, 0.65, 0.18))
        .metallic(0.1)
        .roughness(0.2)
        .emissive(Vec3::new(1.16, 0.49, 0.082));
    let pedestal_mat = StandardMaterial::from_color(Color::rgb(0.16, 0.20, 0.26))
        .metallic(0.80)
        .roughness(0.22);
    let bezel_mat = StandardMaterial::from_color(Color::rgb(0.12, 0.14, 0.18))
        .metallic(0.85)
        .roughness(0.24);
    let drone_mat = StandardMaterial::from_color(Color::rgb(0.7, 0.95, 1.0))
        .metallic(0.2)
        .roughness(0.15)
        .emissive(Vec3::new(0.7, 2.5, 3.5));
    let shield_mat = StandardMaterial::matte(Color::rgba(0.14, 0.72, 1.0, 0.16), 0.12)
        .emissive(Vec3::new(0.05, 0.35, 0.55))
        .alpha_mode(AlphaMode::Blend(nara::asset::BlendMode::Premultiplied))
        .double_sided(true);

    let mut gallery_materials = [
        StandardMaterial::from_asset(Arc::new(Material3dAsset::new(Material3dDescriptor {
            base_color: Color::rgb(0.84, 0.12, 0.14),
            metallic: 0.15,
            roughness: 0.36,
            clearcoat_factor: 1.0,
            clearcoat_roughness: 0.06,
            ..Default::default()
        })?)),
        StandardMaterial::from_asset(Arc::new(Material3dAsset::new(Material3dDescriptor {
            base_color: Color::rgb(0.16, 0.22, 0.44),
            metallic: 0.0,
            roughness: 0.72,
            sheen_color: nara::core::LinearRgb::new(0.75, 0.88, 1.0),
            sheen_roughness: 0.35,
            ..Default::default()
        })?)),
        StandardMaterial::metal(Color::rgb(0.92, 0.94, 0.98), 0.08),
        StandardMaterial::from_color(Color::rgb(0.88, 0.52, 0.26))
            .metallic(0.95)
            .roughness(0.24),
    ];
    if !custom_pipeline {
        gallery_materials[2] = gallery::jade()?;
        gallery_materials[3] = gallery::brushed_copper()?;
    }

    let cool_env = make_environment_cubemap(false)?;
    let warm_env = make_environment_cubemap(true)?;

    let world = app.world_mut()?;

    // Main camera (framed architectural perspective).
    let main_cam_transform = Transform::from_translation(Vec3::new(0.0, 4.27, 11.35))
        .looking_at(Vec3::new(0.04, 2.11, -0.38), Vec3::Y);
    let mut main_cam = world.spawn((
        Name::new("FoundryMainCamera"),
        MainCamera,
        BloomSettings {
            enabled: true,
            soft_knee: 0.0,
            mode: BloomMode::MipChain,
            threshold: 1.05,
            intensity: BLOOM_INTENSITY,
            radius: 8.0,
        },
        FxaaSettings::default(),
        VignetteSettings {
            enabled: true,
            intensity: 0.28,
            smoothness: 0.62,
            roundness: 0.35,
        },
        Camera {
            target: main_target,
            render_layers: RenderLayers::DEFAULT.union(DISPLAY_LAYER),
            projection: CameraProjection::Perspective {
                fov_y: 43.0_f32.to_radians(),
                near: 0.1,
                far: None,
            },
            pipeline: CameraPipeline::Pbr3d(Pbr3dCameraConfig {
                msaa: MsaaSamples::X4,
                ..Default::default()
            }),
            ..Camera::pbr_3d()
        },
        main_cam_transform,
        MotionVectors3d { enabled: true },
        TemporalUpscaler::default(),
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
            enabled: true,
            radius: 0.85,
            intensity: 1.0,
            ..Default::default()
        },
        Fog3d {
            mode: FogMode3d::Exponential { density: 0.012 },
            color: Color::rgb(0.03, 0.055, 0.095),
            base_height: 0.5,
            height_falloff: 0.35,
            sun_scattering: Color::rgb(0.16, 0.11, 0.06),
        },
    ));
    if interactive {
        main_cam.insert(FlyCamera3d::default().with_speed(7.5));
    }
    if custom_pipeline {
        main_cam.insert(TOON_PIPELINE);
    }
    let main_camera = main_cam.id();

    // Secondary Security Camera targeting the same-frame RTT image.
    if !custom_pipeline {
        world.spawn((
            Name::new("SecurityRttCamera"),
            SecurityCamera,
            Camera {
                target: RenderTarget::Image(rtt_packet.image()),
                projection: CameraProjection::Perspective {
                    fov_y: 61.0_f32.to_radians(),
                    near: 0.1,
                    far: None,
                },

                ..Camera::pbr_3d()
            },
            CameraShadows3d::Reduced {
                max_cascade_resolution: 512,
                local_shadows: true,
            },
            security_camera_transform(time),
            cool_env.clone(),
        ));
    }

    // Architecture: floor, back bulkhead, overhead beams, 6 industrial ribs with glowing strips.
    world.spawn((
        Name::new("FoundryFloor"),
        Mesh3d::from_mesh(floor_mesh),
        floor_mat,
        Transform::from_xyz(0.0, if custom_pipeline { 0.0 } else { -0.045 }, 0.0),
    ));
    world.spawn((
        Name::new("BackBulkhead"),
        Mesh3d::from_mesh(wall_mesh),
        wall_mat.clone(),
        Transform::from_translation(Vec3::new(0.0, 4.5, -7.2)),
    ));
    let side_wall = geometry::cuboid(Vec3::new(0.45, 8.6, 16.0))?;
    for x in [-7.90, 7.90] {
        world.spawn((
            Name::new("SideBulkhead"),
            Mesh3d::from_mesh(side_wall.clone()),
            wall_mat.clone(),
            Transform::from_translation(Vec3::new(x, 4.30, 0.65)),
        ));
    }
    for z in [-4.5_f32, 0.0, 4.5] {
        world.spawn((
            Name::new("OverheadBeam"),
            Mesh3d::from_mesh(Arc::clone(&beam_mesh)),
            pillar_mat.clone(),
            Transform::from_translation(Vec3::new(0.0, 7.3, z)),
        ));
        for (side_idx, x) in [-7.2_f32, 7.2].into_iter().enumerate() {
            world.spawn((
                Name::new("FoundryPillar"),
                Mesh3d::from_mesh(Arc::clone(&pillar_mesh)),
                pillar_mat.clone(),
                Transform::from_translation(Vec3::new(x, 3.8, z)),
            ));
            let trim_x = x + if side_idx == 0 { 0.45 } else { -0.45 };
            world.spawn((
                Name::new("PillarTrim"),
                Mesh3d::from_mesh(Arc::clone(&trim_mesh)),
                if side_idx == 0 {
                    cyan_trim_mat.clone()
                } else {
                    amber_trim_mat.clone()
                },
                Transform::from_translation(Vec3::new(trim_x, 3.6, z)),
            ));
        }
    }

    // Recessed bulkhead panels and low runway lights frame the exhibits.
    let bulkhead_panel = geometry::cuboid(Vec3::new(2.78, 5.35, 0.30))?;
    let bulkhead_rib = geometry::cuboid(Vec3::new(0.17, 5.7, 0.65))?;
    let bulkhead_light = geometry::cuboid(Vec3::new(0.065, 2.72, 0.08))?;
    for (index, x) in [-6.0, -3.0, 0.0, 3.0, 6.0].into_iter().enumerate() {
        for (name, mesh, material, position) in [
            (
                "BulkheadPanel",
                &bulkhead_panel,
                &bezel_mat,
                Vec3::new(x, 2.85, -6.76),
            ),
            (
                "BulkheadRib",
                &bulkhead_rib,
                &pillar_mat,
                Vec3::new(x + 1.48, 2.85, -6.54),
            ),
            (
                "BulkheadLight",
                &bulkhead_light,
                if index < 2 {
                    &cyan_trim_mat
                } else {
                    &amber_trim_mat
                },
                Vec3::new(x + 1.48, 3.73, -6.17),
            ),
        ] {
            world.spawn((
                Name::new(name),
                Mesh3d::from_mesh(mesh.clone()),
                material.clone(),
                Transform::from_translation(position),
            ));
        }
    }
    let lane_mesh = geometry::cuboid(Vec3::new(0.045, 0.024, 1.57))?;
    let lane_mat = StandardMaterial::from_color(Color::rgb(0.15, 0.42, 0.49))
        .metallic(0.35)
        .roughness(0.43)
        .emissive(Vec3::new(0.05, 0.32, 0.45));
    for x in [-2.33, 2.33] {
        for z in [-3.5, -1.55, 0.40, 2.35, 4.30] {
            world.spawn((
                Name::new("RunwayLight"),
                Mesh3d::from_mesh(lane_mesh.clone()),
                lane_mat.clone(),
                Transform::from_translation(Vec3::new(x, 0.012, z)),
            ));
        }
    }

    // Reactor station and the production-only material exhibits.
    world.spawn((
        Name::new("ReactorPedestal"),
        Mesh3d::from_mesh(pedestal_mesh),
        pedestal_mat.clone(),
        Transform::from_translation(Vec3::new(0.0, 0.25, 0.0)),
    ));
    world.spawn((
        Name::new("ReactorSupport"),
        Mesh3d::from_mesh(geometry::cylinder(0.71, 0.62, 10)?),
        pedestal_mat,
        Transform::from_translation(Vec3::new(0.0, 0.80, 0.0)),
    ));
    world.spawn((
        Name::new("ReactorCradle"),
        ReactorCradle,
        Mesh3d::from_mesh(reactor_torus),
        amber_trim_mat.clone(),
        Transform {
            translation: REACTOR_CENTER,
            rotation: Quat::from_rotation_x(0.75),
            scale: Vec3::ONE,
        },
    ));
    if let Some(materials) = materials {
        spawn_material_exhibits(world, materials, &bezel_mat)?;
        spawn_lod_beacons(world, &pillar_mat)?;
        if interactive {
            spawn_safety_glass(world)?;
        }
        world.spawn((
            Name::new("TranslucentContainmentField"),
            Mesh3d::from_mesh(translucent_shield),
            shield_mat,
            Transform::from_translation(Vec3::new(0.0, 0.62, 0.0)),
        ));
    } else {
        world.spawn((
            Name::new("ToonReactorCore"),
            Mesh3d::from_mesh(geometry::sphere(1.13, 48, 32)?),
            StandardMaterial::from_color(Color::rgb(0.10, 0.37, 0.56))
                .metallic(0.78)
                .roughness(0.18)
                .emissive(Vec3::new(0.045, 0.19, 0.29)),
            Transform::from_translation(REACTOR_CENTER),
        ));
    }

    let gallery = if custom_pipeline {
        None
    } else {
        Some(gallery::spawn(
            world,
            main_camera,
            DISPLAY_LAYER,
            &bezel_mat,
        )?)
    };

    // The older Clearcoat and Sheen specimens flank the native Tier-2 pieces.
    let gallery_positions = [
        Vec3::new(-3.54, 0.78, 1.83),
        Vec3::new(-2.26, 0.79, 2.72),
        Vec3::new(2.58, 0.80, 3.12),
        Vec3::new(3.72, 0.79, 2.61),
    ];
    for (pos, material) in gallery_positions.into_iter().zip(gallery_materials) {
        world.spawn((
            Name::new("GalleryPedestal"),
            Mesh3d::from_mesh(Arc::clone(&gallery_base)),
            pillar_mat.clone(),
            Transform::from_translation(Vec3::new(pos.x, 0.175, pos.z)),
        ));
        world.spawn((
            Name::new("GallerySphere"),
            Mesh3d::from_mesh(Arc::clone(&gallery_sphere)),
            material,
            Transform::from_translation(pos),
        ));
    }

    // Live Same-Frame RTT Security Monitor mounted on the right side of the bay.
    let monitor_pos = Vec3::new(4.63, 3.75, -2.40);
    let monitor_rot = Quat::from_rotation_y(-0.34);
    world.spawn((
        Name::new("SecurityMonitorBezel"),
        Mesh3d::from_mesh(screen_bezel),
        bezel_mat.clone(),
        DISPLAY_LAYER,
        Transform {
            translation: monitor_pos + monitor_rot * Vec3::new(0.0, 0.0, -0.15),
            rotation: monitor_rot,
            scale: Vec3::ONE,
        },
    ));
    let monitor_material = StandardMaterial::unlit(if custom_pipeline {
        Color::rgb(0.022, 0.044, 0.072)
    } else {
        Color::WHITE
    });
    let monitor_material = if custom_pipeline {
        monitor_material
    } else {
        monitor_material.base_color_texture(TextureRef::render_target(rtt_packet.image()))
    };
    world.spawn((
        Name::new("SecurityMonitorDisplay"),
        Mesh3d::from_mesh(screen_quad),
        monitor_material,
        DISPLAY_LAYER,
        Transform::from_translation(monitor_pos).with_rotation(monitor_rot),
    ));
    let status_lamp = geometry::cuboid(Vec3::new(0.075, 0.026, 0.030))?;
    for x in [1.43, 1.58, 1.73] {
        world.spawn((
            Name::new("SecurityMonitorStatusLamp"),
            Mesh3d::from_mesh(status_lamp.clone()),
            cyan_trim_mat.clone(),
            DISPLAY_LAYER,
            Transform::from_translation(monitor_pos + monitor_rot * Vec3::new(x, -1.135, 0.0))
                .with_rotation(monitor_rot),
        ));
    }

    // Two localized ReflectionProbe3d boxes (cool reactor bay vs warm forge side).
    world.spawn((
        Name::new("CoolReactorProbe"),
        ReflectionProbe3d::new(cool_env, Vec3::new(5.0, 4.0, 5.0))
            .with_edge_blend(0.35)
            .with_priority(2),
        Transform::from_translation(Vec3::new(-2.0, 2.5, 1.0)),
    ));
    world.spawn((
        Name::new("WarmForgeProbe"),
        ReflectionProbe3d::new(warm_env, Vec3::new(5.5, 4.0, 5.5))
            .with_edge_blend(0.35)
            .with_priority(1),
        Transform::from_translation(Vec3::new(3.0, 2.5, 0.0)),
    ));

    // Base reactor lighting shared by the production and custom renderers.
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
            intensity: 1.9,
            shadows_enabled: true,
        },
        Transform::from_translation(Vec3::new(-6.0, 11.0, 8.0)).looking_at(Vec3::ZERO, Vec3::Y),
    ));

    let spot_specs = [
        (
            Vec3::new(-4.5, 6.4, 3.8),
            Vec3::new(0.0, 1.4, 0.0),
            Color::rgb(0.35, 0.85, 1.0),
            34.0,
        ),
        (
            Vec3::new(4.5, 6.4, 3.8),
            Vec3::new(0.0, 1.4, 0.0),
            Color::rgb(1.0, 0.62, 0.25),
            36.0,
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
            Transform::from_translation(pos).looking_at(aim, Vec3::Y),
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
        Transform::from_translation(Vec3::new(0.0, 3.4, 0.5)),
    ));
    world.spawn((
        Name::new("AmberForgePointLight"),
        PointLight {
            color: Color::rgb(1.0, 0.52, 0.16),
            intensity: 15.0,
            range: 11.0,
            shadows_enabled: true,
        },
        Transform::from_translation(Vec3::new(3.2, 2.2, 2.8)),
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
        let base_intensity = if tier == 0 { 1.40 } else { 1.15 };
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
            Transform::from_translation(Vec3::new(c * radius, height, s * radius)),
        ));
    }

    // Inlaid reactor markings leave the foreground stone open for reflections.
    let decal_specs = [
        (
            Vec3::new(0.0, 0.02, 0.0),
            Vec3::new(1.82, 1.82, 0.35),
            Color::rgba(0.18, 0.85, 1.0, 0.12),
            DecalCoverage3d::Ellipse { feather: 0.18 },
        ),
        (
            Vec3::new(-2.8, 0.02, 1.8),
            Vec3::new(0.74, 0.14, 0.25),
            Color::rgba(1.0, 0.62, 0.14, 0.22),
            DecalCoverage3d::Box { feather: 0.12 },
        ),
        (
            Vec3::new(2.8, 0.02, 1.8),
            Vec3::new(0.74, 0.14, 0.25),
            Color::rgba(1.0, 0.62, 0.14, 0.22),
            DecalCoverage3d::Box { feather: 0.12 },
        ),
        (
            Vec3::new(0.0, 0.02, 3.7),
            Vec3::new(1.25, 0.045, 0.25),
            Color::rgba(0.24, 0.92, 0.72, 0.24),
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
                ..Default::default()
            },
            Transform {
                translation: pos,
                rotation: Quat::from_rotation_x(-std::f32::consts::FRAC_PI_2),
                scale: Vec3::ONE,
            },
        ));
    }

    // 3D VFX: Soft-depth plasma spark emitters and orbiting Trail3d drones.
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
            Transform::from_translation(REACTOR_CENTER + offset - Vec3::Y * 0.72),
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
            Mesh3d::from_mesh(Arc::clone(&drone_mesh)),
            drone_mat.clone(),
            Trail3d::new(TrailSettings3d {
                emitting: true,
                lifetime: 0.55,
                min_distance: 0.04,
                width: LifetimeCurve::linear(0.16, 0.0),
                color: LifetimeCurve::linear(head_color, Color::rgba(0.1, 0.3, 0.6, 0.0)),
                texture: None,
                soft_depth: 0.25,
                max_points: 56,
            }),
            Transform::from_translation(Vec3::new(c * radius, height, s * radius)),
        ));
    }

    // The retained telemetry document follows a depth-tested WorldUi3d entity.
    // Rebuild with the nara_ui example `rebuild_fretb -- --write`.
    let bundle =
        nara::ui::FretBundle::from_fretb(include_bytes!("foundry.fretb"), &Default::default())?;
    let hud_doc = UiDocument::from_bundle(
        &bundle,
        if interactive {
            "FoundryHud"
        } else {
            "GalleryTitle"
        },
    )?;
    let world_doc = UiDocument::from_bundle(&bundle, "ReactorTelemetry")?;

    let (hud_id, world_ui_id) = {
        let mut ui = world.non_send_mut::<Ui>();
        let overlay = UiSurfaceMode::ScreenOverlay {
            target: main_target,
        };
        (ui.mount(hud_doc, overlay), ui.mount(world_doc, overlay))
    };
    let terminal_size = Vec2::new(3.46, 1.65);
    let terminal_mount = Transform::from_translation(Vec3::new(-4.20, 3.61, -0.67))
        .with_rotation(Quat::from_rotation_y(0.21));
    let (mut panel, mount) = WorldUiMount::from_ui_id(
        world_ui_id,
        terminal_size,
        Extent2d::new(320, 153).expect("non-empty telemetry UI resolution"),
    );
    panel.interactive = false;
    panel.render_layers = DISPLAY_LAYER;
    world.spawn((
        Name::new("ReactorTelemetryUi"),
        panel,
        mount,
        terminal_mount,
    ));
    world.spawn((
        Name::new("ReactorTelemetryHousing"),
        Mesh3d::from_mesh(geometry::cuboid(
            (terminal_size + Vec2::splat(0.11)).extend(0.20),
        )?),
        bezel_mat,
        DISPLAY_LAYER,
        Transform {
            translation: terminal_mount.translation - terminal_mount.rotation * Vec3::Z * 0.13,
            ..terminal_mount
        },
    ));

    let punctual_lights = world
        .query_filtered::<Entity, Or<(With<PointLight>, With<SpotLight>)>>()
        .iter(world)
        .count();
    let area_lights = world
        .query_filtered::<Entity, With<AreaLight3d>>()
        .iter(world)
        .count();
    let mut initial_hud = FoundryHudState {
        mode: if custom_pipeline {
            "NEON FOUNDRY  /  L4 CUSTOM TOON".to_owned()
        } else {
            "NEON FOUNDRY  /  PRODUCTION PBR".to_owned()
        },
        stats: String::new(),
        toggles: if custom_pipeline {
            "Rim light  /  AgX  /  WorldSpace3d UI".to_owned()
        } else {
            "Transmission  /  Brushed copper  /  Jade".to_owned()
        },
        exhibit: if custom_pipeline {
            "02   /   CUSTOM TOON".to_owned()
        } else {
            "01   /   EMERALD  ·  IOR 1.51".to_owned()
        },
        materials: if custom_pipeline {
            "RIM LIGHT & DEPTH INK".to_owned()
        } else {
            "BRUSHED COPPER  /  JADE".to_owned()
        },
        feed: if custom_pipeline {
            "CUSTOM GALLERY VIEW".to_owned()
        } else {
            "LIVE GALLERY FEED".to_owned()
        },
        punctual_lights,
        area_lights,
    };
    initial_hud.update_stats(world.resource::<FoundryConfig>());
    if interactive && !custom_pipeline {
        initial_hud.update_modes(
            *world.resource::<ShadowFilterMode>(),
            *world.resource::<TransparencyMode>(),
        );
    }

    app.insert_resource(initial_hud)?
        .bind_ui_resource::<FoundryHudState>(hud_id, "")?
        .bind_ui_resource::<FoundryHudState>(world_ui_id, "")?;
    install_systems(app)?;
    Ok(FoundryHandles {
        rtt_packet,
        prewarm,
        gallery,
    })
}

fn spawn_safety_glass(world: &mut World) -> Result<(), Box<dyn Error>> {
    // The two panes cross in front of the left gallery. Their front-to-back
    // order reverses within the overlap, which object sorting cannot express.
    let pane = geometry::quad(Vec2::new(2.45, 1.45))?;
    for (x, angle, tint) in [
        (-2.25, -0.48, Color::rgba(0.04, 0.78, 1.0, 0.46)),
        (-1.70, 0.48, Color::rgba(1.0, 0.32, 0.06, 0.46)),
    ] {
        world.spawn((
            Name::new("Gallery safety glass"),
            SafetyGlass,
            Visibility::Hidden,
            NotShadowCaster,
            Mesh3d::from_mesh(pane.clone()),
            StandardMaterial::unlit(tint)
                .alpha_mode(AlphaMode::Blend(nara::asset::BlendMode::Straight))
                .double_sided(true),
            Transform::from_xyz(x, 1.10, 4.05).with_rotation(Quat::from_rotation_y(angle)),
        ));
    }
    Ok(())
}

type CradleQuery<'w, 's> = Query<
    'w,
    's,
    &'static mut Transform,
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
        &'static mut Transform,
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
    (&'static EnergyDrone, &'static mut Transform),
    (
        Without<ReactorCradle>,
        Without<OrbitLight>,
        Without<SecurityCamera>,
    ),
>;
type SecurityCamQuery<'w, 's> = Query<
    'w,
    's,
    &'static mut Transform,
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
    mut cradle_q: CradleQuery<'_, '_>,
    mut lights_q: OrbitLightQuery<'_, '_>,
    mut drones_q: DroneQuery<'_, '_>,
    mut sec_cam_q: SecurityCamQuery<'_, '_>,
) {
    let dt = time.delta_seconds().clamp(0.0, 0.05);
    config.time_seconds += dt;
    let t = config.time_seconds;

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
        *cam_tr = security_camera_transform(t);
    }
}

fn animate_exhibits(
    config: Res<FoundryConfig>,
    mut reactor: Query<&mut Transform, With<ReactorCore>>,
) {
    let time = config.time_seconds;
    if let Ok(mut core) = reactor.single_mut() {
        core.rotation = Quat::from_rotation_y(time * 2.8);
    }
}

fn handle_toggles(
    keys: Res<ButtonInput<KeyCode>>,
    mut config: ResMut<FoundryConfig>,
    mut hud: ResMut<FoundryHudState>,
    mut cameras: Query<(&mut Camera, &mut GtaoSettings, &mut BloomSettings), With<MainCamera>>,
    mut shadows: ResMut<ShadowFilterMode>,
    mut transparency: ResMut<TransparencyMode>,
    mut glass: Query<&mut Visibility, With<SafetyGlass>>,
) {
    let mut dirty = false;
    if !config.custom_pipeline {
        if keys.just_pressed(KeyCode::KeyP) {
            *shadows = match *shadows {
                ShadowFilterMode::Pcf => ShadowFilterMode::Pcss {
                    light_angular_radius: 0.035,
                    pcss_penumbra_scale: 1.5,
                },
                ShadowFilterMode::Pcss { .. } => ShadowFilterMode::Pcf,
            };
            dirty = true;
        }
        if keys.just_pressed(KeyCode::KeyO) {
            // Deploy once, then compare both modes on exactly the same geometry.
            for mut visibility in &mut glass {
                *visibility = Visibility::Inherited;
            }
            *transparency = match *transparency {
                TransparencyMode::Sorted => TransparencyMode::WeightedBlendedOit,
                TransparencyMode::WeightedBlendedOit => TransparencyMode::Sorted,
            };
            dirty = true;
        }
        if dirty {
            hud.update_modes(*shadows, *transparency);
        }
    }
    if let Ok((mut camera, mut gtao, mut bloom)) = cameras.single_mut() {
        for (key, mode) in [
            (KeyCode::Digit1, CameraShading3d::Lit),
            (KeyCode::Digit2, CameraShading3d::Unlit),
            (KeyCode::Digit3, CameraShading3d::Wireframe),
            (KeyCode::Digit4, CameraShading3d::Normals),
            (KeyCode::Digit5, CameraShading3d::AmbientOcclusion),
        ] {
            if keys.just_pressed(key) {
                camera.pbr_mut().unwrap().shading = mode;
                dirty = true;
            }
        }
        if keys.just_pressed(KeyCode::KeyM) {
            config.msaa_x4 = !config.msaa_x4;
            camera.pbr_mut().unwrap().msaa = if config.msaa_x4 {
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
        if keys.just_pressed(KeyCode::KeyB) {
            config.bloom_enabled = !config.bloom_enabled;
            bloom.intensity = if config.bloom_enabled {
                BLOOM_INTENSITY
            } else {
                0.0
            };
            dirty = true;
        }
    }
    if keys.just_pressed(KeyCode::KeyT) {
        config.edge_scan_enabled = !config.edge_scan_enabled;
        dirty = true;
    }
    if keys.just_pressed(KeyCode::KeyL) {
        config.lights_animated = !config.lights_animated;
        dirty = true;
    }

    if dirty {
        hud.update_stats(&config);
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

fn install_systems(app: &mut App) -> Result<(), PluginError> {
    app.add_systems(
        Update,
        (animate_foundry, animate_exhibits, handle_toggles).chain(),
    )?;
    Ok(())
}

#[cfg(test)]
#[test]
fn render_foundry_schedules_have_no_ambiguities() {
    let mut app = App::new();
    install_systems(&mut app).unwrap();
    for stage in [Update, FixedUpdate] {
        let report = app.inspect_schedule(stage).unwrap();
        assert_eq!(
            report.health,
            nara::app::ScheduleHealth::Clean,
            "{report:#?}"
        );
    }
}

#[cfg(not(target_arch = "wasm32"))]
#[path = "../common/pbr_policy.rs"]
mod pbr_policy;
