use std::f32::consts::FRAC_PI_2;

use nara::prelude::*;

use crate::{
    DemoResult,
    sim_lod::{RESIDENT_COUNT, ResidentRecord, TIER_LIVE},
    simulation::{BRIDGE_ENTRY_X, TideportSimulation, resident_heading},
    world::{
        AMBER, BRIDGE_DECK_TOP, BRIDGE_Y, CHANNEL_LEFT, CHANNEL_RIGHT, CREAM, INK, LAND, Model,
        RAIL_SPLINE_Y, RED, STEEL, TideportCamera, TideportWorld, harbor_water_sampler,
    },
};

#[derive(Clone, Copy, Debug)]
pub struct MooredBoatSpec {
    pub entity: Entity,
    pub anchor_xz: Vec2,
    pub yaw: f32,
    pub half_length: f32,
    pub half_beam: f32,
    pub draft: f32,
    pub phase_seed: f32,
}

#[derive(Clone, Copy, Debug)]
pub struct ChannelBuoySpec {
    pub entity: Entity,
    pub anchor_xz: Vec2,
    pub phase_seed: f32,
}

#[derive(Resource, Clone)]
pub struct TransitRoutes {
    pub train: Spline3d,
    pub ferry: Spline3d,
}

#[derive(Resource, Clone, Copy, Debug)]
pub struct SceneVisuals {
    pub bridge: [Entity; 2],
    pub signals: [[Entity; 2]; 2],
    pub gates: [Entity; 4],
    pub gate_beacons: [Entity; 4],
    pub train: [Entity; 3],
    pub ferry: Entity,
    pub moored_boats: [MooredBoatSpec; 3],
    pub channel_buoys: [ChannelBuoySpec; 4],
    pub residents: Entity,
    pub resident_heads: Entity,
    pub resident_packs: Entity,
}

#[derive(Resource)]
struct SignalLights([StandardMaterial; 3]);

const CAR_SPACING: f32 = 9.2;
const LIFT_ANGLE: f32 = 1.23;

fn leaf(world: &mut World, direction: f32) -> DemoResult<Entity> {
    // Local origin is the trunnion. All deck fittings rotate with it.
    let mut deck = Model::default();
    let center = Vec3::X * (9.0 * direction);
    deck.block(center, Vec3::new(18.0, 0.65, 5.0), INK);
    deck.rails(center, 18.0);
    // Dedicated pedestrian walkway strips & guardrails flanking the train rails.
    for z_sign in [-1.0_f32, 1.0] {
        deck.block(
            center + Vec3::new(0.0, 0.365, z_sign * 1.92),
            Vec3::new(18.0, 0.08, 0.82),
            STEEL * 0.96,
        );
        deck.block(
            center + Vec3::new(0.0, 0.64, z_sign * 1.48),
            Vec3::new(18.0, 0.12, 0.08),
            CREAM * 0.85,
        );
    }
    for z in [-2.4, 2.4] {
        for y in [0.0, 1.65] {
            deck.block(
                center + Vec3::new(0.0, y, z),
                Vec3::new(18.0, 0.32, 0.3),
                RED,
            );
        }
        for i in 0..10 {
            let angle = if i % 2 == 0 { 0.74 } else { -0.74 };
            deck.rotated(
                Vec3::new(direction * (0.9 + 1.8 * i as f32), 0.82, z),
                Vec3::new(2.41, 0.21, 0.22),
                RED,
                Quat::from_rotation_z(direction * angle),
            );
        }
    }
    deck.spawn(
        world,
        if direction > 0.0 {
            "West bascule"
        } else {
            "East bascule"
        },
    )
}

fn towers(world: &mut World) -> DemoResult<[[Entity; 2]; 2]> {
    let mut towers = Model::default();
    let mut signals = [[Entity::PLACEHOLDER; 2]; 2];
    let lens = geometry::sphere(0.64, 12, 8)?;
    for (bank, x) in [CHANNEL_LEFT, CHANNEL_RIGHT].into_iter().enumerate() {
        for (lane, z) in [-3.6, 3.6].into_iter().enumerate() {
            let at = |y| Vec3::new(x + x.signum() * 1.4, y, z);
            towers.block(at(6.55), Vec3::new(1.9, 8.5, 1.9), RED);
            for h in [BRIDGE_Y + 0.10, 9.45] {
                towers.block(at(h), Vec3::new(2.45, 0.7, 2.45), CREAM);
            }
            towers.block(at(10.95), Vec3::new(3.1, 1.45, 2.6), INK);
            towers.block(at(11.75), Vec3::new(3.2, 0.22, 2.7), STEEL);
            signals[bank][lane] = world
                .spawn((
                    Transform::from_translation(at(12.56)),
                    Mesh3d::from_mesh(lens.clone()),
                    StandardMaterial::default(),
                ))
                .id();
        }
    }
    towers.spawn(world, "Counterweight towers")?;
    world.insert_resource(SignalLights(
        [
            Vec3::new(4.0, 0.01, 0.005),
            Vec3::new(4.0, 1.4, 0.01),
            Vec3::new(0.005, 3.3, 0.58),
        ]
        .map(|rgb| StandardMaterial::from_color(Color::rgb(0.04, 0.04, 0.04)).emissive(rgb)),
    ));
    Ok(signals)
}

