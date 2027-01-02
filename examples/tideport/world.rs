use std::sync::Arc;

use nara::prelude::*;

use crate::DemoResult;

pub const CHANNEL_LEFT: f32 = -18.0;
pub const CHANNEL_RIGHT: f32 = 18.0;
pub const NAV_SEAWALL_X: f32 = 18.8;
pub const SEA_LEVEL: f32 = -1.0;
pub const LAND: f32 = 2.80;
pub const LOWER_PIER_Y: f32 = 0.65;
pub const BRIDGE_Y: f32 = 3.45;
pub const BRIDGE_DECK_TOP: f32 = BRIDGE_Y + 0.325;
pub const RAIL_SPLINE_Y: f32 = BRIDGE_Y + 0.65;
pub const MAX_TIDE_RISE: f32 = 2.25;
pub const BASE_WAVE_AMPLITUDE: f32 = 0.16;
pub const STORM_WAVE_AMPLITUDE_GAIN: f32 = 0.34;
#[cfg(test)]
pub const DRY_QUAY_CLEARANCE_MIN: f32 = 0.75;

#[derive(Resource, Clone, Copy, Debug)]
pub struct TideportWorld {
    pub water: Entity,
    pub reflection_rig: Entity,
    pub rain: Entity,
    pub clouds: Entity,
    pub sky: Entity,
    pub wind: Entity,
    pub camera: Entity,
}

/// Conservative peak storm water crest elevation (peak tide + peak wave crest).
#[cfg(test)]
pub fn max_water_crest_y() -> f32 {
    water_level(1.0) + wave_amplitude(1.0)
}

/// Authoritative elevations for every dry quay, plaza, station, and bridge surface.
#[cfg(test)]
pub fn dry_land_elevations() -> &'static [(&'static str, f32)] {
    &[
        ("island_plateau", LAND),
        ("quay_promenade", LAND),
        ("staging_plaza", LAND + 0.02),
        ("station_platform", LAND + 0.96),
        ("bridge_abutment", BRIDGE_Y),
        ("bridge_deck_top", BRIDGE_DECK_TOP),
        ("rail_spline", RAIL_SPLINE_Y),
    ]
}

/// Returns `true` when `(x, z)` lies inside the walkable dry-island footprint
/// (strictly behind the `±18.8 m` seawall inner setback and outside open water coves).
#[cfg(test)]
pub fn is_on_dry_land(x: f32, z: f32) -> bool {
    let ax = x.abs();
    let az = z.abs();
    if ax > 72.0 + 1e-3 || az > 30.0 + 1e-3 {
        return false;
    }
    let min_x = if az <= 23.0 {
        NAV_SEAWALL_X
    } else {
        NAV_SEAWALL_X + (34.0 - NAV_SEAWALL_X) * ((az - 23.0) / 7.0)
    };
    ax >= min_x - 1e-3
}

/// Builds a unified [`WaterSurfaceSampler3d`] matching Tideport's live harbor water,
/// tide surge elevation, and southward storm-driven channel current.
pub fn harbor_water_sampler(water: &Water3d, phase: f32) -> WaterSurfaceSampler3d {
    let phase = phase.clamp(0.0, 1.0);
    let current_speed = 0.45 + 1.35 * phase;
    WaterSurfaceSampler3d::from_water(*water)
        .with_base_height(SEA_LEVEL)
        .with_tide_offset(water_level(phase) - SEA_LEVEL)
        .with_current(Vec3::new(0.12 * current_speed, 0.0, current_speed))
}

#[derive(Component, Clone, Copy, Debug)]
pub struct TideportCamera {
    pub preset: u8,
    pub yaw: f32,
    pub pitch: f32,
}

pub fn apply_quality(world: &mut World, tier: RenderQualityTier) {
    let filter = match tier {
        RenderQualityTier::Low | RenderQualityTier::Medium => ShadowFilterMode::Pcf,
        RenderQualityTier::High | RenderQualityTier::Ultra => ShadowFilterMode::Pcss {
            light_angular_radius: 0.009,
            pcss_penumbra_scale: 1.5,
        },
    };
    world
        .resource_mut::<crate::simulation::TideportSimulation>()
        .quality_tier = tier;
    world.insert_resource(tier);
    world.insert_resource(filter);
}

