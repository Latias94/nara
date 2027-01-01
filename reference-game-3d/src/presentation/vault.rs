use std::{collections::BTreeMap, error::Error, sync::Arc};

use nara::{
    asset::{
        AssetProductRef, AssetSlot,
        model::{Material3dAsset, Material3dDescriptor},
    },
    ecs::{
        Added, Local, With, Without,
        bevy_ecs::{message::MessageReader, system::RunSystemOnce},
        schedule::IntoScheduleConfigs,
    },
    prelude::*,
    render3d::geometry,
    scene::{components::VfxEffect3dSource, spatial::propagate_spatial},
    vfx3d::ParticleCollider3d,
};

const RELAY_ENERGY_MATERIAL: &str = "0193f300-657f-7000-8000-000000000122";
const PULSE_VFX_EFFECT: &str = "0193f300-657f-7000-8000-000000000123";

use crate::{
    level_geometry::VaultLevelGeometry,
    security_door::SecurityDoorInterlock,
    simulation::{
        Actors, EXIT_HALF, GATE_CENTER, GATE_HALF, PULSE_RADIUS, Phase, Pulse, PulseFired, Run,
        RunRestarted,
    },
};

use super::{TERMINAL_POSITION, TERMINAL_SIZE, outline::OutlineGeometry};

#[derive(Component)]
pub(crate) struct PulseSparks;

#[derive(Component)]
pub(crate) struct PulseGpuVfx;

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
        station,
        gate,
        cell,
        relay,
        exit,
        ..
    } = world.resource::<Run>().actors;
    world.run_system_once(propagate_spatial).map_err(|error| {
        format!("could not propagate the vault's authored transforms: {error:?}")
    })?;
    let parts = Parts::new()?;
    let structure = world
        .spawn((Name::new("Vault structure"), Transform::default()))
        .id();
    spawn_structure(world, structure, &parts);
    spawn_station(world, station, &parts)?;
    spawn_gate(world, gate, &parts);
    spawn_cell(world, structure, cell, &parts)?;
    spawn_relay(world, relay, &parts);
    spawn_exit(world, exit, &parts);
    if let Some(courier) = world
        .get_resource::<SecurityDoorInterlock>()
        .map(SecurityDoorInterlock::courier_entity)
    {
        spawn_courier(world, courier, &parts);
    }
    spawn_effects(world)?;
    world.insert_resource(parts.signals);
    install_systems(app)
}

pub(super) fn install_systems(app: &mut App) -> Result<(), Box<dyn Error>> {
    app.add_systems(
        Update,
        (update_signals, (draw_pulses, sync_pulse_playback).chain()),
    )?;
    Ok(())
}

