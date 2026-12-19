//! Builds the stylized "Sky Shrine" floating-island cel-shading showcase and drives
//! gentle animation + live interactive style/lighting toggles.

use std::{error::Error, f32::consts::TAU, sync::Arc};

use nara::{prelude::*, render_wgpu::RenderPassRegistry};

use crate::pipeline::{
    InkCreasePostProcess, SHADOW_MAP_SIZE, TimeOfDay, ToonMaterial, ToonSettings,
    ToonShrinePipeline, ToonStyle,
};

#[derive(Component)]
pub struct RunicMonolith {
    pub base_y: f32,
}

#[derive(Component)]
pub struct RunicHalo {
    pub base_y: f32,
    pub speed: f32,
    pub tilt: f32,
}

#[derive(Component)]
pub struct GuardianOrb {
    pub anchor: Vec3,
}

#[derive(Component)]
pub struct SpiritPetal {
    pub radius: f32,
    pub base_y: f32,
    pub base_angle: f32,
    pub speed: f32,
    pub phase: f32,
}

#[derive(Debug, Clone, Resource)]
pub struct ShrineHudState {
    pub style_line: String,
    pub time_line: String,
    pub pass_line: String,
    pub shrine_status: String,
    pub shrine_preset: String,
    pub shrine_outline: String,
}

impl UiBindable for ShrineHudState {
    const FIELDS: &'static [&'static str] = &[
        "style_line",
        "time_line",
        "pass_line",
        "shrine_status",
        "shrine_preset",
        "shrine_outline",
    ];

    fn ui_field(&self, field: &str) -> Option<UiValue> {
        let value = match field {
            "style_line" => self.style_line.as_str(),
            "time_line" => self.time_line.as_str(),
            "pass_line" => self.pass_line.as_str(),
            "shrine_status" => self.shrine_status.as_str(),
            "shrine_preset" => self.shrine_preset.as_str(),
            "shrine_outline" => self.shrine_outline.as_str(),
            _ => return None,
        };
        Some(UiValue::Str(value.into()))
    }

    fn set_ui_field(&mut self, _field: &str, _value: &UiValue) -> bool {
        false
    }
}

fn sync_hud(settings: &ToonSettings, hud: &mut ShrineHudState) {
    hud.style_line = format!("STYLE: {}", settings.style.label());
    hud.time_line = format!("TIME: {}", settings.time_of_day.label());
    hud.pass_line = format!(
        "Shadows ({SHADOW_MAP_SIZE}px): {} | Hull+Crease Ink: {} | Bloom+AgX: {} | FXAA: ON",
        if settings.shadows_enabled {
            "ON"
        } else {
            "OFF"
        },
        if settings.outlines_enabled {
            "ON"
        } else {
            "OFF"
        },
        if settings.bloom_enabled { "ON" } else { "OFF" },
    );
    hud.shrine_status = format!("SHADING: {}", settings.style.label().to_uppercase());
    hud.shrine_preset = format!("SKY: {}", settings.time_of_day.label().to_uppercase());
    hud.shrine_outline = format!(
        "OUTLINES: {} / SHADOWS: {}",
        if settings.outlines_enabled {
            "ON"
        } else {
            "OFF"
        },
        if settings.shadows_enabled {
            "ON"
        } else {
            "OFF"
        },
    );
}

const BLOOM_INTENSITY: f32 = 0.34;