pub fn spawn_world(world: &mut World, target: RenderTarget) -> DemoResult<TideportWorld> {
    let wind = world
        .spawn((
            Name::new("Typhoon world wind"),
            WorldWind3d {
                direction: Vec2::new(0.82, 0.57).normalize(),
                speed: 7.0,
                gust_strength: 0.18,
                ..Default::default()
            },
        ))
        .id();
    let mut harbor_water = WaterPreset3d::CoastalHarbor.water();
    harbor_water.wave_amplitude = BASE_WAVE_AMPLITUDE;
    let mut reflection_rig = WaterPlanarReflectionRig3d::create(
        world,
        Vec3::new(0.0, SEA_LEVEL, 0.0),
        Vec3::Y,
        Extent2d::new(512, 288).ok_or("invalid Tideport reflection extent")?,
    )?
    .with_refresh_policy(PlanarReflectionRefreshPolicy::EveryNFrames(2));
    let water_reflection = reflection_rig.bind_water(&mut harbor_water);
    let water = world
        .spawn((
            Name::new("Tideport sea"),
            Transform::from_translation(Vec3::new(0.0, SEA_LEVEL, 0.0)),
            harbor_water,
            WaterWakeField3d::default(),
            water_reflection,
        ))
        .id();
    let reflection_rig = world
        .spawn((Name::new("Tideport harbor reflection rig"), reflection_rig))
        .id();
    // Recessed exclusion volumes inside each dry island guarantee zero interior water bleed
    // while keeping shoreline contact foam crisp along the ±18 m vertical seawall faces.
    for side in [-1.0_f32, 1.0] {
        world.spawn((
            Name::new(if side < 0.0 {
                "West island water exclusion"
            } else {
                "East island water exclusion"
            }),
            Transform::from_translation(Vec3::new(side * 52.0, 0.0, 0.0)),
            WaterExclusion3d {
                shape: WaterExclusionShape3d::Box {
                    half_extents: Vec3::new(33.2, 6.0, 23.2),
                },
                ..Default::default()
            },
        ));
    }
    let clouds = world
        .spawn((
            Name::new("Typhoon cloud deck"),
            VolumetricClouds3d {
                planet_radius: 500_000.0,
                base_altitude: 220.0,
                layer_thickness: 180.0,
                coverage: 0.34,
                density: 0.012,
                cloud_scale: 0.0018,
                weather_scale: 1.0 / 6_000.0,
                weather_contrast: 1.55,
                detail_erosion: 0.58,
                forward_scattering: 0.48,
                ray_steps: 36,
                shadow_strength: 0.58,
                shadow_extent: 800.0,
                temporal_blend: 0.84,
                resolution_scale: 0.5,
                ..Default::default()
            },
        ))
        .id();
    world.spawn((
        Name::new("Sun"),
        DayNightSunLight,
        DirectionalLight {
            shadows_enabled: true,
            ..Default::default()
        },
    ));
    world.spawn(AmbientLight::default());

    world.insert_resource(HarborPaint {
        dry: StandardMaterial::matte(Color::WHITE, 0.56),
        wet: StandardMaterial::matte(Color::rgb(0.63, 0.74, 0.82), 0.22),
        batches: Vec::new(),
        raining: false,
    });
    let mut coast = Model::default();
    let mut stonework = Stonework::default();
    for side in [-1.0, 1.0] {
        island(&mut coast, &mut stonework, side);
    }
    // Distant pine-covered skerries frame the open shipping lane.
    for (x, z, w, h) in [
        (-69.0, -114.0, 52.0, 10.0),
        (-42.0, -126.0, 31.0, 7.0),
        (29.0, -135.0, 25.0, 5.0),
        (58.0, -127.0, 44.0, 9.0),
        (85.0, -137.0, 48.0, 14.0),
    ] {
        for i in 0..7 {
            let t = (i as f32 - 3.0) / 3.0;
            let height = h * (1.0 - t.abs() * 0.6);
            let center = Vec3::new(x + t * w * 0.39, -1.0, z + i as f32 % 3.0);
            stonework.rocks.push(piece(
                center,
                Vec3::new(0.44 * w, height * 2.0, 25.0),
                Vec3::new(0.06, 0.18, 0.18),
                Quat::IDENTITY,
            ));
            tree(
                &mut coast,
                center + Vec3::Y * (height * 0.82),
                5.5 + (i % 3) as f32,
                false,
            );
        }
    }
    lighthouse(world, &mut coast)?;
    let root = coast.spawn(world, "Tideport archipelago")?;
    stonework.spawn(world, root)?;

    let camera_pose = Transform::from_translation(Vec3::new(0.0, 94.0, 112.0))
        .try_looking_at(Vec3::new(0.0, 0.0, 0.0), Vec3::Y)
        .ok_or("invalid Tideport camera pose")?;
    let sky = world
        .spawn((
            Name::new("Typhoon sky"),
            AtmosphericSky3d::noon(),
            DayNightCycle3d {
                time_of_day_hours: 16.0,
                paused: true,
                ..Default::default()
            },
        ))
        .id();
    let camera = world
        .spawn((
            Name::new("Tideport camera"),
            camera_pose,
            TideportCamera {
                preset: 1,
                yaw: -0.16,
                pitch: -0.58,
            },
            Camera::pbr_3d().with_target(target),
            MotionVectors3d { enabled: true },
        ))
        .id();

    install_navigation(world)?;
    apply_quality(world, RenderQualityTier::High);
    let handles = TideportWorld {
        rain: spawn_rain(world)?,
        water,
        reflection_rig,
        clouds,
        sky,
        wind,
        camera,
    };
    world.insert_resource(handles);
    Ok(handles)
}

pub fn install_navigation(world: &mut World) -> DemoResult {
    // Walkable dry-island convex footprints strictly inset behind the ±18.0 m seawalls
    // and clear of the open north/south harbor coves.
    let nav = NavMesh3dAsset::new(
        vec![
            Vec3::new(-72.0, 0.0, -30.0),
            Vec3::new(-34.0, 0.0, -30.0),
            Vec3::new(-NAV_SEAWALL_X, 0.0, -23.0),
            Vec3::new(-NAV_SEAWALL_X, 0.0, 23.0),
            Vec3::new(-34.0, 0.0, 30.0),
            Vec3::new(-72.0, 0.0, 30.0),
            Vec3::new(NAV_SEAWALL_X, 0.0, -23.0),
            Vec3::new(34.0, 0.0, -30.0),
            Vec3::new(72.0, 0.0, -30.0),
            Vec3::new(72.0, 0.0, 30.0),
            Vec3::new(34.0, 0.0, 30.0),
            Vec3::new(NAV_SEAWALL_X, 0.0, 23.0),
        ],
        vec![
            [0, 1, 2],
            [0, 2, 3],
            [0, 3, 4],
            [0, 4, 5],
            [6, 7, 8],
            [6, 8, 9],
            [6, 9, 10],
            [6, 10, 11],
        ],
    )?;
    let mut nav_query = NavMesh3dQuery::new(Arc::new(nav))?;
    let bridge_link = nav_query.add_off_mesh_link(
        OffMeshLink3d {
            start: Vec3::new(CHANNEL_LEFT, 0.0, 0.0),
            end: Vec3::new(CHANNEL_RIGHT, 0.0, 0.0),
            bidirectional: true,
            cost_multiplier: 1.0,
            area: NavAreaId(0),
            tag: 51,
        },
        1.5,
    )?;
    world.insert_resource(nav_query);
    world.insert_resource(NavRepathConfig::new(32));
    world.insert_resource(crate::simulation::TideportSimulation::new(bridge_link));
    Ok(())
}

