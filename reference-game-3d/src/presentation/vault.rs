use std::{error::Error, sync::Arc};

use nara::{
    asset::model::{Material3dAsset, Material3dDescriptor},
    ecs::{Added, DetectChangesMut, Local, With},
    prelude::*,
    render3d::geometry,
};

use crate::simulation::{
    Actors, CELL_RADIUS, EXIT_HALF, FLOOR_CENTER, FLOOR_HALF, GATE_CENTER, GATE_HALF, PULSE_RADIUS,
    Phase, Pulse, RELAY_CENTER, RIDGE_CENTER, RIDGE_HALF, Run, WALLS,
};

use super::{TERMINAL_POSITION, TERMINAL_SIZE, look_rotation};

#[derive(Component)]
struct PowerCell;

#[derive(Component)]
enum Signal {
    Gate,
    Relay,
    Exit,
}

#[derive(Resource)]
struct SignalMaterials {
    orb: Mesh3d,
    standby: StandardMaterial,
    amber: StandardMaterial,
    cyan: StandardMaterial,
    green: StandardMaterial,
}

struct Parts {
    cube: Mesh3d,
    deck: StandardMaterial,
    frame: StandardMaterial,
    steel: StandardMaterial,
    hazard: StandardMaterial,
    signals: SignalMaterials,
}

pub(super) fn install(app: &mut App) -> Result<(), Box<dyn Error>> {
    let world = app.world_mut()?;
    let Actors {
        gate,
        cell,
        relay,
        exit,
        ..
    } = world.resource::<Run>().actors;
    let parts = Parts::new()?;
    let structure = world
        .spawn((Name::new("Vault structure"), Transform3d::default()))
        .id();
    spawn_structure(world, structure, &parts);
    spawn_gate(world, gate, &parts);
    spawn_cell(world, cell, &parts);
    spawn_relay(world, relay, &parts);
    spawn_exit(world, exit, &parts);
    spawn_lights(world);
    world.insert_resource(parts.signals);
    app.add_systems(Update, (update_signals, draw_pulses))?;
    Ok(())
}

impl Parts {
    fn new() -> Result<Self, Box<dyn Error>> {
        let diffuse = Vec3::ZERO;
        Ok(Self {
            cube: Mesh3d(geometry::cuboid(Vec3::ONE)?),
            deck: material([0.105, 0.143, 0.176], 0.18, 0.83, diffuse)?,
            frame: material([0.034, 0.053, 0.072], 0.42, 0.62, diffuse)?,
            steel: material([0.23, 0.30, 0.35], 0.64, 0.43, diffuse)?,
            hazard: material(
                [0.66, 0.33, 0.042],
                0.08,
                0.65,
                Vec3::new(0.16, 0.055, 0.004),
            )?,
            signals: SignalMaterials {
                orb: Mesh3d(geometry::sphere(0.5, 16, 8)?),
                standby: material(
                    [0.026, 0.13, 0.18],
                    0.14,
                    0.45,
                    Vec3::new(0.012, 0.14, 0.22),
                )?,
                amber: material([0.72, 0.31, 0.038], 0.12, 0.39, Vec3::new(3.1, 0.77, 0.047))?,
                cyan: material([0.035, 0.45, 0.58], 0.16, 0.35, Vec3::new(0.045, 1.75, 2.9))?,
                green: material([0.06, 0.42, 0.20], 0.12, 0.38, Vec3::new(0.10, 2.4, 0.72))?,
            },
        })
    }

    fn block(
        &self,
        world: &mut World,
        parent: Entity,
        material: &StandardMaterial,
        center: Vec3,
        size: Vec3,
    ) -> Entity {
        spawn_part(world, parent, &self.cube, material, center, size)
    }
}

fn material(
    [red, green, blue]: [f32; 3],
    metallic: f32,
    roughness: f32,
    emissive: Vec3,
) -> Result<StandardMaterial, nara::asset::model::Material3dAssetError> {
    Ok(StandardMaterial(Arc::new(Material3dAsset::new(
        Material3dDescriptor {
            base_color: Color::rgb(red, green, blue),
            metallic,
            roughness,
            emissive,
            ..Default::default()
        },
    )?)))
}

fn spawn_part(
    world: &mut World,
    parent: Entity,
    mesh: &Mesh3d,
    material: &StandardMaterial,
    center: Vec3,
    size: Vec3,
) -> Entity {
    world
        .spawn((
            mesh.clone(),
            material.clone(),
            Transform3d {
                translation: center,
                scale: size,
                ..Default::default()
            },
            ChildOf(parent),
        ))
        .id()
}