fn crossing_gates(world: &mut World) -> DemoResult<([Entity; 4], [Entity; 4])> {
    let mut posts = Model::default();
    let mut gates = [Entity::PLACEHOLDER; 4];
    let mut beacons = [Entity::PLACEHOLDER; 4];
    let beacon_mesh = geometry::sphere(0.24, 10, 8)?;
    let placements = [
        (-BRIDGE_ENTRY_X, -2.68_f32),
        (-BRIDGE_ENTRY_X, 2.68_f32),
        (BRIDGE_ENTRY_X, -2.68_f32),
        (BRIDGE_ENTRY_X, 2.68_f32),
    ];
    for (idx, (x, z)) in placements.into_iter().enumerate() {
        let base = Vec3::new(x, LAND, z);
        let z_sign = z.signum();
        // Gate pedestal, warning post, and crossbuck accent.
        posts.block(base + Vec3::Y * 0.45, Vec3::new(0.55, 0.90, 0.55), INK);
        posts.round(base + Vec3::Y * 1.45, Vec3::new(0.16, 2.2, 0.16), CREAM);
        posts.block(base + Vec3::Y * 1.95, Vec3::new(0.14, 0.24, 0.62), RED);
        posts.block(base + Vec3::Y * 2.35, Vec3::new(0.36, 0.18, 0.36), INK);

        // Animated striped barrier arm pivoted on the post, reaching across the ±1.85 walkway.
        let mut arm = Model::default();
        for seg in 0..5 {
            let offset_z = -z_sign * (0.20 + seg as f32 * 0.34);
            arm.block(
                Vec3::new(0.0, 0.0, offset_z),
                Vec3::new(0.11, 0.14, 0.33),
                if seg % 2 == 0 { RED } else { CREAM },
            );
        }
        arm.block(
            Vec3::new(0.0, 0.0, z_sign * 0.32),
            Vec3::new(0.18, 0.22, 0.28),
            AMBER,
        );
        let gate_entity = arm.spawn(world, "Bridge crossing gate arm")?;
        if let Some(mut pose) = world.get_mut::<Transform>(gate_entity) {
            pose.translation = base + Vec3::Y * 1.15;
        }
        gates[idx] = gate_entity;

        beacons[idx] = world
            .spawn((
                Name::new("Bridge gate warning beacon"),
                Transform::from_translation(base + Vec3::Y * 2.60),
                Mesh3d::from_mesh(beacon_mesh.clone()),
                StandardMaterial::default(),
            ))
            .id();
    }
    posts.spawn(world, "Bridge crossing gate posts")?;
    Ok((gates, beacons))
}