#[derive(Resource)]
struct HarborPaint {
    dry: StandardMaterial,
    wet: StandardMaterial,
    batches: Vec<Entity>,
    raining: bool,
}

// Each rigid assembly shares one draw batch per primitive and finish.
#[derive(Default)]
pub struct Model {
    boxes: Vec<MultiMesh3dInstance>,
    rounds: Vec<MultiMesh3dInstance>,
    cones: Vec<MultiMesh3dInstance>,
    faceted: Vec<MultiMesh3dInstance>,
    windows: Vec<MultiMesh3dInstance>,
}

pub const CREAM: Vec3 = Vec3::new(0.94, 0.83, 0.60);
pub const RED: Vec3 = Vec3::new(0.77, 0.055, 0.026);
pub const INK: Vec3 = Vec3::new(0.035, 0.072, 0.095);
pub const STEEL: Vec3 = Vec3::new(0.39, 0.52, 0.55);
pub const AMBER: Vec3 = Vec3::new(0.95, 0.68, 0.10);
const WOOD: Vec3 = Vec3::new(0.45, 0.215, 0.083);

fn piece(p: Vec3, size: Vec3, color: Vec3, rotation: Quat) -> MultiMesh3dInstance {
    MultiMesh3dInstance {
        transform: Affine3A::from_scale_rotation_translation(size, rotation, p),
        color: color.extend(1.0),
        ..Default::default()
    }
}

impl Model {
    pub fn block(&mut self, p: Vec3, size: Vec3, color: Vec3) {
        self.rotated(p, size, color, Quat::IDENTITY);
    }

    pub fn rotated(&mut self, p: Vec3, size: Vec3, color: Vec3, rotation: Quat) {
        self.boxes.push(piece(p, size, color, rotation));
    }

    pub fn round(&mut self, p: Vec3, size: Vec3, color: Vec3) {
        self.rounds.push(piece(p, size, color, Quat::IDENTITY));
    }

    pub fn rotated_round(&mut self, p: Vec3, size: Vec3, color: Vec3, rotation: Quat) {
        self.rounds.push(piece(p, size, color, rotation));
    }

    pub fn window(&mut self, p: Vec3, size: Vec3) {
        self.windows.push(piece(p, size, Vec3::ONE, Quat::IDENTITY));
    }

    pub fn spawn(self, world: &mut World, name: &str) -> DemoResult<Entity> {
        let root = world.spawn((Name::new(name), Transform::default())).id();
        let paint = StandardMaterial::matte(Color::WHITE, 0.65);
        if !self.boxes.is_empty() {
            let dry = world.resource::<HarborPaint>().dry.clone();
            let batch = world
                .spawn((
                    ChildOf(root),
                    MultiMesh3d::from_mesh(
                        geometry::cuboid(Vec3::ONE)?,
                        MultiMesh3dInstances::new(self.boxes)?,
                    ),
                    dry,
                ))
                .id();
            world.resource_mut::<HarborPaint>().batches.push(batch);
        }
        for (parts, mesh, material) in [
            (
                self.rounds,
                geometry::cylinder(0.5, 1.0, 20)?,
                paint.clone(),
            ),
            (self.cones, geometry::cone(0.5, 1.0, 10)?, paint.clone()),
            (self.faceted, geometry::icosphere(0.5, 1)?, paint.clone()),
            (
                self.windows,
                geometry::cuboid(Vec3::ONE)?,
                StandardMaterial::matte(Color::rgb(1.0, 0.49, 0.1), 0.21)
                    .emissive(Vec3::new(3.1, 1.03, 0.14)),
            ),
        ] {
            if !parts.is_empty() {
                world.spawn((
                    ChildOf(root),
                    MultiMesh3d::from_mesh(mesh, MultiMesh3dInstances::new(parts)?),
                    material,
                ));
            }
        }
        Ok(root)
    }

    // The rail datum is the center of the deck, including on the lifting spans.
    pub fn rails(&mut self, center: Vec3, length: f32) {
        let ties = length.round() as usize;
        for i in 0..ties {
            self.block(
                center + Vec3::new(i as f32 + 0.5 - length * 0.5, 0.40, 0.0),
                Vec3::new(0.34, 0.15, 3.4),
                WOOD * 0.58,
            );
        }
        for side in [-1.0, 1.0] {
            self.block(
                center + Vec3::new(0.0, 0.56, side * 1.0),
                Vec3::new(length, 0.18, 0.17),
                STEEL,
            );
        }
    }
}

// Keep the world-space finish off the grass caps, tree crowns and pier fittings
// that share these primitives. Rain only replaces the base material.
#[derive(Default)]
struct Stonework {
    cliffs: Vec<MultiMesh3dInstance>,
    foundations: Vec<MultiMesh3dInstance>,
    rocks: Vec<MultiMesh3dInstance>,
}