impl Parts {
    fn new() -> Result<Self, Box<dyn Error>> {
        let diffuse = Vec3::ZERO;
        Ok(Self {
            cube: Mesh3d::from_mesh(geometry::cuboid(Vec3::ONE)?),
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
                orb: Mesh3d::from_mesh(geometry::sphere(0.5, 16, 8)?),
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
        let entity = spawn_part(world, parent, &self.cube, material, center, size);
        world.entity_mut(entity).insert(OutlineGeometry::Occluder);
        entity
    }
}

fn material(
    [red, green, blue]: [f32; 3],
    metallic: f32,
    roughness: f32,
    emissive: Vec3,
) -> Result<StandardMaterial, nara::asset::model::Material3dAssetError> {
    Ok(StandardMaterial::from_asset(Arc::new(
        Material3dAsset::new(Material3dDescriptor {
            base_color: Color::rgb(red, green, blue),
            metallic,
            roughness,
            emissive: emissive.into(),
            ..Default::default()
        })?,
    )))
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
            Transform {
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
    let level = VaultLevelGeometry::canonical();
    parts.block(
        world,
        root,
        deck,
        level.floor.center,
        level.floor.half_extents * 2.0,
    );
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
    for wall in level.walls {
        let center = wall.center;
        let half = wall.half_extents;
        parts.block(world, root, frame, center, half * 2.0);
        parts.block(
            world,
            root,
            steel,
            center + Vec3::Y * (half.y + 0.035),
            Vec3::new(half.x * 2.0, 0.07, half.z * 2.0),
        );
    }

    parts.block(
        world,
        root,
        steel,
        level.ridge.center,
        level.ridge.half_extents * 2.0,
    );
    let crest = level.ridge.center + Vec3::Y * (level.ridge.half_extents.y + 0.01);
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

fn spawn_station(world: &mut World, station: Entity, parts: &Parts) -> Result<(), Box<dyn Error>> {
    let Some(&Collider3d::Cuboid { half_extents }) = world.get::<Collider3d>(station) else {
        return Err("the maintenance station has no cuboid collider".into());
    };
    world.entity_mut(station).insert((
        Mesh3d::from_mesh(geometry::cuboid(half_extents * 2.0)?),
        parts.frame.clone(),
        OutlineGeometry::Occluder,
    ));
    parts.block(
        world,
        station,
        &parts.signals.standby,
        Vec3::Y * half_extents.y,
        Vec3::new(half_extents.x * 1.45, 0.055, half_extents.z * 1.39),
    );
    Ok(())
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

fn spawn_cell(
    world: &mut World,
    structure: Entity,
    cell: Entity,
    parts: &Parts,
) -> Result<(), Box<dyn Error>> {
    let Some(&Collider3d::Sphere { radius }) = world.get::<Collider3d>(cell) else {
        return Err("the amber power cell has no sphere collider".into());
    };
    let center = world
        .get::<GlobalTransform>(cell)
        .ok_or("the amber power cell has no world transform")?
        .translation();
    let Parts {
        frame,
        steel,
        signals,
        ..
    } = parts;
    for (material, height, size) in [
        (frame, 0.045, Vec3::new(0.99, 0.09, 0.92)),
        (steel, 0.11, Vec3::new(0.72, 0.04, 0.66)),
    ] {
        let slab = parts.block(world, structure, material, center.with_y(height), size);
        world.entity_mut(slab).insert(Visibility::Inherited);
    }
    world.entity_mut(cell).insert((
        Mesh3d::from_mesh(geometry::sphere(radius, 16, 8)?),
        signals.amber.clone(),
        OutlineGeometry::Objective(Phase::FindCell),
        Pickable3d::Triangles,
    ));
    let scale = radius / 0.30;
    for side in [-1.0, 1.0] {
        parts.block(
            world,
            cell,
            frame,
            Vec3::Y * (side * 0.28 * scale),
            Vec3::new(0.31, 0.087, 0.31) * scale,
        );
    }
    Ok(())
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
    world.entity_mut(lens).insert((
        Signal::Relay,
        OutlineGeometry::Objective(Phase::ChargeGate),
        Pickable3d::Triangles,
    ));
    let relay_energy = RELAY_ENERGY_MATERIAL
        .parse()
        .ok()
        .map(|id| StandardMaterial(AssetSlot::product(AssetProductRef::primary(id))));
    for side in [-1.0, 1.0] {
        let strip_material = relay_energy.as_ref().unwrap_or(&signals.standby);
        parts.block(
            world,
            relay,
            strip_material,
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

fn spawn_courier(world: &mut World, courier: Entity, parts: &Parts) {
    spawn_part(
        world,
        courier,
        &parts.signals.orb,
        &parts.signals.standby,
        Vec3::new(0.0, 0.52, 0.0),
        Vec3::new(0.42, 0.26, 0.48),
    );
    parts.block(
        world,
        courier,
        &parts.steel,
        Vec3::new(0.0, 0.52, -0.18),
        Vec3::new(0.28, 0.12, 0.14),
    );
}

fn update_signals(
    run: Res<Run>,
    materials: Res<SignalMaterials>,
    mut last_phase: Local<Option<Phase>>,
    mut signals: Query<(&Signal, &mut StandardMaterial)>,
) {
    let phase = run.phase;
    if *last_phase == Some(phase) {
        return;
    }
    *last_phase = Some(phase);
    for (signal, mut material) in &mut signals {
        let next = match (signal, phase) {
            (_, Phase::Escape | Phase::Won) => &materials.green,
            (Signal::Gate, _) => &materials.amber,
            (Signal::Relay, Phase::ChargeGate) => &materials.cyan,
            _ => &materials.standby,
        };
        if *material != *next {
            *material = next.clone();
        }
    }
}

fn spawn_effects(world: &mut World) -> Result<(), Box<dyn Error>> {
    // Clustered Lit PBR Decal responding to both the cyan work light and warm gate floodlight.
    world.spawn((
        Name::new("Vault floor lit decal"),
        Decal3d {
            half_extents: Vec3::new(0.76, 0.54, 0.09),
            color: Color::rgba(0.14, 0.62, 0.68, 0.72),
            coverage: DecalCoverage3d::Ellipse { feather: 0.24 },
            mode: DecalMode3d::ClusteredLitPbr,
            ..Default::default()
        },
        DecalPbrMaterial3d {
            roughness: 0.28,
            metallic: 0.72,
            normal_strength: 1.0,
            emissive_strength: 0.22,
            ..Default::default()
        },
        Transform {
            translation: Vec3::new(1.72, 0.02, -1.12),
            rotation: Quat::from_rotation_x(-std::f32::consts::FRAC_PI_2),
            ..Default::default()
        },
    ));
    // Localized Froxel Noise Fog volume beneath the warm gate floodlight beam.
    let fog = world
        .spawn((
            Name::new("Gate floodlight fog volume"),
            RenderLayers::default(),
            FogVolume3d {
                noise: Some(FogVolumeNoise3d {
                    space: FogNoiseSpace3d::WorldAnchored,
                    channel: FogNoiseChannel3d::Red,
                    scale: Vec3::splat(0.45),
                    offset: Vec3::ZERO,
                    velocity: Vec3::new(0.08, 0.14, 0.04),
                    strength: 0.75,
                    contrast: 1.4,
                }),
                shape: FogVolumeShape3d::Ellipsoid,
                half_extents: Vec3::new(2.2, 1.9, 2.0),
                density: 0.095,
                albedo: LinearRgb::new(1.0, 0.68, 0.36),
                emissive: LinearRgb::new(0.025, 0.012, 0.004),
                edge_falloff: 0.45,
                blend_mode: FogVolumeBlend3d::Additive,
                anisotropy_override: Some(0.55),
            },
            Transform::from_translation(Vec3::new(-0.35, 1.85, -1.55)),
        ))
        .id();
    world.insert_resource(super::quality::GateFog(fog));
    // Analytical floor & side-wall colliders for deterministic GPU spark bounces & sub-emitters.
    world.spawn((
        Name::new("Vault GPU particle colliders"),
        ParticleInteractions3d {
            colliders: vec![
                ParticleCollider3d::Plane {
                    normal: Vec3::Y,
                    distance: 0.0,
                },
                ParticleCollider3d::Plane {
                    normal: Vec3::X,
                    distance: -3.35,
                },
                ParticleCollider3d::Plane {
                    normal: Vec3::NEG_X,
                    distance: -3.35,
                },
            ],
            ..Default::default()
        },
    ));
    // Pre-hydrated cooked NVFX v1 GPU sparks + ribbon trails + OnCollision sub-emitters.
    world.spawn((
        Name::new("Pulse GPU VFX"),
        PulseGpuVfx,
        VfxEffect3dSource {
            effect: AssetProductRef::primary(PULSE_VFX_EFFECT.parse()?),
            playing: true,
            seed_override: Some(417),
            parameter_overrides: BTreeMap::new(),
        },
        Transform::from_translation(Vec3::new(1.72, 1.05, -1.12)),
    ));
    // Preserve the CPU pulse spark burst checked by `--verify-3d`.
    world.spawn((
        PulseSparks,
        ParticleEmitter3d::new(ParticleSettings3d {
            shape: ParticleShape3d::VelocityStretched {
                stretch_seconds: 0.035,
            },
            rate: 0.0,
            lifetime: 0.34,
            velocity: Vec3::Y * 0.8,
            velocity_spread: Vec3::new(1.45, 1.10, 1.45),
            gravity: Vec3::NEG_Y * 1.4,
            drag: 1.3,
            size: LifetimeCurve::linear(0.055, 0.014),
            color: LifetimeCurve::linear(
                Color::rgb(0.15, 2.6, 3.8),
                Color::rgba(0.02, 0.55, 0.82, 0.0),
            ),
            soft_depth: 0.095,
            max_particles: 32,
            seed: 417,
            ..Default::default()
        }),
    ));
    Ok(())
}

type PulseSparksQuery<'w, 's> = Query<
    'w,
    's,
    (&'static mut Transform, &'static mut ParticleEmitter3d),
    (With<PulseSparks>, Without<PulseGpuVfx>),
>;
type PulseGpuVfxQuery<'w, 's> = Query<
    'w,
    's,
    (&'static mut Transform, Option<&'static VfxEffect3dInstance>),
    (With<PulseGpuVfx>, Without<PulseSparks>),
>;

// Both particle backends advance on presentation time, independently of fixed physics.
fn sync_pulse_playback(
    run: Res<Run>,
    mut restarts: MessageReader<RunRestarted>,
    mut sparks: Query<&mut ParticleEmitter3d, With<PulseSparks>>,
    effects: Query<&VfxEffect3dInstance, With<PulseGpuVfx>>,
    mut gpu_emitters: Query<&mut nara::render_data_3d::GpuParticleEmitter3d>,
    mut playback: Query<&mut GpuParticlePlayback>,
) {
    let restarted = !restarts.is_empty();
    restarts.clear();
    let active = run.simulation_active();
    for mut emitter in &mut sparks {
        if restarted {
            emitter.restart_from_seed();
        }
        if active && emitter.is_paused() {
            emitter.resume();
        } else if !active && !emitter.is_paused() {
            emitter.pause();
        }
    }
    for effect in &effects {
        for &child in effect.emitters() {
            if restarted && let Ok(mut emitter) = gpu_emitters.get_mut(child) {
                // Keep the boot showcase burst on initial mount, but clear it on run restart so
                // `restart()` wipes live GPU particles without re-emitting at the previous pulse.
                emitter.initial_burst = 0;
            }
            let Ok(mut stream) = playback.get_mut(child) else {
                continue;
            };
            if restarted {
                stream.restart();
            }
            if active && !stream.is_playing() {
                stream.play();
            } else if !active && stream.is_playing() {
                stream.pause();
            }
        }
    }
}

fn draw_pulses(
    mut commands: Commands,
    materials: Res<SignalMaterials>,
    pulses: Query<Entity, Added<Pulse>>,
    mut fired: MessageReader<PulseFired>,
    mut sparks: PulseSparksQuery<'_, '_>,
    mut gpu_vfx: PulseGpuVfxQuery<'_, '_>,
    mut gpu_playback: Query<&mut GpuParticlePlayback>,
) {
    let mut last_origin = None;
    for event in fired.read() {
        last_origin = Some(event.0);
        if let Ok((mut pose, mut emitter)) = sparks.single_mut() {
            pose.translation = event.0;
            emitter.burst(24);
        }
    }
    if let Some(origin) = last_origin
        && let Ok((mut pose, instance)) = gpu_vfx.single_mut()
    {
        pose.translation = origin;
        if let Some(primary) = instance.and_then(|vfx| vfx.emitter_by_name("sparks"))
            && let Ok(mut playback) = gpu_playback.get_mut(primary)
        {
            playback.burst(20);
        }
    }
    for pulse in &pulses {
        commands.spawn((
            materials.orb.clone(),
            materials.cyan.clone(),
            Transform {
                scale: Vec3::splat(PULSE_RADIUS * 2.0),
                ..Default::default()
            },
            ChildOf(pulse),
        ));
    }
}

#[test]
fn pulse_fired_bursts_sparks_and_leaves_impact_for_collisions() {
    use nara::asset::AssetPlugin;
    use nara::render_data::GpuParticleDimension;
    use nara::scene::spatial::SpatialPlugin;
    let mut app = App::new();
    app.add_plugins((
        AssetPlugin,
        SpatialPlugin,
        nara::vfx3d::Vfx3dSimulationPlugin,
    ))
    .unwrap();
    app.add_message::<PulseFired>().unwrap();
    let owner = test_pulse_effect(&mut app);
    let world = app.world_mut().unwrap();
    world.write_message(PulseFired(Vec3::Y)).unwrap();
    world.run_system_once(draw_pulses).unwrap();
    assert_eq!(world.get::<Transform>(owner).unwrap().translation, Vec3::Y);
    for (name, expected) in [("sparks", 20), ("impact", 0)] {
        let child = world
            .get::<VfxEffect3dInstance>(owner)
            .unwrap()
            .emitter_by_name(name)
            .unwrap();
        assert_eq!(
            world
                .get_mut::<GpuParticlePlayback>(child)
                .unwrap()
                .take_burst(GpuParticleDimension::ThreeD),
            expected
        );
    }
}

#[cfg(test)]
fn test_pulse_effect(app: &mut App) -> Entity {
    use nara::asset::{
        AssetEvents, AssetServer, AssetStates, Assets,
        vfx::{VfxEffect3dAsset, VfxEffect3dDescriptor, VfxEmitterDef3d},
    };
    let world = app.world_mut().unwrap();
    world.insert_resource(Parts::new().unwrap().signals);
    let effect = AssetProductRef::primary(PULSE_VFX_EFFECT.parse().unwrap());
    let h = world
        .resource_mut::<AssetServer>()
        .reserve_product::<VfxEffect3dAsset>(effect)
        .unwrap();
    let mut states = world.remove_resource::<AssetStates>().unwrap();
    world
        .resource_mut::<Assets<VfxEffect3dAsset>>()
        .commit_loaded(
            h,
            VfxEffect3dAsset::new(VfxEffect3dDescriptor {
                emitters: ["impact", "sparks"]
                    .map(|name| VfxEmitterDef3d {
                        name: name.into(),
                        spawn_rate: 0.,
                        bursts: if name == "sparks" {
                            vec![nara::asset::vfx::VfxBurst3d {
                                time: 0.0,
                                count: 16,
                            }]
                        } else {
                            Vec::new()
                        },
                        ..Default::default()
                    })
                    .into(),
                ..Default::default()
            })
            .unwrap(),
            &mut states,
            &mut AssetEvents::new(),
        )
        .unwrap();
    world.insert_resource(states);
    let owner = world
        .spawn((
            PulseGpuVfx,
            Transform::default(),
            VfxEffect3dSource {
                effect,
                playing: true,
                seed_override: None,
                parameter_overrides: Default::default(),
            },
        ))
        .id();
    app.update_with_delta(std::time::Duration::from_millis(17))
        .unwrap();
    owner
}

#[cfg(all(test, not(target_arch = "wasm32")))]
#[test]
fn pulse_effects_freeze_on_pause_and_win_and_clear_on_restart() -> crate::GameResult<()> {
    use nara::input::{ButtonTransitionPhase, KeyCode};
    use nara::render_data::GpuParticleDimension;
    let mut app = crate::simulation::headless_app(&crate::test_support::cooked_room()?)?;
    install_systems(&mut app)?;
    let owner = test_pulse_effect(&mut app);
    let world = app.world_mut()?;
    let children = world
        .get::<VfxEffect3dInstance>(owner)
        .unwrap()
        .emitters()
        .to_vec();
    assert_eq!(children.len(), 2);
    let sparks = world
        .spawn((
            PulseSparks,
            ParticleEmitter3d::new(ParticleSettings3d {
                rate: 0.,
                lifetime: 1.,
                ..Default::default()
            }),
        ))
        .id();
    world.write_message(PulseFired(Vec3::Y)).unwrap();
    let step = FixedTime::DEFAULT_TIMESTEP;
    app.update_with_delta(step)?;
    let frozen = app
        .world()
        .get::<ParticleEmitter3d>(sparks)
        .unwrap()
        .fixed_state();
    assert!(
        app.world()
            .get::<ParticleEmitter3d>(sparks)
            .unwrap()
            .particle_count()
            > 0
    );
    for (paused, phase) in [(true, Phase::ChargeGate), (false, Phase::Won)] {
        let mut run = app.world_mut()?.resource_mut::<Run>();
        run.paused = paused;
        run.phase = phase;
        app.update_with_delta(step * 3)?;
        let cpu = app.world().get::<ParticleEmitter3d>(sparks).unwrap();
        assert!(cpu.is_paused());
        assert_eq!(cpu.fixed_state().particle_digest, frozen.particle_digest);
        for &child in &children {
            let mut gpu = app
                .world_mut()?
                .get_mut::<GpuParticlePlayback>(child)
                .unwrap();
            assert!(!gpu.is_playing());
            gpu.burst(3);
        }
    }
    app.world_mut()?
        .write_message(crate::simulation::key_edge(
            KeyCode::KeyR,
            ButtonTransitionPhase::Pressed,
        ))
        .unwrap();
    app.update_with_delta(step)?;
    let cpu = app.world().get::<ParticleEmitter3d>(sparks).unwrap();
    assert!(!cpu.is_paused());
    assert_eq!(cpu.particle_count(), 0);
    for child in children {
        let clock_current = app
            .world()
            .get::<nara::render_data_3d::gpu_particles3d::GpuParticleSpawnClock>(child)
            .map_or(0, |clock| clock.current);
        assert_eq!(clock_current, 0);
        let mut gpu = app
            .world_mut()?
            .get_mut::<GpuParticlePlayback>(child)
            .unwrap();
        assert!(gpu.is_playing());
        assert_eq!(gpu.take_burst(GpuParticleDimension::ThreeD), 0);
    }
    Ok(())
}