fn train_car(world: &mut World, engine: bool) -> DemoResult<Entity> {
    let mut car = Model::default();
    car.block(Vec3::Y * 0.68, Vec3::new(8.8, 0.42, 2.95), INK);
    car.block(Vec3::Y * 1.39, Vec3::new(8.66, 1.06, 2.92), RED);
    car.block(Vec3::Y * 2.60, Vec3::new(8.65, 1.38, 2.9), CREAM);
    car.block(
        Vec3::Y * 3.38,
        Vec3::new(8.9, 0.32, 3.08),
        if engine { RED } else { INK },
    );
    car.block(Vec3::Y * 3.65, Vec3::new(6.8, 0.23, 2.5), STEEL);
    // Couplers at front/rear underframe.
    for end in [-4.56_f32, 4.56] {
        car.block(Vec3::new(end, 0.62, 0.0), Vec3::new(0.42, 0.22, 0.55), INK);
    }
    for z in [-1.47, 1.47] {
        for x in [-3.25, -1.63, 0.0, 1.63, 3.25] {
            car.window(Vec3::new(x, 2.64, z), Vec3::new(1.13, 0.87, 0.08));
        }
        // Wheel bogie sideframes.
        for x in [-2.9, 2.9] {
            car.block(
                Vec3::new(x, 0.44, z * 0.82),
                Vec3::new(2.05, 0.40, 0.24),
                INK,
            );
            car.block(
                Vec3::new(x, 0.44, z * 0.90),
                Vec3::new(0.55, 0.26, 0.14),
                STEEL * 0.78,
            );
        }
    }
    // Horizontal steel wheelsets resting flush on the rails at z = ±1.0, y = 0.0..0.68.
    let wheel_rot = Quat::from_rotation_x(FRAC_PI_2);
    for x in [-3.45_f32, -2.35, 2.35, 3.45] {
        car.rotated_round(
            Vec3::new(x, 0.34, 0.0),
            Vec3::new(0.14, 2.18, 0.14),
            INK,
            wheel_rot,
        );
        for z in [-1.0_f32, 1.0] {
            car.rotated_round(
                Vec3::new(x, 0.34, z),
                Vec3::new(0.68, 0.16, 0.68),
                STEEL * 0.85,
                wheel_rot,
            );
            car.rotated_round(
                Vec3::new(x, 0.34, z + z.signum() * 0.08),
                Vec3::new(0.28, 0.08, 0.28),
                INK,
                wheel_rot,
            );
        }
    }
    if engine {
        // Cab windshield & brow visor.
        car.block(Vec3::new(4.34, 2.63, 0.0), Vec3::new(0.08, 1.05, 2.5), INK);
        car.block(Vec3::new(4.46, 3.30, 0.0), Vec3::new(0.38, 0.12, 2.86), RED);
        // Glowing upper headlamp + twin lower headlights with subtle warm beam accent.
        car.block(Vec3::new(4.28, 3.74, 0.0), Vec3::new(0.54, 0.34, 0.56), INK);
        car.window(Vec3::new(4.56, 3.74, 0.0), Vec3::new(0.14, 0.24, 0.38));
        for z in [-1.0, 1.0] {
            car.block(Vec3::new(4.34, 1.48, z), Vec3::new(0.24, 0.54, 0.58), INK);
            car.window(Vec3::new(4.47, 1.48, z), Vec3::new(0.14, 0.40, 0.44));
        }
        // Front cowcatcher wedge & snowplow guard.
        for side in [-1.0_f32, 1.0] {
            car.rotated(
                Vec3::new(4.74, 0.36, side * 0.62),
                Vec3::new(0.86, 0.52, 0.14),
                INK,
                Quat::from_rotation_y(side * 0.48) * Quat::from_rotation_z(-0.22),
            );
        }
        car.block(
            Vec3::new(4.56, 0.16, 0.0),
            Vec3::new(0.62, 0.12, 2.40),
            STEEL * 0.72,
        );
        // Roof diamond pantograph with insulators and carbon collector bow.
        for dx in [-1.95_f32, -0.85] {
            for dz in [-0.65_f32, 0.65] {
                car.round(Vec3::new(dx, 3.84, dz), Vec3::new(0.16, 0.22, 0.16), CREAM);
            }
        }
        car.block(
            Vec3::new(-1.40, 3.96, 0.0),
            Vec3::new(1.25, 0.09, 1.45),
            INK,
        );
        for side in [-1.0_f32, 1.0] {
            car.rotated(
                Vec3::new(-1.82, 4.30, side * 0.55),
                Vec3::new(0.95, 0.08, 0.08),
                STEEL,
                Quat::from_rotation_z(0.68),
            );
            car.rotated(
                Vec3::new(-0.98, 4.30, side * 0.55),
                Vec3::new(0.95, 0.08, 0.08),
                STEEL,
                Quat::from_rotation_z(-0.68),
            );
            car.rotated(
                Vec3::new(-1.82, 4.86, side * 0.55),
                Vec3::new(0.95, 0.07, 0.07),
                STEEL,
                Quat::from_rotation_z(-0.68),
            );
            car.rotated(
                Vec3::new(-0.98, 4.86, side * 0.55),
                Vec3::new(0.95, 0.07, 0.07),
                STEEL,
                Quat::from_rotation_z(0.68),
            );
        }
        car.block(
            Vec3::new(-1.40, 5.14, 0.0),
            Vec3::new(0.24, 0.08, 1.95),
            AMBER,
        );
    } else {
        // Rooftop coach ventilation cowls.
        for x in [-2.3_f32, 0.0, 2.3] {
            car.block(
                Vec3::new(x, 3.86, 0.0),
                Vec3::new(1.15, 0.20, 1.20),
                STEEL * 0.84,
            );
        }
    }
    car.spawn(
        world,
        if engine {
            "Last train"
        } else {
            "Passenger coach"
        },
    )
}