impl Stonework {
    fn spawn(self, world: &mut World, root: Entity) -> DemoResult {
        let surface = DetailLayer3d {
            triplanar_scale: 0.35,
            triplanar_sharpness: 6.0,
            detail_uv_scale: 4.0,
            detail_albedo_strength: 0.14,
            detail_roughness_strength: 0.18,
            detail_normal_strength: 0.22,
            ..Default::default()
        };
        let dry = world.resource::<HarborPaint>().dry.clone();
        for (parts, mesh) in [
            (self.cliffs, geometry::cylinder(0.5, 1.0, 20)?),
            (self.foundations, geometry::cuboid(Vec3::ONE)?),
            (self.rocks, geometry::icosphere(0.5, 1)?),
        ] {
            let batch = world
                .spawn((
                    ChildOf(root),
                    MultiMesh3d::from_mesh(mesh, MultiMesh3dInstances::new(parts)?),
                    dry.clone(),
                    surface.clone(),
                ))
                .id();
            world.resource_mut::<HarborPaint>().batches.push(batch);
        }
        Ok(())
    }
}

fn island(model: &mut Model, stonework: &mut Stonework, side: f32) {
    let stone = Vec3::new(0.115, 0.155, 0.18);
    let grass = if side < 0.0 {
        Vec3::new(0.40, 0.58, 0.15)
    } else {
        Vec3::new(0.49, 0.62, 0.18)
    };
    let at = |x, y, z| Vec3::new(x * side, y, z);
    // Overlapping headlands break up the outline beyond the straight inner quay.
    // Stone cliffs rise from below low water (-2.4 m) up to the LAND = 2.80 m plateau.
    for (x, z, w, d, h) in [
        (53.0, 0.0, 70.0, 76.0, 0.0),
        (60.0, -24.0, 49.0, 49.0, 0.16),
        (49.0, 26.0, 54.0, 34.0, 0.1),
        (91.0, -56.0, 26.0, 22.0, 1.4),
        (105.0, -41.0, 12.0, 14.0, 0.6),
        (86.0, 38.0, 15.0, 11.0, 0.28),
    ] {
        let cliff_bottom = -2.4_f32;
        let cliff_top = LAND - 0.30 + h;
        let cliff_height = cliff_top - cliff_bottom;
        stonework.cliffs.push(piece(
            at(x, cliff_bottom + cliff_height * 0.5, z),
            Vec3::new(w, cliff_height, d),
            stone,
            Quat::IDENTITY,
        ));
        model.round(
            at(x, LAND - 0.24 + h, z),
            Vec3::new(w - 1.2, 0.48, d - 1.2),
            grass * (1.0 - h * 0.11),
        );
    }
    let wall_bottom = -2.4_f32;
    let wall_height = LAND - wall_bottom;
    stonework.foundations.push(piece(
        at(28.0, wall_bottom + wall_height * 0.5, 0.0),
        Vec3::new(20.0, wall_height, 48.0),
        stone,
        Quat::IDENTITY,
    ));
    // Dark wet-stone intertidal plinth band along the vertical seawall face (-1.4..+1.7 m).
    model.block(
        at(17.97, 0.15, 0.0),
        Vec3::new(0.14, 3.10, 47.8),
        stone * 0.58,
    );
    // Crisp cut-granite coping band framing the upper seawall edge flush with LAND.
    model.block(
        at(18.18, LAND - 0.08, 0.0),
        Vec3::new(0.56, 0.18, 48.1),
        CREAM * 0.78,
    );
    // Vertical timber fender pilings along the seawall face for depth and reflections.
    for z_pile in [-22.2_f32, -13.4, -8.4, -5.2, 5.2, 8.4, 13.4, 22.2] {
        model.round(
            at(17.76, 0.52, z_pile),
            Vec3::new(0.38, 5.05, 0.38),
            WOOD * 0.48,
        );
        model.round(
            at(17.76, 3.10, z_pile),
            Vec3::new(0.42, 0.12, 0.42),
            CREAM * 0.90,
        );
    }
    model.block(
        at(30.2, LAND - 0.14, 0.0),
        Vec3::new(16.6, 0.30, 47.0),
        grass,
    );
    // Stone quay promenade slabs along the channel edge (flush at LAND = 2.80 m).
    for i in -8..8 {
        model.block(
            at(19.9, LAND - 0.19, 3.0 * i as f32 + 1.5),
            Vec3::new(3.8, 0.40, 2.94),
            STEEL * 0.72,
        );
    }
    // Stone seawall parapet (top at LAND + 0.58 m) with limestone coping & safety bollards,
    // leaving openings for the bridge corridor (|z| < 4.6) and tidal pier stairs (z = ±17).
    for (z_start, z_end) in [
        (-23.8_f32, -19.2_f32),
        (-14.8, -4.6),
        (4.6, 14.8),
        (19.2, 23.8),
    ] {
        let len = z_end - z_start;
        let z_mid = (z_start + z_end) * 0.5;
        model.block(
            at(18.28, LAND + 0.24, z_mid),
            Vec3::new(0.56, 0.62, len),
            stone * 1.45,
        );
        model.block(
            at(18.28, LAND + 0.58, z_mid),
            Vec3::new(0.66, 0.08, len + 0.08),
            CREAM * 0.86,
        );
        let bollard_count = (len / 4.2).floor().max(1.0) as usize;
        for b in 0..=bollard_count {
            let z_b = z_start + 0.5 + (len - 1.0) * (b as f32 / bollard_count as f32);
            model.round(
                at(18.28, LAND + 0.76, z_b),
                Vec3::new(0.30, 0.30, 0.30),
                INK,
            );
            model.round(
                at(18.28, LAND + 0.93, z_b),
                Vec3::new(0.36, 0.07, 0.36),
                CREAM,
            );
        }
    }
    // High-contrast painted tide gauge boards on the vertical seawall face (-1.0 / 0.0 / +0.65 / +1.25 m).
    for z_gauge in [-10.2_f32, 10.2] {
        model.block(at(17.88, 0.65, z_gauge), Vec3::new(0.14, 3.9, 1.24), INK);
        model.block(
            at(17.85, LAND - 0.14, z_gauge),
            Vec3::new(0.18, 0.22, 1.32),
            CREAM,
        );
        for (mark_y, stripe_color) in [
            (SEA_LEVEL, Vec3::new(0.92, 0.96, 0.98)),
            (0.0, CREAM),
            (LOWER_PIER_Y, AMBER),
            (water_level(1.0), RED),
            (2.0, Vec3::new(0.24, 0.78, 0.58)),
        ] {
            model.block(
                at(17.80, mark_y, z_gauge),
                Vec3::new(0.10, 0.18, 1.08),
                stripe_color,
            );
        }
    }
    // Dedicated freestanding channel tide-gauge piling with low/mid/high/surge marks & beacon cap.
    {
        let gx = 14.2_f32;
        let gz = 9.6_f32;
        model.round(at(gx, 0.45, gz), Vec3::new(0.62, 5.5, 0.62), INK);
        model.block(at(gx, 0.65, gz), Vec3::new(0.72, 3.8, 0.24), INK);
        for (mark_y, stripe_color) in [
            (SEA_LEVEL, Vec3::new(0.92, 0.96, 0.98)),
            (0.0, CREAM),
            (LOWER_PIER_Y, AMBER),
            (water_level(1.0), RED),
            (2.10, Vec3::new(0.24, 0.78, 0.58)),
        ] {
            model.block(
                at(gx, mark_y, gz),
                Vec3::new(0.84, 0.19, 0.34),
                stripe_color,
            );
        }
        model.round(at(gx, 3.24, gz), Vec3::new(0.84, 0.16, 0.84), CREAM);
        model.window(at(gx, 3.55, gz), Vec3::new(0.42, 0.48, 0.42));
        model.round(at(gx, 3.86, gz), Vec3::new(0.76, 0.12, 0.76), RED);
    }
    // Paved bridge approach staging plazas (|x| = 23.3..29.1, |z| = 1.2..5.6) behind the crossing gates.
    for z_sign in [-1.0_f32, 1.0] {
        model.block(
            at(26.2, LAND + 0.02, z_sign * 3.4),
            Vec3::new(5.8, 0.08, 4.4),
            Vec3::new(0.56, 0.50, 0.42),
        );
        // Sloped concrete pedestrian approach ramp connecting dry quay (x = 22.8, LAND) to bridge deck (x = 18.0, BRIDGE_DECK_TOP).
        let ramp_rise = BRIDGE_DECK_TOP - LAND;
        let ramp_run = 4.8_f32;
        let ramp_len = ramp_rise.hypot(ramp_run);
        let ramp_angle = (ramp_rise / ramp_run).atan();
        let ramp_rot = Quat::from_rotation_z(-side * ramp_angle);
        model.rotated(
            at(20.4, (LAND + BRIDGE_DECK_TOP) * 0.5 - 0.12, z_sign * 1.92),
            Vec3::new(ramp_len, 0.24, 1.18),
            STEEL * 0.88,
            ramp_rot,
        );
        // Outer ramp safety handrail keeping the pedestrian ramp corridor visually crisp.
        model.rotated(
            at(20.4, (LAND + BRIDGE_DECK_TOP) * 0.5 + 0.48, z_sign * 2.46),
            Vec3::new(ramp_len, 0.10, 0.08),
            RED,
            ramp_rot,
        );
    }
    // Lower wooden tidal boat piers (deck top at LOWER_PIER_Y = 0.65 m) with stone steps
    // cleanly framed inside the seawall openings (|z| = 14.8..19.2).
    for z in [-17.0_f32, 17.0] {
        // Leave the northwest stern and the full swing of the ramp clear at low tide.
        let berth = side < 0. && z < 0.;
        let boards = if berth { 14 } else { 20 };
        for i in 0..boards {
            model.block(
                at(17.8 - i as f32 * 0.4, LOWER_PIER_Y - 0.10, z),
                Vec3::new(0.38, 0.20, 3.9),
                WOOD * (0.8 + 0.1 * (i % 3) as f32),
            );
        }
        let outer_pile = if berth { 12.8 } else { 10.4 };
        for x in [outer_pile, 14.5, 17.6] {
            for dz in [-1.8, 1.8] {
                if berth && dz < 0. {
                    continue;
                }
                model.round(at(x, -0.5, z + dz), Vec3::new(0.48, 4.1, 0.48), WOOD * 0.4);
                model.round(at(x, 1.58, z + dz), Vec3::new(0.5, 0.20, 0.5), CREAM);
            }
        }
        // Stone foreshore staircase descending along X inside the seawall opening to the pier.
        for step in 0..6 {
            let t = step as f32 / 5.0;
            let step_top = LAND - t * (LAND - LOWER_PIER_Y);
            let step_x = 18.7 - t * 2.3;
            let step_z = z - z.signum() * 1.05;
            model.block(
                at(step_x, step_top - 0.18, step_z),
                Vec3::new(0.54, 0.36, 1.55),
                stone * 1.55,
            );
        }
        // A paved footpath, shipping crates and lamps tie each pier to the village.
        for i in 0..14 {
            model.block(
                at(22.4 + i as f32 * 1.63, LAND + 0.02, z.signum() * 8.0),
                Vec3::new(1.57, 0.08, 2.2),
                Vec3::new(0.65, 0.52, 0.33),
            );
        }
        for i in 0..5 {
            model.block(
                at(23.0, LAND + 0.03, z.signum() * (10.0 + 1.65 * i as f32)),
                Vec3::new(2.0, 0.1, 1.6),
                Vec3::new(0.65, 0.52, 0.33),
            );
        }
        // Low tidal crates on the lower pier (splashed at storm surge) + dry crates on upper quay.
        for (x, y) in [(14.8, LOWER_PIER_Y + 0.45), (16.4, LOWER_PIER_Y + 0.45)] {
            let p = at(x, y, z + 0.74);
            model.block(p, Vec3::splat(0.9), WOOD);
            for dx in [-0.30, 0.30] {
                model.block(p + Vec3::X * dx, Vec3::new(0.08, 0.92, 0.92), INK);
            }
        }
        for x in [19.4, 20.9] {
            let p = at(x, LAND + 0.65, z + 0.74);
            model.block(p, Vec3::splat(1.3), WOOD);
            for dx in [-0.43, 0.43] {
                model.block(p + Vec3::X * dx, Vec3::new(0.1, 1.32, 1.32), INK);
            }
        }
        for dz in [-4.0, 4.0] {
            let p = at(19.3, LAND, z + dz);
            model.round(p + Vec3::Y * 1.34, Vec3::new(0.17, 2.7, 0.17), INK);
            model.window(p + Vec3::Y * 2.91, Vec3::new(0.52, 0.75, 0.52));
            model.round(p + Vec3::Y * 3.35, Vec3::new(0.9, 0.15, 0.9), INK);
        }
    }
    let rail_embankment_h = (BRIDGE_DECK_TOP - LAND) + 0.36;
    stonework.foundations.push(piece(
        at(49.0, BRIDGE_DECK_TOP - rail_embankment_h * 0.5, 0.0),
        Vec3::new(62.0, rail_embankment_h, 5.0),
        stone,
        Quat::IDENTITY,
    ));
    model.rails(at(49.0, BRIDGE_Y, 0.0), 62.0);
    evacuation_station(model, side);
    // Group rough breakwater stones along the exposed headland.
    for i in 0..32 {
        let a = i as f32 * 0.09 + 0.14;
        let d = 1.6 + (i * 17 % 9) as f32 * 0.27;
        let p = at(49.0 + 27.0 * a.cos(), 1.05, 26.0 + 17.0 * a.sin());
        stonework.rocks.push(piece(
            p,
            Vec3::new(d, d * 0.92, d * 1.26),
            stone * (1.0 + d * 0.28),
            Quat::from_rotation_y(a),
        ));
    }
    for (x, z, w, h, roof) in [
        (33.0, -13.0, 10.0, 5.0, RED),
        (49.0, -17.0, 14.0, 7.0, INK),
        (65.0, -11.0, 9.0, 5.0, WOOD),
        (54.0, 14.0, 13.0, 6.0, RED),
        (70.0, 18.0, 9.0, 4.5, INK),
        (45.0, 26.0, 10.0, 4.0, WOOD),
    ] {
        cottage(model, at(x, LAND, z + side * (x % 3.0)), w, h, roof);
    }
    for (i, (x, z)) in [
        (39.0, -30.0),
        (52.0, -33.0),
        (71.0, -24.0),
        (76.0, 7.0),
        (62.0, 27.0),
        (43.0, 35.0),
        (34.0, if side < 0.0 { 28.0 } else { 12.0 }),
        (88.0, -55.0),
        (82.0, 37.0),
    ]
    .into_iter()
    .enumerate()
    {
        let base = at(x, LAND + if z < -48.0 { 1.4 } else { 0.0 }, z);
        for j in 0..6 {
            let angle = j as f32 * 2.4 + i as f32;
            let p = base + Vec3::new(angle.cos(), 0.0, angle.sin()) * (j as f32 * 1.38);
            tree(
                model,
                p,
                5.4 + ((i * 5 + j * 3) % 7) as f32,
                (i + j) % 3 == 0,
            );
        }
    }
}