/// Replaces stock `Gpu3dPass` with `ToonShrinePipeline`, enables ink creases and FXAA,
/// and spawns the floating Sky Shrine island, Torii gate, Sakura tree, Guardian Automaton, and UI.
pub fn setup_shrine(
    app: &mut App,
    main_target: RenderTarget,
    style: ToonStyle,
    time_of_day: TimeOfDay,
    interactive: bool,
) -> Result<(), Box<dyn Error>> {
    let settings = ToonSettings::new(style, time_of_day);
    let mut hud_state = ShrineHudState {
        style_line: String::new(),
        time_line: String::new(),
        pass_line: String::new(),
        shrine_status: String::new(),
        shrine_preset: String::new(),
        shrine_outline: String::new(),
    };
    sync_hud(&settings, &mut hud_state);

    app.insert_resource(settings)?;

    // Swap out stock 3D renderer for our multi-pass L4 `ToonShrinePipeline` and attach L2 Ink + FXAA.
    {
        let world = app.world_mut()?;
        let mut registry = world.non_send_mut::<RenderPassRegistry>();
        registry.remove_view_pass(nara::render_core::ViewPipelineId::RENDER_3D);
        registry.register_view_pass(
            nara::render_core::ViewPipelineId::RENDER_3D,
            ToonShrinePipeline::default(),
        )?;
        registry.register_post_process(
            InkCreasePostProcess::PASS_ID,
            PostProcessStage::BeforeToneMapping,
            InkCreasePostProcess::new(main_target),
        )?;
    }

    // Shared procedural geometry.
    let island_grass = geometry::cylinder(8.2, 0.72, 48)?;
    let island_cliff_upper = geometry::cylinder(7.4, 2.2, 16)?;
    let island_cliff_lower = geometry::cylinder(4.6, 2.6, 12)?;
    let island_tip = geometry::cylinder(2.1, 2.2, 8)?;
    let plaza_disc = geometry::cylinder(5.2, 0.18, 36)?;
    let step_mesh = geometry::cuboid(Vec3::new(3.8, 0.22, 0.95))?;

    let islet_grass = geometry::cylinder(2.6, 0.45, 24)?;
    let islet_rock = geometry::cylinder(2.0, 1.8, 10)?;

    let pillar_mesh = geometry::cylinder(0.28, 4.8, 24)?;
    let plinth_mesh = geometry::cylinder(0.42, 0.48, 20)?;
    let nuki_mesh = geometry::cuboid(Vec3::new(5.6, 0.34, 0.34))?;
    let kasagi_mid = geometry::cuboid(Vec3::new(5.2, 0.38, 0.56))?;
    let kasagi_cap = geometry::cuboid(Vec3::new(5.3, 0.16, 0.64))?;
    let kasagi_wing = geometry::cuboid(Vec3::new(1.55, 0.34, 0.54))?;
    let plaque_mesh = geometry::cuboid(Vec3::new(0.68, 0.92, 0.18))?;

    let lantern_post = geometry::cylinder(0.18, 1.35, 12)?;
    let lantern_base = geometry::cuboid(Vec3::new(0.72, 0.22, 0.72))?;
    let lantern_core = geometry::cuboid(Vec3::new(0.42, 0.52, 0.42))?;
    let lantern_roof = geometry::cuboid(Vec3::new(0.86, 0.20, 0.86))?;
    let lantern_cap = geometry::sphere(0.14, 16, 12)?;
    let hanging_lantern = geometry::cylinder(0.20, 0.44, 18)?;

    let trunk_mesh = geometry::cylinder(0.32, 3.2, 14)?;
    let branch_mesh = geometry::cylinder(0.16, 2.2, 10)?;
    let blossom_sphere = geometry::sphere(1.0, 28, 20)?;

    let monolith_mesh = geometry::cuboid(Vec3::new(0.75, 2.35, 0.75))?;
    let halo_torus = geometry::torus(1.45, 0.08, 40, 14)?;
    let small_halo = geometry::torus(0.95, 0.06, 36, 12)?;
    let petal_mesh = geometry::cuboid(Vec3::new(0.18, 0.03, 0.11))?;

    // Guardian automaton primitives.
    let g_torso = geometry::cylinder(0.54, 1.15, 24)?;
    let g_head = geometry::sphere(0.48, 32, 24)?;
    let g_visor = geometry::cuboid(Vec3::new(0.66, 0.22, 0.32))?;
    let g_eye = geometry::sphere(0.065, 14, 10)?;
    let g_ear = geometry::cuboid(Vec3::new(0.10, 0.44, 0.14))?;
    let g_scarf = geometry::torus(0.44, 0.12, 28, 14)?;
    let g_pauldron = geometry::sphere(0.28, 20, 14)?;
    let g_limb = geometry::cylinder(0.14, 0.72, 16)?;
    let g_boot = geometry::cuboid(Vec3::new(0.30, 0.24, 0.46))?;
    let g_staff = geometry::cylinder(0.055, 2.55, 12)?;
    let g_orb = geometry::icosphere(0.24, 2)?;
    let g_core = geometry::cuboid(Vec3::new(0.22, 0.22, 0.14))?;

    let stele_mesh = geometry::cuboid(Vec3::new(2.95, 1.85, 0.22))?;

    // Vibrant stylized anime palette (with explicit hue-shifted shadow colors!).
    let grass_mat = ToonMaterial::matte(Color::rgb(0.34, 0.76, 0.36))
        .with_shadow(Color::rgb(0.14, 0.40, 0.38))
        .with_outline(2.2);
    let cliff_mat = ToonMaterial::matte(Color::rgb(0.72, 0.50, 0.38))
        .with_shadow(Color::rgb(0.36, 0.24, 0.34))
        .with_outline(2.4);
    let stone_mat = ToonMaterial::matte(Color::rgb(0.84, 0.80, 0.74))
        .with_shadow(Color::rgb(0.44, 0.46, 0.62))
        .with_outline(2.0);
    let slate_mat = ToonMaterial::matte(Color::rgb(0.24, 0.26, 0.34))
        .with_shadow(Color::rgb(0.11, 0.12, 0.22))
        .with_outline(2.2);
    let vermilion_mat = ToonMaterial::ceramic(Color::rgb(0.92, 0.22, 0.18))
        .with_shadow(Color::rgb(0.46, 0.10, 0.24))
        .with_outline(2.5);
    let gold_mat = ToonMaterial::ceramic(Color::rgb(0.98, 0.78, 0.26))
        .with_shadow(Color::rgb(0.60, 0.38, 0.18))
        .with_outline(2.0);
    let bark_mat = ToonMaterial::matte(Color::rgb(0.44, 0.27, 0.20))
        .with_shadow(Color::rgb(0.22, 0.14, 0.24))
        .with_outline(2.2);
    let sakura_bright =
        ToonMaterial::foliage(Color::rgb(1.0, 0.74, 0.84), Color::rgb(0.70, 0.42, 0.66));
    let sakura_blush =
        ToonMaterial::foliage(Color::rgb(0.98, 0.60, 0.75), Color::rgb(0.62, 0.34, 0.58));
    let pine_mat =
        ToonMaterial::foliage(Color::rgb(0.24, 0.66, 0.46), Color::rgb(0.10, 0.34, 0.38));
    let lantern_glow_mat =
        ToonMaterial::emissive(Color::rgb(1.0, 0.90, 0.65), Vec3::new(2.2, 1.35, 0.42));
    let crystal_mat =
        ToonMaterial::emissive(Color::rgb(0.32, 0.92, 1.0), Vec3::new(0.45, 1.85, 2.45))
            .with_outline(2.0);
    let petal_mat =
        ToonMaterial::emissive(Color::rgb(1.0, 0.82, 0.90), Vec3::new(0.65, 0.42, 0.56))
            .with_outline(0.0);

    // Guardian automaton ceramic anime materials.
    let armor_white = ToonMaterial::ceramic(Color::rgb(0.94, 0.95, 0.99))
        .with_shadow(Color::rgb(0.56, 0.62, 0.80))
        .with_outline(2.6);
    let armor_cobalt = ToonMaterial::ceramic(Color::rgb(0.24, 0.46, 0.86))
        .with_shadow(Color::rgb(0.12, 0.22, 0.52))
        .with_outline(2.5);
    let visor_mat = ToonMaterial::ceramic(Color::rgb(0.12, 0.16, 0.26))
        .with_shadow(Color::rgb(0.06, 0.08, 0.16))
        .with_outline(2.0);
    let eye_glow = ToonMaterial::emissive(Color::rgb(0.45, 1.0, 1.0), Vec3::new(0.6, 2.4, 2.9))
        .with_outline(0.0);
    let core_glow = ToonMaterial::emissive(Color::rgb(1.0, 0.85, 0.35), Vec3::new(2.4, 1.55, 0.35))
        .with_outline(1.5);

    let world = app.world_mut()?;

    // Main camera framing the floating shrine island, Torii gate, sakura tree, and Guardian.
    let mut main_cam = world.spawn((
        Name::new("ShrineMainCamera"),
        BloomSettings {
            enabled: true,
            soft_knee: 0.0,
            mode: BloomMode::MipChain,
            threshold: 1.15,
            intensity: BLOOM_INTENSITY,
            radius: 7.5,
        },
        FxaaSettings::default(),
        Camera3d {
            target: main_target,
            projection: Projection3d::Perspective {
                fov_y: 44.0_f32.to_radians(),
                near: 0.15,
                far: None,
            },
            msaa: MsaaSamples::Off,
            ..Default::default()
        },
        Transform3d::from_translation(Vec3::new(0.3, 4.9, 13.8))
            .looking_at(Vec3::new(0.0, 2.75, -0.8), Vec3::Y),
    ));
    if interactive {
        main_cam.insert(FlyCamera3d::default().with_speed(8.0));
    }

    // ---------------- FLOATING ISLAND BASE & SATELLITE ISLETS ----------------
    world.spawn((
        Name::new("IslandGrassTop"),
        Mesh3d::from_mesh(island_grass),
        grass_mat.clone(),
        Transform3d::from_translation(Vec3::new(0.0, 0.0, 0.0)),
    ));
    world.spawn((
        Name::new("IslandCliffUpper"),
        Mesh3d::from_mesh(island_cliff_upper),
        cliff_mat.clone(),
        Transform3d::from_translation(Vec3::new(0.0, -1.4, 0.0)),
    ));
    world.spawn((
        Name::new("IslandCliffLower"),
        Mesh3d::from_mesh(island_cliff_lower),
        cliff_mat.clone(),
        Transform3d::from_translation(Vec3::new(0.2, -3.4, -0.2)),
    ));
    world.spawn((
        Name::new("IslandCliffTip"),
        Mesh3d::from_mesh(island_tip),
        cliff_mat.clone(),
        Transform3d::from_translation(Vec3::new(-0.2, -5.2, 0.1)),
    ));
    world.spawn((
        Name::new("CourtyardPlaza"),
        Mesh3d::from_mesh(plaza_disc),
        stone_mat.clone(),
        Transform3d::from_translation(Vec3::new(0.0, 0.42, -0.3)),
    ));
    for (idx, (y, z)) in [(0.34, 4.8), (0.45, 3.95)].into_iter().enumerate() {
        world.spawn((
            Name::new(format!("ShrineStep{idx}")),
            Mesh3d::from_mesh(Arc::clone(&step_mesh)),
            stone_mat.clone(),
            Transform3d::from_translation(Vec3::new(0.0, y, z)),
        ));
    }

    for (idx, pos) in [Vec3::new(-10.2, 2.2, -7.2), Vec3::new(9.8, 3.1, -6.6)]
        .into_iter()
        .enumerate()
    {
        world.spawn((
            Name::new(format!("SatelliteGrass{idx}")),
            Mesh3d::from_mesh(Arc::clone(&islet_grass)),
            grass_mat.clone(),
            Transform3d::from_translation(pos),
        ));
        world.spawn((
            Name::new(format!("SatelliteRock{idx}")),
            Mesh3d::from_mesh(Arc::clone(&islet_rock)),
            cliff_mat.clone(),
            Transform3d::from_translation(pos + Vec3::new(0.0, -1.05, 0.0)),
        ));
        world.spawn((
            Name::new(format!("SatelliteCrystal{idx}")),
            Mesh3d::from_mesh(Arc::clone(&monolith_mesh)),
            crystal_mat.clone(),
            Transform3d {
                translation: pos + Vec3::new(0.0, 1.15, 0.0),
                rotation: Quat::from_rotation_y(0.5 + idx as f32) * Quat::from_rotation_z(0.14),
                scale: Vec3::splat(0.55),
            },
        ));
    }

    // ---------------- VERMILION TORII GATE ----------------
    let torii_z = -2.25;
    let base_y = 0.50;
    for x in [-2.15_f32, 2.15] {
        world.spawn((
            Name::new("ToriiPlinth"),
            Mesh3d::from_mesh(Arc::clone(&plinth_mesh)),
            slate_mat.clone(),
            Transform3d::from_translation(Vec3::new(x, base_y + 0.24, torii_z)),
        ));
        world.spawn((
            Name::new("ToriiPillar"),
            Mesh3d::from_mesh(Arc::clone(&pillar_mesh)),
            vermilion_mat.clone(),
            Transform3d::from_translation(Vec3::new(x, base_y + 2.65, torii_z)),
        ));
    }
    world.spawn((
        Name::new("ToriiNuki"),
        Mesh3d::from_mesh(nuki_mesh),
        vermilion_mat.clone(),
        Transform3d::from_translation(Vec3::new(0.0, base_y + 3.95, torii_z)),
    ));
    world.spawn((
        Name::new("ToriiKasagi"),
        Mesh3d::from_mesh(kasagi_mid),
        vermilion_mat.clone(),
        Transform3d::from_translation(Vec3::new(0.0, base_y + 4.92, torii_z)),
    ));
    world.spawn((
        Name::new("ToriiCap"),
        Mesh3d::from_mesh(kasagi_cap),
        slate_mat.clone(),
        Transform3d::from_translation(Vec3::new(0.0, base_y + 5.18, torii_z)),
    ));
    for (sign, x) in [(-1.0_f32, -3.15_f32), (1.0, 3.15)] {
        let tilt = Quat::from_rotation_z(sign * 0.20);
        world.spawn((
            Name::new("ToriiWing"),
            Mesh3d::from_mesh(Arc::clone(&kasagi_wing)),
            vermilion_mat.clone(),
            Transform3d {
                translation: Vec3::new(x, base_y + 5.06, torii_z),
                rotation: tilt,
                scale: Vec3::ONE,
            },
        ));
        world.spawn((
            Name::new("ToriiWingCap"),
            Mesh3d::from_mesh(Arc::clone(&kasagi_wing)),
            slate_mat.clone(),
            Transform3d {
                translation: Vec3::new(x, base_y + 5.26, torii_z),
                rotation: tilt,
                scale: Vec3::new(1.04, 0.44, 1.12),
            },
        ));
    }
    world.spawn((
        Name::new("ToriiPlaque"),
        Mesh3d::from_mesh(plaque_mesh),
        slate_mat.clone(),
        Transform3d::from_translation(Vec3::new(0.0, base_y + 4.44, torii_z + 0.14)),
    ));
    world.spawn((
        Name::new("ToriiPlaqueCrest"),
        Mesh3d::from_mesh(Arc::clone(&g_core)),
        gold_mat.clone().with_emissive(Vec3::new(0.9, 0.65, 0.12)),
        Transform3d {
            translation: Vec3::new(0.0, base_y + 4.44, torii_z + 0.24),
            rotation: Quat::from_rotation_z(std::f32::consts::FRAC_PI_4),
            scale: Vec3::splat(1.25),
        },
    ));

    // Hanging paper lanterns under the Torii tie-beam + flanking stone garden lanterns (`toro`).
    for x in [-1.35_f32, 1.35] {
        let lpos = Vec3::new(x, base_y + 3.45, torii_z);
        world.spawn((
            Name::new("ToriiLantern"),
            Mesh3d::from_mesh(Arc::clone(&hanging_lantern)),
            lantern_glow_mat.clone(),
            PointLight {
                color: Color::rgb(1.0, 0.72, 0.34),
                intensity: 3.2,
                range: 9.0,
                shadows_enabled: false,
            },
            Transform3d::from_translation(lpos),
        ));
    }
    for (idx, pos) in [Vec3::new(-3.2, base_y, 2.85), Vec3::new(3.2, base_y, 2.85)]
        .into_iter()
        .enumerate()
    {
        world.spawn((
            Name::new(format!("StoneLanternBase{idx}")),
            Mesh3d::from_mesh(Arc::clone(&lantern_base)),
            stone_mat.clone(),
            Transform3d::from_translation(pos + Vec3::new(0.0, 0.11, 0.0)),
        ));
        world.spawn((
            Name::new(format!("StoneLanternPost{idx}")),
            Mesh3d::from_mesh(Arc::clone(&lantern_post)),
            stone_mat.clone(),
            Transform3d::from_translation(pos + Vec3::new(0.0, 0.82, 0.0)),
        ));
        world.spawn((
            Name::new(format!("StoneLanternGlow{idx}")),
            Mesh3d::from_mesh(Arc::clone(&lantern_core)),
            lantern_glow_mat.clone(),
            PointLight {
                color: Color::rgb(1.0, 0.68, 0.28),
                intensity: 4.0,
                range: 10.5,
                shadows_enabled: false,
            },
            Transform3d::from_translation(pos + Vec3::new(0.0, 1.72, 0.0)),
        ));
        world.spawn((
            Name::new(format!("StoneLanternRoof{idx}")),
            Mesh3d::from_mesh(Arc::clone(&lantern_roof)),
            slate_mat.clone(),
            Transform3d::from_translation(pos + Vec3::new(0.0, 2.08, 0.0)),
        ));
        world.spawn((
            Name::new(format!("StoneLanternCap{idx}")),
            Mesh3d::from_mesh(Arc::clone(&lantern_cap)),
            gold_mat.clone(),
            Transform3d::from_translation(pos + Vec3::new(0.0, 2.28, 0.0)),
        ));
    }

    // ---------------- STYLIZED ANIME SAKURA TREE (LEFT) + CYPRESS (RIGHT) ----------------
    let tree_base = Vec3::new(-4.85, base_y, -1.65);
    world.spawn((
        Name::new("SakuraTrunk"),
        Mesh3d::from_mesh(Arc::clone(&trunk_mesh)),
        bark_mat.clone(),
        Transform3d {
            translation: tree_base + Vec3::new(0.0, 1.45, 0.0),
            rotation: Quat::from_rotation_z(-0.14),
            scale: Vec3::ONE,
        },
    ));
    for (offset, rot) in [
        (Vec3::new(0.65, 2.75, 0.2), Quat::from_rotation_z(-0.62)),
        (Vec3::new(-0.55, 2.55, -0.25), Quat::from_rotation_z(0.55)),
    ] {
        world.spawn((
            Name::new("SakuraBranch"),
            Mesh3d::from_mesh(Arc::clone(&branch_mesh)),
            bark_mat.clone(),
            Transform3d {
                translation: tree_base + offset,
                rotation: rot,
                scale: Vec3::ONE,
            },
        ));
    }
    let sakura_clusters = [
        (Vec3::new(0.2, 4.05, 0.0), 1.65, true),
        (Vec3::new(-1.15, 3.55, 0.45), 1.32, false),
        (Vec3::new(1.35, 3.65, 0.35), 1.38, true),
        (Vec3::new(0.15, 3.45, -1.05), 1.28, false),
        (Vec3::new(0.75, 4.75, -0.25), 1.18, true),
        (Vec3::new(-0.85, 4.45, -0.35), 1.12, false),
        (Vec3::new(1.65, 3.15, -0.45), 1.02, false),
    ];
    for (idx, (offset, radius, bright)) in sakura_clusters.into_iter().enumerate() {
        world.spawn((
            Name::new(format!("SakuraCanopy{idx}")),
            Mesh3d::from_mesh(Arc::clone(&blossom_sphere)),
            if bright {
                sakura_bright.clone()
            } else {
                sakura_blush.clone()
            },
            Transform3d {
                translation: tree_base + offset,
                rotation: Quat::IDENTITY,
                scale: Vec3::new(radius, radius * 0.82, radius),
            },
        ));
    }

    // Stylized emerald pine / spirit tree on the right-back corner for color harmony.
    let pine_base = Vec3::new(5.15, base_y, -3.15);
    world.spawn((
        Name::new("PineTrunk"),
        Mesh3d::from_mesh(trunk_mesh),
        bark_mat,
        Transform3d {
            translation: pine_base + Vec3::new(0.0, 1.35, 0.0),
            rotation: Quat::from_rotation_z(0.08),
            scale: Vec3::new(0.85, 0.9, 0.85),
        },
    ));
    for (idx, (offset, scale)) in [
        (Vec3::new(0.0, 3.1, 0.0), Vec3::new(1.45, 1.05, 1.45)),
        (Vec3::new(0.95, 2.75, 0.35), Vec3::new(1.12, 0.88, 1.12)),
        (Vec3::new(-0.85, 2.9, -0.2), Vec3::new(1.15, 0.92, 1.15)),
        (Vec3::new(0.1, 4.15, -0.1), Vec3::new(1.08, 0.95, 1.08)),
    ]
    .into_iter()
    .enumerate()
    {
        world.spawn((
            Name::new(format!("PineCanopy{idx}")),
            Mesh3d::from_mesh(Arc::clone(&blossom_sphere)),
            pine_mat.clone(),
            Transform3d {
                translation: pine_base + offset,
                rotation: Quat::IDENTITY,
                scale,
            },
        ));
    }

    // ---------------- HERO CEL-SHADED SHRINE GUARDIAN AUTOMATON ----------------
    let g_pos = Vec3::new(0.25, base_y, 1.55);
    let g_rot = Quat::from_rotation_y(-0.26);
    let g_xform = |local: Vec3, rot: Quat, scale: Vec3| Transform3d {
        translation: g_pos + g_rot * local,
        rotation: g_rot * rot,
        scale,
    };
    // Legs & boots.
    for x in [-0.26_f32, 0.26] {
        world.spawn((
            Name::new("GuardianBoot"),
            Mesh3d::from_mesh(Arc::clone(&g_boot)),
            armor_cobalt.clone(),
            g_xform(Vec3::new(x, 0.12, 0.06), Quat::IDENTITY, Vec3::ONE),
        ));
        world.spawn((
            Name::new("GuardianLeg"),
            Mesh3d::from_mesh(Arc::clone(&g_limb)),
            armor_white.clone(),
            g_xform(Vec3::new(x, 0.56, 0.0), Quat::IDENTITY, Vec3::ONE),
        ));
    }
    // Torso, cobalt chest band, golden diamond core, vermilion scarf.
    world.spawn((
        Name::new("GuardianTorso"),
        Mesh3d::from_mesh(g_torso),
        armor_white.clone(),
        g_xform(Vec3::new(0.0, 1.42, 0.0), Quat::IDENTITY, Vec3::ONE),
    ));
    world.spawn((
        Name::new("GuardianChestCore"),
        Mesh3d::from_mesh(g_core),
        core_glow.clone(),
        g_xform(
            Vec3::new(0.0, 1.54, 0.52),
            Quat::from_rotation_z(std::f32::consts::FRAC_PI_4),
            Vec3::ONE,
        ),
    ));
    world.spawn((
        Name::new("GuardianScarf"),
        Mesh3d::from_mesh(g_scarf),
        vermilion_mat.clone(),
        g_xform(
            Vec3::new(0.0, 2.04, 0.0),
            Quat::from_rotation_x(std::f32::consts::FRAC_PI_2),
            Vec3::ONE,
        ),
    ));
    // Helmet head, dark glossy visor, twin cyan anime eyes, golden ears.
    world.spawn((
        Name::new("GuardianHead"),
        Mesh3d::from_mesh(g_head),
        armor_white.clone(),
        g_xform(Vec3::new(0.0, 2.52, 0.0), Quat::IDENTITY, Vec3::ONE),
    ));
    world.spawn((
        Name::new("GuardianVisor"),
        Mesh3d::from_mesh(g_visor),
        visor_mat,
        g_xform(Vec3::new(0.0, 2.54, 0.32), Quat::IDENTITY, Vec3::ONE),
    ));
    for x in [-0.15_f32, 0.15] {
        world.spawn((
            Name::new("GuardianEye"),
            Mesh3d::from_mesh(Arc::clone(&g_eye)),
            eye_glow.clone(),
            g_xform(
                Vec3::new(x, 2.55, 0.48),
                Quat::IDENTITY,
                Vec3::new(1.15, 0.85, 0.6),
            ),
        ));
    }
    for (sign, x) in [(-1.0_f32, -0.34_f32), (1.0, 0.34)] {
        world.spawn((
            Name::new("GuardianEar"),
            Mesh3d::from_mesh(Arc::clone(&g_ear)),
            gold_mat.clone(),
            g_xform(
                Vec3::new(x, 2.98, -0.04),
                Quat::from_rotation_z(sign * -0.24),
                Vec3::ONE,
            ),
        ));
    }
    // Shoulders & arms + floating spirit staff orb.
    for (sign, x) in [(-1.0_f32, -0.78_f32), (1.0, 0.78)] {
        world.spawn((
            Name::new("GuardianPauldron"),
            Mesh3d::from_mesh(Arc::clone(&g_pauldron)),
            armor_cobalt.clone(),
            g_xform(Vec3::new(x, 1.86, 0.0), Quat::IDENTITY, Vec3::ONE),
        ));
        world.spawn((
            Name::new("GuardianArm"),
            Mesh3d::from_mesh(Arc::clone(&g_limb)),
            armor_white.clone(),
            g_xform(
                Vec3::new(x * 1.12, 1.38, if sign > 0.0 { 0.18 } else { 0.0 }),
                Quat::from_rotation_z(sign * 0.18)
                    * Quat::from_rotation_x(if sign > 0.0 { -0.42 } else { 0.12 }),
                Vec3::new(0.88, 0.92, 0.88),
            ),
        ));
    }
    let staff_local = Vec3::new(1.06, 1.42, 0.42);
    world.spawn((
        Name::new("GuardianStaff"),
        Mesh3d::from_mesh(g_staff),
        gold_mat.clone(),
        g_xform(staff_local, Quat::from_rotation_z(-0.08), Vec3::ONE),
    ));
    let orb_anchor = g_pos + g_rot * (staff_local + Vec3::new(0.12, 1.52, 0.0));
    world.spawn((
        Name::new("GuardianSpiritOrb"),
        GuardianOrb { anchor: orb_anchor },
        Mesh3d::from_mesh(g_orb),
        crystal_mat.clone(),
        PointLight {
            color: Color::rgb(0.35, 0.95, 1.0),
            intensity: 3.4,
            range: 7.5,
            shadows_enabled: false,
        },
        Transform3d::from_translation(orb_anchor),
    ));

    // ---------------- FLOATING RUNIC CRYSTAL MONOLITH BEHIND TORII ----------------
    let mono_pos = Vec3::new(0.0, 3.65, -4.95);
    world.spawn((
        Name::new("RunicMonolith"),
        RunicMonolith { base_y: mono_pos.y },
        Mesh3d::from_mesh(monolith_mesh),
        crystal_mat,
        PointLight {
            color: Color::rgb(0.32, 0.92, 1.0),
            intensity: 4.5,
            range: 11.0,
            shadows_enabled: false,
        },
        Transform3d {
            translation: mono_pos,
            rotation: Quat::from_rotation_y(0.6) * Quat::from_rotation_z(0.18),
            scale: Vec3::ONE,
        },
    ));
    world.spawn((
        Name::new("RunicOuterHalo"),
        RunicHalo {
            base_y: mono_pos.y,
            speed: 0.72,
            tilt: 0.78,
        },
        Mesh3d::from_mesh(halo_torus),
        gold_mat.clone().with_emissive(Vec3::new(0.85, 0.55, 0.12)),
        Transform3d {
            translation: mono_pos,
            rotation: Quat::from_rotation_x(0.78),
            scale: Vec3::ONE,
        },
    ));
    world.spawn((
        Name::new("RunicInnerHalo"),
        RunicHalo {
            base_y: mono_pos.y,
            speed: -1.15,
            tilt: -0.62,
        },
        Mesh3d::from_mesh(small_halo),
        gold_mat.with_emissive(Vec3::new(0.6, 0.95, 1.2)),
        Transform3d {
            translation: mono_pos,
            rotation: Quat::from_rotation_x(-0.62),
            scale: Vec3::ONE,
        },
    ));

    // ---------------- FLOATING SAKURA PETALS / SPIRIT WISPS ----------------
    const PETAL_COUNT: usize = 24;
    for i in 0..PETAL_COUNT {
        let base_angle = (i as f32 / PETAL_COUNT as f32) * TAU;
        let radius = 2.6 + (i % 5) as f32 * 0.95;
        let base_y = 1.4 + (i % 4) as f32 * 0.92;
        let (s, c) = base_angle.sin_cos();
        world.spawn((
            Name::new(format!("SakuraPetal{i}")),
            SpiritPetal {
                radius,
                base_y,
                base_angle,
                speed: 0.24 + (i % 3) as f32 * 0.08,
                phase: i as f32 * 0.65,
            },
            Mesh3d::from_mesh(Arc::clone(&petal_mesh)),
            petal_mat.clone().without_shadow_cast(),
            Transform3d::from_translation(Vec3::new(c * radius, base_y, s * radius - 0.5)),
        ));
    }

    // ---------------- STONE STELE + DEPTH-TESTED WORLDSPACE 3D UI ----------------
    let stele_pos = Vec3::new(-5.75, base_y + 1.12, 2.35);
    let stele_rot = Quat::from_rotation_y(0.46);
    world.spawn((
        Name::new("ShrineSteleFrame"),
        Mesh3d::from_mesh(stele_mesh),
        slate_mat,
        Transform3d {
            translation: stele_pos + stele_rot * Vec3::new(0.0, 0.0, -0.14),
            rotation: stele_rot,
            scale: Vec3::ONE,
        },
    ));

    // Rebuild with the nara_ui example `rebuild_fretb -- --write`.
    let bundle =
        nara::ui::FretBundle::from_fretb(include_bytes!("shrine.fretb"), &Default::default())?;
    let font = FontFace::from_bytes(
        include!("../../tests/integration/builtin_schema_round_trip_font.rs").to_vec(),
        0,
    )?;
    let mut hud_doc = UiDocument::from_bundle(&bundle, "ShrineHud")?;
    hud_doc.register_font_face(&font);
    let mut tablet_doc = UiDocument::from_bundle(&bundle, "ShrineTablet")?;
    tablet_doc.register_font_face(&font);

    let (hud_id, tablet_id) = {
        let mut ui = world.non_send_mut::<Ui>();
        let hud_id = ui.mount(
            hud_doc,
            UiSurfaceMode::ScreenOverlay {
                target: main_target,
            },
        );
        let tablet_id = ui.mount(
            tablet_doc,
            UiSurfaceMode::WorldSpace3d {
                transform: Mat4::from_scale_rotation_translation(Vec3::ONE, stele_rot, stele_pos),
                size_meters: Vec2::new(2.75, 1.65),
                resolution: Extent2d::new(560, 340).expect("valid tablet resolution"),
                double_sided: true,
                depth_test: true,
            },
        );
        (hud_id, tablet_id)
    };

    app.insert_resource(hud_state)?
        .bind_ui_resource::<ShrineHudState>(hud_id, "")?
        .bind_ui_resource::<ShrineHudState>(tablet_id, "")?;
    install_systems(app)?;
    Ok(())
}