fn passenger_ferry(world: &mut World) -> DemoResult<Entity> {
    let mut ship = Model::default();
    for (y, h, len, width, color) in [
        (-0.18, 1.9, 15.0, 5.0, RED),
        (1.2, 1.6, 16.2, 5.85, INK),
        (2.11, 0.32, 16.6, 6.22, CREAM),
    ] {
        ship.block(Vec3::Y * y, Vec3::new(len - width, h, width), color);
        for sign in [-1.0, 1.0] {
            ship.round(
                Vec3::new(sign * (len - width) * 0.5, y, 0.0),
                Vec3::new(width, h, width),
                color,
            );
        }
    }
    ship.block(Vec3::Y * 3.4, Vec3::new(10.4, 2.3, 4.92), Vec3::ONE);
    ship.block(Vec3::Y * 4.62, Vec3::new(11.2, 0.34, 5.44), RED);
    ship.block(
        Vec3::new(2.6, 5.59, 0.0),
        Vec3::new(3.8, 1.7, 4.1),
        Vec3::ONE,
    );
    ship.block(Vec3::new(4.52, 5.75, 0.0), Vec3::new(0.1, 0.88, 3.82), INK);
    ship.block(Vec3::new(2.6, 6.5, 0.0), Vec3::new(4.4, 0.23, 4.6), INK);
    for sign in [-1.0, 1.0] {
        for i in -2..=2 {
            ship.window(
                Vec3::new(i as f32 * 1.8, 3.49, sign * 2.48),
                Vec3::new(1.35, 1.0, 0.12),
            );
        }
        ship.window(Vec3::new(5.22, 3.5, sign * 1.2), Vec3::new(0.15, 1.0, 1.7));
        ship.block(
            Vec3::new(2.7, 5.75, sign * 2.08),
            Vec3::new(3.25, 0.88, 0.12),
            INK,
        );
    }
    ship.round(Vec3::new(2.6, 8.0, 0.0), Vec3::new(0.13, 3.2, 0.13), CREAM);
    ship.block(Vec3::new(2.6, 9.1, 0.0), Vec3::new(0.17, 0.14, 2.85), INK);
    ship.window(Vec3::new(2.6, 9.7, 0.0), Vec3::splat(0.34));
    for sign in [-1.0, 1.0] {
        for x in [-4.0, -2.0, 0.0, 2.0, 4.0] {
            ship.window(Vec3::new(x, 1.28, sign * 2.94), Vec3::new(0.44, 0.39, 0.09));
        }
        ship.block(
            Vec3::new(6.45, 2.76, sign * 0.94),
            Vec3::new(0.12, 0.14, 1.9),
            CREAM,
        );
        for z in [0.85, 1.8] {
            ship.block(
                Vec3::new(6.45, 2.5, sign * z),
                Vec3::new(0.12, 0.5, 0.12),
                CREAM,
            );
        }
    }
    for (h, color) in [
        (5.25, INK),
        (6.25, RED),
        (7.25, CREAM),
        (8.25, RED),
        (9.25, INK),
    ] {
        ship.round(Vec3::new(-2.1, h, 0.0), Vec3::new(1.94, 1.0, 1.94), color);
    }
    let ferry = ship.spawn(world, "Passenger ferry")?;
    // Water-2B: Unified analytic hull exclusion + 2D SWE Kelvin wake forcing (+X mesh bow -> +FRAC_PI_2 yaw).
    world.entity_mut(ferry).insert(HullProfile3d {
        half_length: 8.1,
        half_beam: 2.9,
        keel_y: -1.1,
        deck_y: 2.1,
        bow_power: 2.2,
        stern_power: 2.4,
        transom_ratio: 0.72,
        wall_inset: 0.22,
        yaw_offset: FRAC_PI_2,
        wake_strength: 1.25,
        propeller_wash: 0.85,
        ..Default::default()
    });
    Ok(ferry)
}

fn moored_harbor_boat(
    world: &mut World,
    hull_color: Vec3,
    cabin_roof: Vec3,
    name: &str,
) -> DemoResult<Entity> {
    let mut boat = Model::default();
    // Tapered hull with dark keel, painted freeboard, and cream gunwale trim.
    for (y, h, len, width, color) in [
        (0.05, 0.42, 4.9, 1.92, INK),
        (0.42, 0.46, 5.2, 2.12, hull_color),
        (0.70, 0.14, 5.4, 2.24, CREAM),
    ] {
        boat.block(Vec3::Y * y, Vec3::new(len - width, h, width), color);
        for sign in [-1.0_f32, 1.0] {
            boat.round(
                Vec3::new(sign * (len - width) * 0.5, y, 0.0),
                Vec3::new(width, h, width),
                color,
            );
        }
    }
    // Recessed wooden deck + cozy maritime wheelhouse with warm cabin windows.
    boat.block(
        Vec3::new(0.0, 0.64, 0.0),
        Vec3::new(3.6, 0.12, 1.80),
        STEEL * 0.65,
    );
    boat.block(
        Vec3::new(-0.45, 1.32, 0.0),
        Vec3::new(1.85, 1.24, 1.48),
        CREAM,
    );
    boat.block(
        Vec3::new(-0.45, 2.00, 0.0),
        Vec3::new(2.08, 0.16, 1.66),
        cabin_roof,
    );
    boat.window(Vec3::new(0.49, 1.44, 0.0), Vec3::new(0.08, 0.52, 1.08));
    for side in [-1.0_f32, 1.0] {
        boat.window(
            Vec3::new(-0.45, 1.44, side * 0.76),
            Vec3::new(1.18, 0.46, 0.08),
        );
    }
    // Short mast, crossbar, warm masthead lantern, and bow bollard.
    boat.round(Vec3::new(0.15, 2.82, 0.0), Vec3::new(0.10, 1.65, 0.10), INK);
    boat.block(
        Vec3::new(0.15, 3.25, 0.0),
        Vec3::new(0.08, 0.08, 1.15),
        CREAM,
    );
    boat.window(Vec3::new(0.15, 3.66, 0.0), Vec3::splat(0.22));
    boat.round(
        Vec3::new(1.95, 0.88, 0.0),
        Vec3::new(0.22, 0.24, 0.22),
        AMBER,
    );
    let boat_entity = boat.spawn(world, name)?;
    // Water-2B: Open-hull interior water exclusion + gentle harbor wake coupling.
    world.entity_mut(boat_entity).insert(HullProfile3d {
        half_length: 2.6,
        half_beam: 1.05,
        keel_y: -0.2,
        deck_y: 0.72,
        bow_power: 2.0,
        stern_power: 2.2,
        transom_ratio: 0.65,
        wall_inset: 0.14,
        yaw_offset: FRAC_PI_2,
        wake_strength: 0.75,
        propeller_wash: 0.35,
        ..Default::default()
    });
    Ok(boat_entity)
}