fn evacuation_station(model: &mut Model, side: f32) {
    // Raised coastal evacuation platform beside the railway (x = ±50, z = +4.8).
    let base = Vec3::new(side * 50.0, LAND, 4.8);
    let plat_h = 0.96;
    let plat_top = LAND + plat_h;
    model.block(
        base + Vec3::Y * (plat_h * 0.5),
        Vec3::new(22.0, plat_h, 4.4),
        STEEL * 0.85,
    );
    // High-visibility safety stripe along the trackside platform edge.
    model.block(
        Vec3::new(base.x, plat_top + 0.03, 2.82),
        Vec3::new(21.8, 0.06, 0.34),
        AMBER,
    );
    // Access steps at both ends of the platform.
    for end in [-1.0_f32, 1.0] {
        for s in 0..3 {
            let h = plat_h * (3 - s) as f32 / 3.0;
            model.block(
                Vec3::new(
                    base.x + end * (11.35 + s as f32 * 0.55),
                    LAND + h * 0.5,
                    4.8,
                ),
                Vec3::new(0.55, h, 3.6),
                STEEL * 0.78,
            );
        }
    }
    // Canopy support columns, timber rafters, and pitched shelter roof.
    for dx in [-8.4_f32, -2.8, 2.8, 8.4] {
        for dz in [-1.25_f32, 1.45] {
            model.round(
                Vec3::new(base.x + dx, plat_top + 1.75, base.z + dz),
                Vec3::new(0.24, 3.5, 0.24),
                RED,
            );
        }
        // Transverse roof beam.
        model.block(
            Vec3::new(base.x + dx, plat_top + 3.48, base.z + 0.1),
            Vec3::new(0.22, 0.24, 3.5),
            INK,
        );
    }
    for slope in [-1.0_f32, 1.0] {
        model.rotated(
            Vec3::new(base.x, plat_top + 3.88, base.z + 0.1 + slope * 1.12),
            Vec3::new(20.6, 0.22, 2.55),
            if slope < 0.0 { RED } else { INK },
            Quat::from_rotation_x(slope * 0.24),
        );
    }
    model.block(
        Vec3::new(base.x, plat_top + 4.18, base.z + 0.1),
        Vec3::new(20.8, 0.22, 0.42),
        CREAM,
    );
    // Back windbreak shelter wall with warm lit station signboards.
    model.block(
        Vec3::new(base.x, plat_top + 1.25, base.z + 1.95),
        Vec3::new(18.0, 2.5, 0.22),
        CREAM * 0.92,
    );
    model.block(
        Vec3::new(base.x, plat_top + 0.42, base.z + 1.95),
        Vec3::new(18.2, 0.84, 0.28),
        WOOD * 0.72,
    );
    for dx in [-4.5_f32, 4.5] {
        model.block(
            Vec3::new(base.x + dx, plat_top + 2.05, base.z + 1.80),
            Vec3::new(3.4, 0.72, 0.14),
            INK,
        );
        model.window(
            Vec3::new(base.x + dx, plat_top + 2.05, base.z + 1.71),
            Vec3::new(3.0, 0.48, 0.08),
        );
    }
    // Warm hanging platform lamps under the canopy + waiting shelter benches.
    for dx in [-6.0_f32, -2.0, 2.0, 6.0] {
        model.round(
            Vec3::new(base.x + dx, plat_top + 3.16, base.z),
            Vec3::new(0.08, 0.56, 0.08),
            INK,
        );
        model.window(
            Vec3::new(base.x + dx, plat_top + 2.82, base.z),
            Vec3::new(0.46, 0.34, 0.46),
        );
        // Waiting bench facing the rails.
        model.block(
            Vec3::new(base.x + dx, plat_top + 0.44, base.z + 1.15),
            Vec3::new(2.2, 0.12, 0.62),
            WOOD,
        );
        model.block(
            Vec3::new(base.x + dx, plat_top + 0.80, base.z + 1.44),
            Vec3::new(2.2, 0.46, 0.10),
            WOOD * 0.88,
        );
        for leg in [-0.85_f32, 0.85] {
            model.block(
                Vec3::new(base.x + dx + leg, plat_top + 0.22, base.z + 1.15),
                Vec3::new(0.12, 0.44, 0.54),
                INK,
            );
        }
    }
    // Tall platform-end warm emergency beacon lamps.
    for dx in [-10.0_f32, 10.0] {
        let post = Vec3::new(base.x + dx, plat_top, base.z - 1.35);
        model.round(post + Vec3::Y * 1.5, Vec3::new(0.16, 3.0, 0.16), INK);
        model.window(post + Vec3::Y * 3.15, Vec3::new(0.48, 0.62, 0.48));
        model.round(post + Vec3::Y * 3.52, Vec3::new(0.80, 0.14, 0.80), INK);
    }
}