fn spawn_structure(world: &mut World, root: Entity, parts: &Parts) {
    let Parts {
        deck,
        frame,
        steel,
        hazard,
        signals,
        ..
    } = parts;
    parts.block(world, root, deck, FLOOR_CENTER, FLOOR_HALF * 2.0);
    for row in -5..=5 {
        parts.block(
            world,
            root,
            frame,
            Vec3::new(0.0, 0.005, row as f32),
            Vec3::new(6.70, 0.014, 0.035),
        );
    }
    for side in [-1.0, 1.0] {
        parts.block(
            world,
            root,
            &signals.standby,
            Vec3::new(side * 3.19, 0.012, 0.0),
            Vec3::new(0.055, 0.018, 12.5),
        );
        for row in [-5.1, -3.6, -1.2, 0.8, 3.2, 5.0] {
            parts.block(
                world,
                root,
                steel,
                Vec3::new(side * 3.38, 0.78, row),
                Vec3::new(0.13, 1.54, 0.24),
            );
            parts.block(
                world,
                root,
                &signals.standby,
                Vec3::new(side * 3.302, 1.02, row),
                Vec3::new(0.035, 0.32, 0.09),
            );
        }
    }
    for (center, half) in WALLS {
        parts.block(world, root, frame, center, half * 2.0);
        parts.block(
            world,
            root,
            steel,
            center + Vec3::Y * (half.y + 0.035),
            Vec3::new(half.x * 2.0, 0.07, half.z * 2.0),
        );
    }

    parts.block(world, root, steel, RIDGE_CENTER, RIDGE_HALF * 2.0);
    let crest = RIDGE_CENTER + Vec3::Y * (RIDGE_HALF.y + 0.01);
    for step in -4..=4 {
        parts.block(
            world,
            root,
            hazard,
            crest + Vec3::X * (step as f32 * 0.73),
            Vec3::new(0.44, 0.028, 0.52),
        );
    }
    parts.block(
        world,
        root,
        steel,
        GATE_CENTER + Vec3::Y * 1.44,
        Vec3::new(2.9, 0.24, 0.27),
    );
    for side in [-1.0, 1.0] {
        parts.block(
            world,
            root,
            steel,
            GATE_CENTER + Vec3::X * (side * 1.35),
            Vec3::new(0.19, 2.87, 0.31),
        );
    }
    parts.block(
        world,
        root,
        steel,
        TERMINAL_POSITION - Vec3::Z * 0.05,
        (TERMINAL_SIZE + Vec2::splat(0.07)).extend(0.09),
    );
}

fn spawn_gate(world: &mut World, gate: Entity, parts: &Parts) {
    let Parts {
        frame,
        steel,
        signals,
        ..
    } = parts;
    parts.block(world, gate, frame, Vec3::ZERO, GATE_HALF * 2.0);
    for rib in -2..=2 {
        for face in [-1.0, 1.0] {
            let center = Vec3::new(0.0, rib as f32 * 0.31, face * GATE_HALF.z);
            parts.block(world, gate, steel, center, Vec3::new(2.18, 0.19, 0.052));
        }
    }
    let lock = parts.block(
        world,
        gate,
        &signals.amber,
        Vec3::new(0.0, 0.86, GATE_HALF.z),
        Vec3::new(1.91, 0.11, 0.068),
    );
    world.entity_mut(lock).insert(Signal::Gate);
}

fn spawn_cell(world: &mut World, cell: Entity, parts: &Parts) {
    let Parts {
        frame,
        steel,
        signals,
        ..
    } = parts;
    parts.block(
        world,
        cell,
        frame,
        Vec3::Y * -0.805,
        Vec3::new(0.99, 0.09, 0.92),
    );
    parts.block(
        world,
        cell,
        steel,
        Vec3::Y * -0.74,
        Vec3::new(0.72, 0.04, 0.66),
    );
    let charge = world
        .spawn((
            Name::new("Power cell"),
            Transform3d::default(),
            PowerCell,
            Visibility::Inherited,
            ChildOf(cell),
        ))
        .id();
    spawn_part(
        world,
        charge,
        &signals.orb,
        &signals.amber,
        Vec3::ZERO,
        Vec3::splat(CELL_RADIUS * 2.0),
    );
    for side in [-1.0, 1.0] {
        parts.block(
            world,
            charge,
            frame,
            Vec3::Y * (side * 0.28),
            Vec3::new(0.31, 0.087, 0.31),
        );
    }
}

fn spawn_relay(world: &mut World, relay: Entity, parts: &Parts) {
    let Parts {
        frame,
        steel,
        signals,
        ..
    } = parts;
    parts.block(
        world,
        relay,
        frame,
        Vec3::new(0.0, -1.10, -0.11),
        Vec3::new(0.77, 0.16, 0.68),
    );
    parts.block(
        world,
        relay,
        steel,
        Vec3::new(0.0, -0.63, -0.15),
        Vec3::new(0.26, 0.93, 0.26),
    );
    parts.block(
        world,
        relay,
        frame,
        Vec3::new(0.0, 0.0, -0.10),
        Vec3::new(0.58, 0.60, 0.26),
    );
    let lens = spawn_part(
        world,
        relay,
        &signals.orb,
        &signals.standby,
        Vec3::new(0.0, 0.0, 0.07),
        Vec3::new(0.43, 0.43, 0.16),
    );
    world.entity_mut(lens).insert(Signal::Relay);
    for side in [-1.0, 1.0] {
        parts.block(
            world,
            relay,
            &signals.standby,
            Vec3::new(side * 0.25, 0.0, 0.028),
            Vec3::new(0.043, 0.41, 0.015),
        );
    }
}