fn channel_marker_buoy(world: &mut World, body_color: Vec3, name: &str) -> DemoResult<Entity> {
    let mut buoy = Model::default();
    buoy.round(Vec3::new(0.0, 0.06, 0.0), Vec3::new(1.18, 0.52, 1.18), INK);
    buoy.round(
        Vec3::new(0.0, 0.44, 0.0),
        Vec3::new(1.06, 0.56, 1.06),
        body_color,
    );
    buoy.round(
        Vec3::new(0.0, 0.74, 0.0),
        Vec3::new(1.12, 0.12, 1.12),
        CREAM,
    );
    // Tapered daymark tower & warm marine beacon.
    for (dx, dz) in [
        (-0.22_f32, -0.22_f32),
        (0.22, -0.22),
        (-0.22, 0.22),
        (0.22, 0.22),
    ] {
        buoy.block(
            Vec3::new(dx, 1.24, dz),
            Vec3::new(0.08, 0.96, 0.08),
            body_color,
        );
    }
    buoy.round(Vec3::new(0.0, 1.74, 0.0), Vec3::new(0.56, 0.12, 0.56), INK);
    buoy.window(Vec3::new(0.0, 1.98, 0.0), Vec3::new(0.32, 0.36, 0.32));
    buoy.round(
        Vec3::new(0.0, 2.22, 0.0),
        Vec3::new(0.46, 0.10, 0.46),
        body_color,
    );
    buoy.spawn(world, name)
}

pub fn ferry_route() -> DemoResult<Spline3d> {
    Ok(Spline3d::try_catmull_rom(
        [
            Vec3::new(-4., 0., -14.),
            Vec3::new(0., 0., -10.),
            Vec3::ZERO,
            Vec3::new(0., 0., 62.),
        ],
        CatmullRomKind::Chordal,
        false,
    )?)
}

pub fn install_routes(world: &mut World) -> DemoResult {
    let train = Spline3d::try_catmull_rom(
        [
            Vec3::new(-76.0, RAIL_SPLINE_Y, 0.0),
            Vec3::new(76.0, RAIL_SPLINE_Y, 0.0),
        ],
        CatmullRomKind::Chordal,
        false,
    )?;
    let ferry = ferry_route()?;
    world.insert_resource(TransitRoutes { train, ferry });
    // Leave enough approach track for both coaches at time zero.
    world.resource_mut::<TideportSimulation>().train.distance = 2.0 * CAR_SPACING;
    Ok(())
}

pub fn spawn(world: &mut World, _: &TideportWorld) -> DemoResult {
    install_routes(world)?;
    let bridge = [leaf(world, 1.0)?, leaf(world, -1.0)?];
    let signals = towers(world)?;
    let (gates, gate_beacons) = crossing_gates(world)?;
    let train = [
        train_car(world, true)?,
        train_car(world, false)?,
        train_car(world, false)?,
    ];
    let ferry = passenger_ferry(world)?;
    crate::ferry::mount(world)?;
    let moored_boats = [
        MooredBoatSpec {
            entity: moored_harbor_boat(world, RED, INK, "West quay fishing boat")?,
            anchor_xz: Vec2::new(-11.2, 12.6),
            yaw: 0.28,
            half_length: 2.6,
            half_beam: 1.05,
            draft: 0.16,
            phase_seed: 0.0,
        },
        MooredBoatSpec {
            entity: moored_harbor_boat(
                world,
                Vec3::new(0.14, 0.38, 0.56),
                RED,
                "East quay harbor launch",
            )?,
            anchor_xz: Vec2::new(11.6, 12.2),
            yaw: -2.82,
            half_length: 2.8,
            half_beam: 1.12,
            draft: 0.16,
            phase_seed: 1.7,
        },
        MooredBoatSpec {
            entity: moored_harbor_boat(world, AMBER, INK, "North quay harbor tender")?,
            anchor_xz: Vec2::new(11.8, -11.4),
            yaw: 1.92,
            half_length: 2.4,
            half_beam: 0.98,
            draft: 0.15,
            phase_seed: 3.1,
        },
    ];
    let starboard_green = Vec3::new(0.08, 0.54, 0.34);
    let channel_buoys = [
        ChannelBuoySpec {
            entity: channel_marker_buoy(world, RED, "South port channel buoy")?,
            anchor_xz: Vec2::new(-8.2, 19.0),
            phase_seed: 0.5,
        },
        ChannelBuoySpec {
            entity: channel_marker_buoy(world, starboard_green, "South starboard channel buoy")?,
            anchor_xz: Vec2::new(8.2, 19.0),
            phase_seed: 2.1,
        },
        ChannelBuoySpec {
            entity: channel_marker_buoy(world, RED, "North port channel buoy")?,
            anchor_xz: Vec2::new(-8.2, -7.5),
            phase_seed: 3.8,
        },
        ChannelBuoySpec {
            entity: channel_marker_buoy(world, starboard_green, "North starboard channel buoy")?,
            anchor_xz: Vec2::new(8.2, -16.5),
            phase_seed: 5.2,
        },
    ];

    // Stylized 3-part instanced resident silhouettes (raincoat torso, hooded head, emergency pack).
    let torso_mesh = geometry::lathe(
        &[
            Vec2::new(0.0, 0.0),
            Vec2::new(0.17, 0.0),
            Vec2::new(0.19, 0.24),
            Vec2::new(0.31, 0.30),
            Vec2::new(0.25, 0.68),
            Vec2::new(0.23, 0.98),
            Vec2::new(0.14, 1.10),
            Vec2::new(0.0, 1.12),
        ],
        12,
    )?;
    let head_mesh = geometry::sphere(0.19, 12, 8)?;
    let pack_mesh = geometry::cuboid(Vec3::new(0.22, 0.34, 0.28))?;
    let blank = || MultiMesh3dInstances::new(vec![MultiMesh3dInstance::default(); RESIDENT_COUNT]);
    let residents = world
        .spawn((
            Name::new("512 resident raincoat torsos"),
            MultiMesh3d::from_mesh(torso_mesh, blank()?),
            StandardMaterial::matte(Color::WHITE, 0.56),
        ))
        .id();
    let resident_heads = world
        .spawn((
            Name::new("512 resident rain hoods"),
            MultiMesh3d::from_mesh(head_mesh, blank()?),
            StandardMaterial::matte(Color::WHITE, 0.50),
        ))
        .id();
    let resident_packs = world
        .spawn((
            Name::new("512 resident emergency packs"),
            MultiMesh3d::from_mesh(pack_mesh, blank()?),
            StandardMaterial::matte(Color::WHITE, 0.38),
        ))
        .id();
    world.insert_resource(SceneVisuals {
        bridge,
        signals,
        gates,
        gate_beacons,
        train,
        ferry,
        moored_boats,
        channel_buoys,
        residents,
        resident_heads,
        resident_packs,
    });
    sync(world);
    Ok(())
}