fn cottage(model: &mut Model, base: Vec3, width: f32, height: f32, roof: Vec3) {
    model.block(
        base + Vec3::Y * height * 0.5,
        Vec3::new(width, height, 7.0),
        CREAM,
    );
    model.block(
        base + Vec3::Y * 0.48,
        Vec3::new(width + 0.3, 1.0, 7.3),
        WOOD * 0.65,
    );
    for side in [-1.0, 1.0] {
        model.rotated(
            base + Vec3::new(0.0, height + 0.9, side * 2.1),
            Vec3::new(width + 1.6, 0.48, 5.0),
            roof,
            Quat::from_rotation_x(side * 0.53),
        );
        for i in -1..=1 {
            let p = base + Vec3::new(width * 0.3 * i as f32, height * 0.55, side * 3.53);
            model.block(p, Vec3::new(2.35, 2.05, 0.22), INK);
            for dx in [-0.49, 0.49] {
                model.window(
                    p + Vec3::new(dx, 0.0, side * 0.12),
                    Vec3::new(0.84, 1.6, 0.1),
                );
            }
        }
        model.window(
            base + Vec3::new(side * width * 0.5, height * 0.55, 0.0),
            Vec3::new(0.13, 1.54, 2.6),
        );
    }
    for i in 0..5 {
        model.block(
            base + Vec3::Y * (height + 0.21 + i as f32 * 0.43),
            Vec3::new(width, 0.45, 5.86 - i as f32 * 1.43),
            WOOD,
        );
    }
    model.block(
        base + Vec3::Y * (height + 2.25),
        Vec3::new(width + 1.85, 0.46, 0.65),
        roof * 0.7,
    );
    model.block(
        base + Vec3::new(width * 0.28, height + 2.0, -1.6),
        Vec3::new(1.0, 3.4, 1.0),
        INK,
    );
}