type MonolithQuery<'w, 's> = Query<
    'w,
    's,
    (&'static RunicMonolith, &'static mut Transform3d),
    (
        Without<RunicHalo>,
        Without<GuardianOrb>,
        Without<SpiritPetal>,
    ),
>;
type HaloQuery<'w, 's> = Query<
    'w,
    's,
    (&'static RunicHalo, &'static mut Transform3d),
    (
        Without<RunicMonolith>,
        Without<GuardianOrb>,
        Without<SpiritPetal>,
    ),
>;
type OrbQuery<'w, 's> = Query<
    'w,
    's,
    (&'static GuardianOrb, &'static mut Transform3d),
    (
        Without<RunicMonolith>,
        Without<RunicHalo>,
        Without<SpiritPetal>,
    ),
>;
type PetalQuery<'w, 's> = Query<
    'w,
    's,
    (&'static SpiritPetal, &'static mut Transform3d),
    (
        Without<RunicMonolith>,
        Without<RunicHalo>,
        Without<GuardianOrb>,
    ),
>;

fn animate_shrine(
    time: Res<VirtualTime>,
    mut settings: ResMut<ToonSettings>,
    mut monolith_q: MonolithQuery<'_, '_>,
    mut halos_q: HaloQuery<'_, '_>,
    mut orb_q: OrbQuery<'_, '_>,
    mut petals_q: PetalQuery<'_, '_>,
) {
    let dt = time.delta_seconds().clamp(0.0, 0.05);
    settings.time_seconds += dt;
    let t = settings.time_seconds;

    if let Ok((mono, mut tr)) = monolith_q.single_mut() {
        tr.translation.y = mono.base_y + (t * 1.4).sin() * 0.24;
        tr.rotation = Quat::from_rotation_y(t * 0.65) * Quat::from_rotation_z(0.18);
    }

    for (halo, mut tr) in &mut halos_q {
        tr.translation.y = halo.base_y + (t * 1.4).sin() * 0.24;
        tr.rotation = Quat::from_rotation_y(t * halo.speed) * Quat::from_rotation_x(halo.tilt);
    }

    if let Ok((orb, mut tr)) = orb_q.single_mut() {
        tr.translation =
            orb.anchor + Vec3::new((t * 1.8).cos() * 0.08, (t * 2.4).sin() * 0.14, 0.0);
        tr.rotation = Quat::from_rotation_y(t * 1.6) * Quat::from_rotation_x(t * 0.9);
    }

    for (petal, mut tr) in &mut petals_q {
        let angle = petal.base_angle + t * petal.speed;
        let (s, c) = angle.sin_cos();
        tr.translation = Vec3::new(
            c * petal.radius,
            petal.base_y + (t * 1.3 + petal.phase).sin() * 0.42,
            s * petal.radius - 0.5,
        );
        tr.rotation = Quat::from_rotation_y(t * 1.9 + petal.phase)
            * Quat::from_rotation_x(0.55 + (t * 2.2 + petal.phase).sin() * 0.45);
    }
}