pub fn sync(world: &mut World) {
    let handles = *world.resource::<SceneVisuals>();
    world.resource_scope(|world, state: Mut<TideportSimulation>| {
        let routes = world.resource::<TransitRoutes>();
        let train_poses = [0.0, CAR_SPACING, 2.0 * CAR_SPACING].map(|offset| {
            state
                .train
                .with_distance(state.train.distance.max(2.0 * CAR_SPACING) - offset)
                .sample_pose(&routes.train, Vec3::Y)
        });

        let angle = state.bridge.progress() * LIFT_ANGLE;
        for (entity, x) in handles
            .bridge
            .into_iter()
            .zip([CHANNEL_LEFT, CHANNEL_RIGHT])
        {
            if let Some(mut bridge) = world.get_mut::<Transform>(entity) {
                bridge.rotation = Quat::from_rotation_z(-x.signum() * angle);
                bridge.translation = Vec3::new(x, BRIDGE_Y, 0.0);
            }
        }
        // The rear pair faces rail traffic, the front pair faces the channel.
        let aspects = match state.grant() {
            CorridorGrant::LaneA => [2, 0],
            CorridorGrant::LaneB => [0, 2],
            CorridorGrant::Transitioning => [1, 1],
        };
        for pair in handles.signals {
            for (entity, aspect) in pair.into_iter().zip(aspects) {
                let light = world.resource::<SignalLights>().0[aspect].clone();
                if let Some(mut lens) = world.get_mut::<StandardMaterial>(entity)
                    && *lens != light
                {
                    *lens = light;
                }
            }
        }
        // Animate pedestrian bridge crossing gates & warning beacons at x = ±19.5.
        let (gate_open_angle, beacon_aspect) =
            if state.bridge.policy() == OffMeshLinkPolicy::Open && !state.bridge.target_closed {
                (1.25_f32, 2_usize)
            } else if state.bridge.policy() == OffMeshLinkPolicy::DrainOnly {
                (0.32_f32, 1_usize)
            } else {
                (0.0_f32, 0_usize)
            };
        let beacon_light = world.resource::<SignalLights>().0[beacon_aspect].clone();
        for (idx, (&gate, &beacon)) in handles
            .gates
            .iter()
            .zip(handles.gate_beacons.iter())
            .enumerate()
        {
            let z_sign = if idx.is_multiple_of(2) {
                -1.0_f32
            } else {
                1.0_f32
            };
            if let Some(mut pose) = world.get_mut::<Transform>(gate) {
                pose.rotation = Quat::from_rotation_x(z_sign * gate_open_angle);
            }
            if let Some(mut mat) = world.get_mut::<StandardMaterial>(beacon)
                && *mat != beacon_light
            {
                *mat = beacon_light.clone();
            }
        }
        for (entity, (translation, rotation)) in handles.train.into_iter().zip(train_poses) {
            if let Some(mut train) = world.get_mut::<Transform>(entity) {
                train.translation = translation;
                train.rotation = rotation;
            }
        }
        let harbor_water = world
            .get_resource::<TideportWorld>()
            .and_then(|world_handles| world.get::<Water3d>(world_handles.water))
            .copied()
            .unwrap_or_else(|| WaterPreset3d::CoastalHarbor.water());
        let sampler = harbor_water_sampler(&harbor_water, state.tide_height);
        crate::ferry::sync_pose(world, &state, handles.ferry);
        for boat in handles.moored_boats {
            let sample = sampler
                .sample_hull_plane(
                    boat.anchor_xz,
                    state.sim_seconds,
                    boat.half_length,
                    boat.half_beam,
                    boat.yaw,
                )
                .unwrap_or_else(|| {
                    sampler.sample_or_flat(
                        Vec3::new(boat.anchor_xz.x, 0.0, boat.anchor_xz.y),
                        state.sim_seconds,
                    )
                });
            let current_push = sample.horizontal_velocity().clamp_length_max(2.5) * 0.22;
            let sway_phase = state.sim_seconds * 0.85 + boat.phase_seed;
            let surge = current_push + Vec2::new(sway_phase.cos() * 0.14, sway_phase.sin() * 0.18);
            let up = Vec3::Y.lerp(sample.normal, 0.85).normalize_or(Vec3::Y);
            if let Some(mut pose) = world.get_mut::<Transform>(boat.entity) {
                pose.translation = Vec3::new(
                    boat.anchor_xz.x + surge.x,
                    sample.surface_y as f32 - boat.draft,
                    boat.anchor_xz.y + surge.y,
                );
                pose.rotation = Quat::from_rotation_arc(Vec3::Y, up)
                    * Quat::from_rotation_y(boat.yaw + sway_phase.sin() * 0.045);
            }
        }
        for buoy in handles.channel_buoys {
            let sample = sampler.sample_or_flat(
                Vec3::new(buoy.anchor_xz.x, 0.0, buoy.anchor_xz.y),
                state.sim_seconds,
            );
            let push = sample.horizontal_velocity().clamp_length_max(2.5) * 0.14;
            let sway = state.sim_seconds * 1.15 + buoy.phase_seed;
            let up = Vec3::Y.lerp(sample.normal, 0.90).normalize_or(Vec3::Y);
            if let Some(mut pose) = world.get_mut::<Transform>(buoy.entity) {
                pose.translation = Vec3::new(
                    buoy.anchor_xz.x + push.x + sway.cos() * 0.06,
                    sample.surface_y as f32 - 0.10,
                    buoy.anchor_xz.y + push.y + sway.sin() * 0.06,
                );
                pose.rotation =
                    Quat::from_rotation_arc(Vec3::Y, up) * Quat::from_rotation_y(sway * 0.25);
            }
        }
        if let Some(mut multi) = world.get_mut::<MultiMesh3d>(handles.residents) {
            multi
                .instances
                .sync_slots(0, state.residents.iter().map(resident_instance))
                .expect("validated resident roster fits torso batch");
        }
        if let Some(mut multi) = world.get_mut::<MultiMesh3d>(handles.resident_heads) {
            multi
                .instances
                .sync_slots(0, state.residents.iter().map(resident_head_instance))
                .expect("validated resident roster fits head batch");
        }
        if let Some(mut multi) = world.get_mut::<MultiMesh3d>(handles.resident_packs) {
            multi
                .instances
                .sync_slots(0, state.residents.iter().map(resident_pack_instance))
                .expect("validated resident roster fits pack batch");
        }
    });
}