fn tree(model: &mut Model, p: Vec3, h: f32, cherry: bool) {
    model.round(
        p + Vec3::Y * h * 0.31,
        Vec3::new(0.55, h * 0.65, 0.55),
        WOOD * 0.38,
    );
    for i in 0..3 {
        let t = i as f32;
        if cherry {
            let center = p + Vec3::new((t - 1.0) * 1.6, h * 0.6 + (t % 2.0) * 1.55, t - 1.0);
            model.faceted.push(piece(
                center,
                Vec3::new(4.8, 4.0, 4.8),
                Vec3::new(1.0, 0.35 + 0.09 * t, 0.4 + 0.08 * t),
                Quat::IDENTITY,
            ));
        } else {
            let d = h * (0.63 - t * 0.105);
            model.cones.push(piece(
                p + Vec3::Y * h * (0.42 + 0.18 * t),
                Vec3::new(d, h * 0.54, d),
                Vec3::new(0.04, 0.22, 0.128) * (0.75 + t * 0.33),
                Quat::IDENTITY,
            ));
        }
    }
}

fn lighthouse(world: &mut World, model: &mut Model) -> DemoResult {
    let base = Vec3::new(-33.0, LAND, -23.0);
    let at = |h| base + Vec3::Y * h;
    for i in 0..5 {
        let diameter = 5.4 - i as f32 * 0.48;
        model.round(
            at(1.6 + i as f32 * 3.2),
            Vec3::new(diameter, 3.2, diameter),
            if i % 2 == 0 { CREAM } else { RED },
        );
    }
    model.round(at(16.2), Vec3::new(5.5, 0.5, 5.5), INK);
    model.round(at(19.5), Vec3::new(4.6, 0.42, 4.6), INK);
    model.cones.push(piece(
        at(20.6),
        Vec3::new(4.8, 2.0, 4.8),
        RED,
        Quat::IDENTITY,
    ));
    for dx in [-1.4, 1.4] {
        for dz in [-1.4, 1.4] {
            model.block(
                at(18.0) + Vec3::new(dx, 0.0, dz),
                Vec3::new(0.22, 3.0, 0.22),
                INK,
            );
        }
    }
    world.spawn((
        Name::new("Lighthouse lantern"),
        Transform::from_translation(at(17.9)),
        Mesh3d::from_mesh(geometry::cylinder(1.55, 2.9, 16)?),
        StandardMaterial::from_color(Color::WHITE).emissive(Vec3::new(8.0, 3.8, 0.55)),
        PointLight {
            color: Color::rgb(1.0, 0.48, 0.12),
            intensity: 22.0,
            range: 12.0,
            ..Default::default()
        },
    ));
    Ok(())
}