fn spawn_exit(world: &mut World, exit: Entity, parts: &Parts) {
    let Parts {
        frame,
        steel,
        signals,
        ..
    } = parts;
    parts.block(
        world,
        exit,
        steel,
        Vec3::NEG_Y * (EXIT_HALF.y - 0.025),
        Vec3::new(EXIT_HALF.x * 2.0, 0.05, EXIT_HALF.z * 2.0),
    );
    parts.block(
        world,
        exit,
        frame,
        Vec3::new(0.0, 1.42, -0.21),
        Vec3::new(2.23, 0.22, 0.32),
    );
    let lamp = parts.block(
        world,
        exit,
        &signals.standby,
        Vec3::new(0.0, 1.42, -0.025),
        Vec3::new(1.73, 0.11, 0.08),
    );
    world.entity_mut(lamp).insert(Signal::Exit);
    for side in [-1.0, 1.0] {
        let x = side * (EXIT_HALF.x + 0.09);
        parts.block(
            world,
            exit,
            frame,
            Vec3::new(x, 0.33, -0.21),
            Vec3::new(0.16, 2.28, 0.32),
        );
        let strip = parts.block(
            world,
            exit,
            &signals.standby,
            Vec3::new(x, 0.28, -0.04),
            Vec3::new(0.065, 1.83, 0.034),
        );
        world.entity_mut(strip).insert(Signal::Exit);
    }
}

fn spawn_lights(world: &mut World) {
    world.spawn((
        Name::new("Skylight"),
        DirectionalLight {
            color: Color::rgb(0.80, 0.89, 1.0),
            intensity: 2.0,
            shadows_enabled: true,
        },
        Transform3d {
            rotation: look_rotation(Vec3::new(0.55, -0.76, 0.34)),
            ..Default::default()
        },
    ));
    world.spawn(AmbientLight {
        color: Color::rgb(0.64, 0.76, 0.93),
        intensity: 0.12,
    });
    world.spawn((
        Name::new("Relay work light"),
        PointLight {
            color: Color::rgb(0.20, 0.74, 1.0),
            intensity: 26.0,
            range: 7.8,
            shadows_enabled: true,
        },
        Transform3d::from_translation(RELAY_CENTER + Vec3::new(0.64, 2.15, 1.37)),
    ));
    let spot = Vec3::new(-1.8, 5.2, -1.45);
    world.spawn((
        Name::new("Gate floodlight"),
        SpotLight {
            color: Color::rgb(1.0, 0.58, 0.25),
            intensity: 94.0,
            range: 13.0,
            inner_angle: 0.35,
            outer_angle: 0.62,
            shadows_enabled: true,
        },
        Transform3d {
            translation: spot,
            rotation: look_rotation(GATE_CENTER - spot),
            ..Default::default()
        },
    ));
}

fn update_signals(
    run: Res<Run>,
    materials: Res<SignalMaterials>,
    mut last_phase: Local<Option<Phase>>,
    mut cell: Query<&mut Visibility, With<PowerCell>>,
    mut signals: Query<(&Signal, &mut StandardMaterial)>,
) {
    let phase = run.phase;
    if *last_phase == Some(phase) {
        return;
    }
    *last_phase = Some(phase);
    if let Ok(mut visibility) = cell.single_mut() {
        visibility.set_if_neq(if phase == Phase::FindCell {
            Visibility::Inherited
        } else {
            Visibility::Hidden
        });
    }
    for (signal, mut material) in &mut signals {
        let next = match (signal, phase) {
            (_, Phase::Escape | Phase::Won) => &materials.green,
            (Signal::Gate, _) => &materials.amber,
            (Signal::Relay, Phase::ChargeGate) => &materials.cyan,
            _ => &materials.standby,
        };
        if !Arc::ptr_eq(&material.0, &next.0) {
            *material = next.clone();
        }
    }
}

fn draw_pulses(
    mut commands: Commands,
    materials: Res<SignalMaterials>,
    pulses: Query<Entity, Added<Pulse>>,
) {
    for pulse in &pulses {
        commands.spawn((
            materials.orb.clone(),
            materials.cyan.clone(),
            Transform3d {
                scale: Vec3::splat(PULSE_RADIUS * 2.0),
                ..Default::default()
            },
            ChildOf(pulse),
        ));
    }
}