fn resident_ground_y(pos: Vec3) -> f32 {
    let ax = pos.x.abs();
    let az = pos.z.abs();
    if ax <= 18.0 {
        BRIDGE_DECK_TOP
    } else if ax < BRIDGE_ENTRY_X && az <= 2.65 {
        let t = ((BRIDGE_ENTRY_X - ax) / (BRIDGE_ENTRY_X - 18.0)).clamp(0.0, 1.0);
        LAND + (BRIDGE_DECK_TOP - LAND) * t
    } else {
        LAND
    }
}

fn resident_pose(resident: &ResidentRecord) -> (Vec3, Quat) {
    let dir = resident_heading(resident);
    let yaw = (-dir.z).atan2(dir.x);
    let moving = resident.route_progress > 0.0 && resident.route_progress < 1.0;
    let phase = resident.route_progress * 180.0 * 4.5 + (resident.id as f32 * 1.37);
    let bob = if moving {
        phase.sin().abs() * 0.09
    } else {
        0.0
    };
    let foot = Vec3::new(
        resident.position.x,
        resident_ground_y(resident.position) + bob,
        resident.position.z,
    );
    (foot, Quat::from_rotation_y(yaw))
}

pub(crate) fn resident_instance(resident: &ResidentRecord) -> MultiMesh3dInstance {
    let (foot, rot) = resident_pose(resident);
    MultiMesh3dInstance {
        transform: Affine3A::from_scale_rotation_translation(Vec3::ONE, rot, foot),
        color: if resident.tier == TIER_LIVE {
            Vec4::new(0.98, 0.48, 0.10, 1.0)
        } else {
            Vec4::new(0.24, 0.56, 0.88, 1.0)
        },
        ..Default::default()
    }
}