fn spawn_rain(world: &mut World) -> DemoResult<Entity> {
    // Stagger the streaks over the harbor in one wind-slanted instance batch.
    let drops = (0..600)
        .map(|i| {
            let p = Vec3::new(
                (i * 137 % 1201) as f32 * 0.1 - 60.0,
                (i * 53 % 347) as f32 * 0.1,
                (i * 97 % 773) as f32 * 0.1 - 36.0,
            );
            piece(
                p,
                Vec3::new(0.031, 0.72, 0.031),
                Vec3::ONE,
                Quat::from_rotation_z(0.42),
            )
        })
        .collect::<Vec<_>>();
    Ok(world
        .spawn((
            Name::new("Windblown rain"),
            Visibility::Hidden,
            NotShadowCaster,
            MultiMesh3d::from_mesh(
                geometry::cuboid(Vec3::ONE)?,
                MultiMesh3dInstances::new(drops)?,
            ),
            StandardMaterial::unlit(Color::rgb(0.51, 0.64, 0.72)),
        ))
        .id())
}

pub fn water_level(phase: f32) -> f32 {
    SEA_LEVEL + MAX_TIDE_RISE * phase * phase
}

pub fn wave_amplitude(phase: f32) -> f32 {
    BASE_WAVE_AMPLITUDE + STORM_WAVE_AMPLITUDE_GAIN * phase
}

pub fn update_weather(world: &mut World, seconds: f32) {
    let phase = (seconds / 720.0).clamp(0.0, 1.0);
    let handles = *world.resource::<TideportWorld>();
    let raining = seconds >= 300.0;
    if world.resource::<HarborPaint>().raining != raining {
        world.resource_scope(|world, mut paint: Mut<HarborPaint>| {
            paint.raining = raining;
            let finish = if raining { &paint.wet } else { &paint.dry };
            for &entity in &paint.batches {
                if let Some(mut material) = world.get_mut::<StandardMaterial>(entity) {
                    *material = finish.clone();
                }
            }
        });
        if let Some(mut visibility) = world.get_mut::<Visibility>(handles.rain) {
            *visibility = if raining {
                Visibility::Visible
            } else {
                Visibility::Hidden
            };
        }
    }
    if raining && let Some(mut rain) = world.get_mut::<Transform>(handles.rain) {
        rain.translation = Vec3::new(0.45, -1.0, 0.0) * (seconds * 18.0 % 7.0);
    }
    let level = water_level(phase);
    if let Some(mut pose) = world.get_mut::<Transform>(handles.water) {
        pose.translation.y = level;
    }
    if let Some(mut rig) = world.get_mut::<WaterPlanarReflectionRig3d>(handles.reflection_rig) {
        rig.plane_origin.y = level;
    }
    if let Some(mut water) = world.get_mut::<Water3d>(handles.water) {
        water.wave_amplitude = wave_amplitude(phase);
        water.deep_color = Color::rgb(0.010, 0.095 - 0.068 * phase, 0.145 - 0.072 * phase);
        water.shallow_color = Color::rgb(
            0.075 - 0.025 * phase,
            0.48 - 0.14 * phase,
            0.39 - 0.09 * phase,
        );
        water.wave_frequency = 0.78 + 0.42 * phase;
        water.roughness = 0.14 + 0.10 * phase;
    }
    if let Some(mut wind) = world.get_mut::<WorldWind3d>(handles.wind) {
        wind.speed = 7.0 + 27.0 * phase;
        wind.gust_strength = 0.18 + 0.74 * phase;
    }
    if let Some(mut clouds) = world.get_mut::<VolumetricClouds3d>(handles.clouds) {
        clouds.coverage = 0.34 + 0.56 * phase;
        clouds.density = 0.012 + 0.028 * phase;
    }
    if let Some(mut sky) = world.get_mut::<AtmosphericSky3d>(handles.sky) {
        // The storm develops over twelve minutes. Update the lighting probe inputs
        // once per simulated second while wind, waves and clouds move continuously.
        let phase = (seconds.floor() / 720.0).clamp(0.0, 1.0);
        sky.sun_intensity = 8.4 - 5.2 * phase;
        sky.turbidity = 1.0 + 4.2 * phase;
        sky.horizon_haze = 0.18 + 0.44 * phase;
        sky.cirrus_coverage = 0.24 + 0.64 * phase;
    }
}