fn handle_shrine_keys(
    keys: Res<ButtonInput<KeyCode>>,
    mut settings: ResMut<ToonSettings>,
    mut bloom: Query<&mut BloomSettings, With<Camera3d>>,
    mut hud: ResMut<ShrineHudState>,
) {
    let mut dirty = false;
    if keys.just_pressed(KeyCode::Digit1) {
        settings.style = ToonStyle::AnimeCel;
        dirty = true;
    }
    if keys.just_pressed(KeyCode::Digit2) {
        settings.style = ToonStyle::ComicHalftone;
        dirty = true;
    }
    if keys.just_pressed(KeyCode::Digit3) {
        settings.style = ToonStyle::SoftGhibli;
        dirty = true;
    }
    if keys.just_pressed(KeyCode::KeyT) {
        settings.time_of_day = settings.time_of_day.next();
        dirty = true;
    }
    if keys.just_pressed(KeyCode::KeyP) {
        settings.shadow_filter = match settings.shadow_filter {
            ShadowFilterMode::Pcf => ShadowFilterMode::Pcss {
                light_angular_radius: 0.035,
                pcss_penumbra_scale: 1.5,
            },
            ShadowFilterMode::Pcss { .. } => ShadowFilterMode::Pcf,
        };
    }
    if keys.just_pressed(KeyCode::KeyO) {
        settings.outlines_enabled = !settings.outlines_enabled;
        dirty = true;
    }
    if keys.just_pressed(KeyCode::KeyC) {
        settings.shadows_enabled = !settings.shadows_enabled;
        dirty = true;
    }
    if keys.just_pressed(KeyCode::KeyB)
        && let Ok(mut bloom) = bloom.single_mut()
    {
        settings.bloom_enabled = !settings.bloom_enabled;
        bloom.intensity = if settings.bloom_enabled {
            BLOOM_INTENSITY
        } else {
            0.0
        };
        dirty = true;
    }

    if dirty {
        sync_hud(&settings, &mut hud);
    }
}

fn install_systems(app: &mut App) -> Result<(), PluginError> {
    app.add_systems(Update, (animate_shrine, handle_shrine_keys).chain())?;
    Ok(())
}

#[cfg(test)]
#[test]
fn toon_shrine_schedules_have_no_ambiguities() {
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