pub(crate) fn resident_head_instance(resident: &ResidentRecord) -> MultiMesh3dInstance {
    let (foot, rot) = resident_pose(resident);
    MultiMesh3dInstance {
        transform: Affine3A::from_scale_rotation_translation(Vec3::ONE, rot, foot + Vec3::Y * 1.27),
        color: if resident.tier == TIER_LIVE {
            Vec4::new(1.0, 0.86, 0.52, 1.0)
        } else {
            Vec4::new(0.68, 0.83, 0.95, 1.0)
        },
        ..Default::default()
    }
}

pub(crate) fn resident_pack_instance(resident: &ResidentRecord) -> MultiMesh3dInstance {
    let (foot, rot) = resident_pose(resident);
    let back_offset = rot * Vec3::new(-0.24, 0.72, 0.0);
    let scale = if resident.tier == TIER_LIVE {
        Vec3::ONE
    } else {
        Vec3::splat(0.78)
    };
    MultiMesh3dInstance {
        transform: Affine3A::from_scale_rotation_translation(scale, rot, foot + back_offset),
        color: if resident.tier == TIER_LIVE {
            Vec4::new(1.0, 0.82, 0.18, 1.0)
        } else {
            Vec4::new(0.18, 0.30, 0.46, 1.0)
        },
        ..Default::default()
    }
}

pub fn update_camera(world: &mut World) {
    let handles = *world.resource::<TideportWorld>();
    let requested_preset = world.resource::<TideportSimulation>().camera_preset;
    if let Some(mut camera) = world.get_mut::<TideportCamera>(handles.camera) {
        camera.preset = requested_preset;
    }
    if requested_preset == 4 && world.resource::<TideportSimulation>().lod_focus_bank != 2 {
        crate::sim_lod::reconcile_for_focus(world, 2);
    } else if requested_preset == 1 && world.resource::<TideportSimulation>().lod_focus_bank != 0 {
        crate::sim_lod::reconcile_for_focus(world, 0);
    }
    let Some((preset, yaw, pitch)) = world
        .get::<TideportCamera>(handles.camera)
        .map(|camera| (camera.preset, camera.yaw, camera.pitch))
    else {
        return;
    };
    let (position, subject) = match preset {
        // 2: Drawbridge & Nav Flow — framing deck walkway, crossing gates, ramps, and crowd flow.
        2 => (Vec3::new(-34.0, 14.5, 22.0), Vec3::new(-6.0, 4.2, 0.5)),
        // 3: Shoreline & Reflection Quay — low quay angle highlighting CoastalHarbor water,
        // planar reflection, seawall contact foam, and painted tide gauge pilings.
        3 => (Vec3::new(16.4, 4.9, 24.4), Vec3::new(4.5, 2.3, -1.5)),
        // 4: Harbor Vessels & Current — buoyant moored boats & channel buoys driven by
        // WaterSurfaceSampler3d bobbing and pitching with tide and harbor current.
        4 => (Vec3::new(-2.8, 6.6, 26.8), Vec3::new(4.2, 1.4, 11.8)),
        5 => {
            let ferry = world.resource::<SceneVisuals>().ferry;
            let hull = world.get::<Transform>(ferry).unwrap();
            let stern = hull.translation + hull.rotation * Vec3::new(-6., 3., 0.);
            let distance = world.resource::<TideportSimulation>().ferry.distance;
            let t = ((distance - 1.) / 7.).clamp(0., 1.);
            let follow = t * t * (3. - 2. * t);
            (
                Vec3::new(-18., 11., -32.)
                    .lerp(stern + hull.rotation * Vec3::new(-10., 6., -10.), follow),
                Vec3::new(-11.5, 3.6, -18.).lerp(stern + hull.rotation * Vec3::X * 2., follow),
            )
        }
        // 1: Harbor Overview — elevated vista of town quays, canal, drawbridge, lighthouse, and flow.
        _ => {
            let orbit = Quat::from_rotation_y(yaw);
            let offset = orbit * Vec3::new(0.0, 74.0 + pitch * 12.0, 98.0);
            (offset + Vec3::Y * 7.0, Vec3::new(0.0, 4.0, -2.0))
        }
    };
    if let Some(pose) = Transform::from_translation(position).try_looking_at(subject, Vec3::Y)
        && let Some(mut transform) = world.get_mut::<Transform>(handles.camera)
    {
        *transform = pose;
    }
}

pub fn overview_orbit(world: &mut World, direction: f32) {
    let camera = world.resource::<TideportWorld>().camera;
    if let Some(mut pose) = world.get_mut::<TideportCamera>(camera) {
        pose.yaw += direction * 0.08;
    }
}

pub fn overview_tilt(world: &mut World, direction: f32) {
    let camera = world.resource::<TideportWorld>().camera;
    if let Some(mut pose) = world.get_mut::<TideportCamera>(camera) {
        pose.pitch = (pose.pitch + direction * 0.04).clamp(-0.88, 0.35);
    }
}
