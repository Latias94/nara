use std::{f32::consts::FRAC_PI_2, time::Duration};

use nara::{
    camera_rig::{CameraConfiner, CameraFollow, CameraFollowTarget, CameraShake, CameraShakeState},
    ecs::bevy_ecs::{error::Result as SystemResult, message::MessageReader, query::Without},
    input::{
        HapticCommand, HapticRequest, HapticSourceId, HapticTarget, HapticsMixer, InputSeatId,
    },
    prelude::*,
    render_data::RenderQualityTier,
    render_wgpu::{BloomSettings, ScreenFadeSettings},
    render2d::{
        lighting::{
            LightOccluder2d, LightOccluderShape2d, LightShadow2d, Lighting2d, PointLight2d,
        },
        material::{AlphaMode, SamplerDescriptor},
        particles::{ParticleEmitter2d, ParticleEmitterConfig, ParticleEmitterState2d},
    },
    scene::components::{CameraKind, CameraSource, ColliderSource, SpriteSource},
};

use super::settings::Settings;

use crate::{
    Round, RoundStatus,
    arena::{Actor, Arena, CELL_COUNT, SceneActor},
    campaign::{Campaign, Sector},
    simulation::{ArenaInstance, GameplayActive, RunRestarted, simulation_active, sync_actors},
};

const BACKGROUND: Color = Color::rgb(0.009, 0.015, 0.026);
const GATE_POWERED: Color = Color::rgb(0.12, 0.90, 0.60);
const POWERED_SCALE: f32 = 1.16;
const FADE_SECONDS: f32 = 0.46;

#[derive(Component)]
pub(super) struct ArenaCamera;

#[derive(Resource)]
pub(super) struct ArenaEffects {
    owner: SceneMember,
    sector: Sector,
    pub(super) pilot: Option<Entity>,
    pub(super) camera: Option<Entity>,
    pub(super) tail: Option<Entity>,
    pub(super) cells: [Option<Entity>; CELL_COUNT],
    pub(super) gate: Option<Entity>,
    shields: u32,
    collected: [bool; CELL_COUNT],
    powered: bool,
}

impl ArenaEffects {
    fn reset_transients(
        &self,
        shakes: &mut Query<&mut CameraShakeState>,
        particles: &mut Query<&mut ParticleEmitterState2d>,
        rumble: Option<&mut HapticsMixer>,
    ) {
        if let Some(camera) = self.camera
            && let Ok(mut shake) = shakes.get_mut(camera)
        {
            shake.reset();
        }
        for entity in self
            .tail
            .into_iter()
            .chain(self.cells.into_iter().flatten())
        {
            if let Ok(mut state) = particles.get_mut(entity) {
                state.clear();
            }
        }
        if let Some(mixer) = rumble {
            for source in [DAMAGE, PICKUP, UNLOCK] {
                mixer.submit(HapticCommand::StopSource {
                    target: HapticTarget::Seat(InputSeatId::PRIMARY),
                    source,
                });
            }
        }
    }
}

// Spend the shadow budget on the pilot first, then the exit, then collectibles.
fn shadow(role: Actor, quality: RenderQualityTier) -> LightShadow2d {
    use RenderQualityTier::{High, Low, Ultra};
    let radius = match role {
        Actor::Pilot if quality != Low => 10.,
        Actor::Gate if matches!(quality, High | Ultra) => 11.,
        Actor::Cell(_) if quality == Ultra => 7.,
        _ => 0.,
    };
    LightShadow2d {
        casts_shadows: radius > 0.,
        source_radius: radius,
    }
}

pub(super) fn apply_quality(world: &mut World, quality: RenderQualityTier) {
    for (actor, mut settings) in world
        .query::<(&SceneActor, &mut LightShadow2d)>()
        .iter_mut(world)
    {
        *settings = shadow(actor.role, quality);
    }
}

pub(super) fn dress_arena(world: &mut World) -> SystemResult {
    let owner = SceneMember(world.resource::<ArenaInstance>().0);
    let previous = world.get_resource::<ArenaEffects>();
    if previous.is_some_and(|effects| effects.owner == owner) {
        return Ok(());
    }
    let sector = world.resource::<Campaign>().sector;
    let switching_sectors = previous.is_some_and(|effects| effects.sector != sector);
    let round = world.resource::<Round>();
    let mut effects = ArenaEffects {
        owner,
        sector,
        pilot: None,
        camera: None,
        tail: None,
        cells: [None; CELL_COUNT],
        gate: None,
        shields: round.shields(),
        collected: round.collected_cells(),
        powered: round.can_extract(),
    };
    let sources = world
        .query::<(Entity, &SceneMember, &SceneActor, &SpriteSource, &Transform)>()
        .iter(world)
        .filter(|(_, member, _, _, _)| **member == owner)
        .map(|(entity, _, actor, source, pose)| (entity, actor.role, source.clone(), *pose))
        .collect::<Vec<_>>();
    let quality = world
        .get_resource::<RenderQualityTier>()
        .copied()
        .unwrap_or_default();
    for (entity, role, source, pose) in sources {
        if source.image.is_some()
            && let Some(mut sprite) = world.get_mut::<Sprite>(entity)
        {
            sprite.material.sampler = SamplerDescriptor::NEAREST_CLAMP;
        }
        decorate_actor(world, owner, entity, &source, pose, role);
        match role {
            Actor::Pilot => {
                world.entity_mut(entity).insert((
                    PointLight2d {
                        color: Color::rgb(0.32, 0.90, 1.0),
                        intensity: 1.05,
                        radius: 190.0,
                    },
                    shadow(role, quality),
                ));
                effects.pilot = Some(entity);
                effects.tail = Some(spawn_tail(world, owner, entity)?);
            }
            Actor::Cell(index) => {
                world.entity_mut(entity).insert((
                    PointLight2d {
                        color: Color::rgb(1.0, 0.78, 0.34),
                        intensity: 0.95,
                        radius: 130.0,
                    },
                    shadow(role, quality),
                ));
                effects.cells[index] = Some(spawn_cell_sparks(world, owner, pose, index)?);
            }
            Actor::Gate => {
                world.entity_mut(entity).insert((
                    PointLight2d {
                        color: Color::rgb(0.18, 0.95, 0.65),
                        intensity: 1.0,
                        radius: 165.0,
                    },
                    shadow(role, quality),
                ));
                effects.gate = Some(entity);
                if let Some(sign) = world.get_resource::<super::fonts::GateSign>() {
                    // Keep the sign on the arena side of the gate, clear of the HUD.
                    let offset = if pose.xy().y > 0. { -25. } else { 25. };
                    world.spawn((
                        owner,
                        sign.label(),
                        Transform::from_xy(pose.xy().x, pose.xy().y + offset),
                        Visibility::Inherited,
                    ));
                }
                if effects.powered {
                    if let Some(mut transform) = world.get_mut::<Transform>(entity) {
                        transform.scale = pose.scale * Vec3::new(POWERED_SCALE, POWERED_SCALE, 1.0);
                    }
                    if let Some(mut sprite) = world.get_mut::<Sprite>(entity) {
                        sprite.material.tint = GATE_POWERED;
                    }
                }
            }
            Actor::Drone(_) => {
                world.entity_mut(entity).insert((
                    PointLight2d {
                        color: Color::rgb(1.0, 0.25, 0.32),
                        intensity: 0.85,
                        radius: 110.0,
                    },
                    shadow(role, quality),
                ));
            }
        }
    }
    attach_wall_occluders(world, owner)?;

    effects.camera = world
        .query::<(Entity, &SceneMember, &CameraSource)>()
        .iter(world)
        .filter(|(_, member, camera)| {
            **member == owner && camera.enabled && camera.pipeline == CameraKind::Flat2d
        })
        .min_by_key(|(entity, _, camera)| (camera.order, entity.to_bits()))
        .map(|(entity, _, _)| entity);
    if let Some(camera) = effects.camera {
        let bloom = world
            .get_resource::<Settings>()
            .is_none_or(|settings| settings.bloom);
        let rig = CameraFollow {
            deadzone: Vec2::new(110.0, 68.0),
            smooth_time: 0.18,
            ..Default::default()
        };
        let bounds = CameraConfiner::new(Vec2::new(-354.0, -212.0), Vec2::new(354.0, 212.0));
        let mut camera = world.entity_mut(camera);
        camera.insert((
            ArenaCamera,
            rig,
            bounds,
            CameraShake::default(),
            CameraShakeState::default(),
            Lighting2d {
                ambient: Color::rgb(0.62, 0.68, 0.78),
            },
        ));
        if let Some(pilot) = effects.pilot {
            camera.insert(CameraFollowTarget(pilot));
        } else {
            camera.remove::<CameraFollowTarget>();
        }
        if bloom {
            camera.insert(arena_bloom());
        }
        if switching_sectors {
            camera.insert(ScreenFadeSettings {
                enabled: true,
                color: BACKGROUND,
                alpha: 1.0,
            });
        }
    }
    world.insert_resource(effects);
    world.run_system_cached(sync_actors)?;
    Ok(())
}

pub(super) fn arena_bloom() -> BloomSettings {
    BloomSettings {
        enabled: true,
        soft_knee: 0.0,
        threshold: 0.65,
        intensity: 0.23,
        radius: 3.0,
        mode: BloomMode::Classic,
    }
}

pub(super) fn update_fade(
    time: Res<RealTime>,
    active: Option<Res<GameplayActive>>,
    round: Option<Res<Round>>,
    mut cameras: Query<(Entity, &mut ScreenFadeSettings), With<ArenaCamera>>,
    mut commands: Commands,
) {
    if simulation_active(active, round) {
        for (camera, mut fade) in &mut cameras {
            fade.alpha -= time.delta_seconds() / FADE_SECONDS;
            if fade.alpha <= 0.0 {
                commands.entity(camera).remove::<ScreenFadeSettings>();
            }
        }
    }
}

fn attach_wall_occluders(world: &mut World, owner: SceneMember) -> SystemResult {
    let walls = world
        .query_filtered::<(Entity, &SceneMember, &SpriteSource, &ColliderSource), Without<SceneActor>>()
        .iter(world)
        .filter(|(_, member, _, _)| **member == owner)
        .map(|(entity, _, sprite, _)| (entity, sprite.size * 0.5))
        .collect::<Vec<_>>();
    let mut polygon_assigned = false;
    for (entity, half_extents) in walls {
        if half_extents.x <= 0.0 || half_extents.y <= 0.0 {
            continue;
        }
        let mut entity_mut = world.entity_mut(entity);
        entity_mut.insert(LightOccluder2d { half_extents });
        if !polygon_assigned
            && half_extents.x.min(half_extents.y) >= 12.0
            && half_extents.x.max(half_extents.y) <= 72.0
        {
            let chamfer = (half_extents.x.min(half_extents.y) * 0.35).clamp(4.0, 10.0);
            let (hx, hy) = (half_extents.x, half_extents.y);
            let shape = LightOccluderShape2d::polygon(vec![
                Vec2::new(-hx + chamfer, -hy),
                Vec2::new(hx - chamfer, -hy),
                Vec2::new(hx, -hy + chamfer),
                Vec2::new(hx, hy - chamfer),
                Vec2::new(hx - chamfer, hy),
                Vec2::new(-hx + chamfer, hy),
                Vec2::new(-hx, hy - chamfer),
                Vec2::new(-hx, -hy + chamfer),
            ])?;
            entity_mut.insert(shape);
            polygon_assigned = true;
        }
    }
    Ok(())
}

fn decorate_actor(
    world: &mut World,
    owner: SceneMember,
    entity: Entity,
    source: &SpriteSource,
    pose: Transform,
    role: Actor,
) {
    match role {
        Actor::Pilot => quad(
            world,
            owner,
            pose.xy(),
            source.size * 0.81,
            Color::rgb(0.035, 0.18, 0.20),
            -6,
        ),
        Actor::Cell(_) => {
            quad(
                world,
                owner,
                pose.xy(),
                source.size * 1.73,
                Color::rgb(0.16, 0.115, 0.035),
                -6,
            );
            if source.image.is_none() {
                detail(
                    world,
                    owner,
                    entity,
                    source.size * 0.4,
                    Color::rgb(1.0, 0.93, 0.65),
                    source.layer.saturating_add(1),
                );
            }
        }
        Actor::Drone(index) => {
            let (start, end) = world.resource::<Arena>().patrols[index].endpoints();
            let track = (end - start).abs() + Vec2::splat(2.0);
            quad(
                world,
                owner,
                start.midpoint(end),
                track,
                Color::rgb(0.22, 0.06, 0.10),
                -5,
            );
            if source.image.is_none() {
                detail(
                    world,
                    owner,
                    entity,
                    source.size * Vec2::new(0.55, 0.22),
                    Color::rgb(1.0, 0.68, 0.52),
                    source.layer.saturating_add(1),
                );
            }
        }
        Actor::Gate if source.image.is_none() => {
            detail(
                world,
                owner,
                entity,
                source.size * 0.71,
                BACKGROUND,
                source.layer.saturating_add(1),
            );
            detail(
                world,
                owner,
                entity,
                source.size * Vec2::new(0.18, 0.54),
                Color::rgb(0.09, 0.47, 0.38),
                source.layer.saturating_add(2),
            );
        }
        Actor::Gate => {}
    }
}

fn quad(
    world: &mut World,
    owner: SceneMember,
    position: Vec2,
    size: Vec2,
    color: Color,
    layer: i32,
) {
    world.spawn((
        owner,
        Transform::from_translation(position.extend(0.0)),
        Visibility::Inherited,
        Sprite::from_color(size, color).with_layer(layer),
    ));
}

fn detail(
    world: &mut World,
    owner: SceneMember,
    parent: Entity,
    size: Vec2,
    color: Color,
    layer: i32,
) {
    world.spawn((
        owner,
        ChildOf(parent),
        Transform::default(),
        Visibility::Inherited,
        Sprite::from_color(size, color).with_layer(layer),
    ));
}

fn spawn_tail(world: &mut World, owner: SceneMember, pilot: Entity) -> SystemResult<Entity> {
    let emitter = ParticleEmitter2d::new(ParticleEmitterConfig {
        max_particles: 24,
        lifetime_range: (0.18..=0.36).into(),
        speed_range: (34.0..=66.0).into(),
        angle_range: ((-FRAC_PI_2 - 0.30)..=(-FRAC_PI_2 + 0.30)).into(),
        size_over_life: [5.0, 1.0].into(),
        color_over_life: [
            Color::rgba(0.24, 0.90, 0.80, 0.83),
            Color::rgba(0.03, 0.45, 0.72, 0.0),
        ]
        .into(),
        alpha_mode: AlphaMode::Blend(nara::asset::BlendMode::Additive),
        seed: 971,
        layer: 4,
        ..Default::default()
    })?;
    Ok(world
        .spawn((
            owner,
            ChildOf(pilot),
            Transform::from_xy(0.0, -13.0),
            emitter,
        ))
        .id())
}

fn spawn_cell_sparks(
    world: &mut World,
    owner: SceneMember,
    pose: Transform,
    index: usize,
) -> SystemResult<Entity> {
    let emitter = ParticleEmitter2d::new(ParticleEmitterConfig {
        max_particles: 16,
        lifetime_range: (0.25..=0.54).into(),
        speed_range: (34.0..=91.0).into(),
        size_over_life: [6.0, 1.0].into(),
        color_over_life: [
            Color::rgba(1.0, 0.76, 0.27, 0.92),
            Color::rgba(0.96, 0.26, 0.07, 0.0),
        ]
        .into(),
        alpha_mode: AlphaMode::Blend(nara::asset::BlendMode::Additive),
        seed: 4831 + index as u64,
        layer: 3,
        ..Default::default()
    })?;
    Ok(world
        .spawn((
            owner,
            Transform::from_translation(pose.translation),
            emitter,
        ))
        .id())
}

pub(super) fn update_appearance(
    mut commands: Commands,
    (round, arena): (Res<Round>, Res<Arena>),
    (effects, mut restarts): (Option<ResMut<ArenaEffects>>, MessageReader<RunRestarted>),
    (mut animators, mut emitters, mut particles, mut shakes): (
        Query<&mut SpriteAnimator>,
        Query<&mut ParticleEmitter2d>,
        Query<&mut ParticleEmitterState2d>,
        Query<&mut CameraShakeState>,
    ),
    mut gates: Query<(&SpriteSource, &mut Sprite, &mut Transform)>,
    settings: Option<Res<Settings>>,
    mut rumble: Option<ResMut<HapticsMixer>>,
) -> SystemResult {
    let restarted = !restarts.is_empty();
    restarts.clear();
    let Some(mut effects) = effects else {
        return Ok(());
    };
    let thrust = round.moving && round.status() == RoundStatus::Running;
    let clip = if thrust { "thrust" } else { "idle" };
    if let Some(pilot) = effects.pilot
        && let Ok(mut animator) = animators.get_mut(pilot)
    {
        if animator.clip() != clip {
            animator.play(clip);
        } else if restarted {
            animator.restart();
        }
    }
    let rate = if thrust { 48.0 } else { 0.0 };
    if let Some(tail) = effects.tail
        && let Ok(mut emitter) = emitters.get_mut(tail)
        && emitter.rate() != rate
    {
        emitter.set_rate(rate)?;
    }
    let shields = round.shields();
    if restarted {
        effects.reset_transients(&mut shakes, &mut particles, rumble.as_deref_mut());
    }
    let damaged = !restarted && shields < effects.shields;
    if damaged
        && settings
            .as_ref()
            .is_none_or(|settings| settings.shake && !settings.reduce_motion)
        && let Some(camera) = effects.camera
        && let Ok(mut shake) = shakes.get_mut(camera)
    {
        shake.add_trauma(0.86);
    }
    let collected = round.collected_cells();
    let mut picked_up_cell = false;
    for (index, &picked_up) in collected.iter().enumerate() {
        if picked_up && !effects.collected[index] {
            picked_up_cell = true;
            if let Some(cell) = effects.cells[index]
                && let Ok(mut emitter) = particles.get_mut(cell)
            {
                emitter.emit(16);
            }
        }
    }
    let powered = round.can_extract();
    let unlocked_gate = powered && !effects.powered;
    if settings.is_some_and(|settings| settings.rumble)
        && let Some(mixer) = &mut rumble
    {
        play_flight_haptics(mixer, damaged, picked_up_cell, unlocked_gate);
    }
    if powered != effects.powered
        && let Some(gate) = effects.gate
        && let Ok((source, mut sprite, mut pose)) = gates.get_mut(gate)
    {
        let rest = arena.gate.pose.scale;
        if powered {
            commands.entity(gate).insert(
                Tween2d::new(Duration::from_millis(300), Easing::CubicOut)
                    .with_scale(rest.truncate(), rest.truncate() * POWERED_SCALE)
                    .with_tint(source.tint(), GATE_POWERED),
            );
        } else {
            commands.entity(gate).remove::<Tween2d>();
            pose.scale = rest;
            sprite.material.tint = source.tint();
        }
    }
    effects.shields = shields;
    effects.collected = collected;
    effects.powered = powered;
    Ok(())
}

const DAMAGE: HapticSourceId = HapticSourceId(1);
const PICKUP: HapticSourceId = HapticSourceId(2);
const UNLOCK: HapticSourceId = HapticSourceId(3);

fn play_flight_haptics(
    mixer: &mut HapticsMixer,
    damaged: bool,
    picked_up_cell: bool,
    unlocked_gate: bool,
) {
    for (active, source, priority, strong, weak, ms) in [
        (damaged, DAMAGE, 30, 0.66, 0.27, 175),
        (picked_up_cell, PICKUP, 10, 0.10, 0.35, 110),
        (unlocked_gate, UNLOCK, 20, 0.42, 0.58, 200),
    ] {
        if active {
            mixer.submit(HapticCommand::Play(HapticRequest {
                source,
                priority,
                strong,
                weak,
                duration: Duration::from_millis(ms),
                target: HapticTarget::Seat(InputSeatId::PRIMARY),
            }));
        }
    }
}

#[test]
fn damage_preempts_unlock_without_erasing_it_or_vibrating_other_seats() {
    use nara::input::{HapticCapability, HapticPreferences};
    let mut mixer = HapticsMixer::default();
    mixer.route_device(1, 1, InputSeatId::PRIMARY, HapticCapability::Available);
    mixer.route_device(2, 1, InputSeatId::new(2), HapticCapability::Available);
    mixer.set_preferences(
        InputSeatId::PRIMARY,
        HapticPreferences {
            enabled: true,
            intensity: 0.5,
        },
    );
    play_flight_haptics(&mut mixer, true, true, true);
    assert_eq!(mixer.active_sources(1), 3);
    assert_eq!(mixer.active_sources(2), 0);
    assert_eq!(
        mixer.finish_frame(),
        &[GamepadRumble::Pulse {
            gamepad: Some(1),
            strong: 0.33,
            weak: 0.135,
            duration: Duration::from_millis(175)
        }]
    );
    mixer.begin_frame(Duration::from_millis(175));
    assert_eq!(
        mixer.finish_frame(),
        &[GamepadRumble::Pulse {
            gamepad: Some(1),
            strong: 0.21,
            weak: 0.29,
            duration: Duration::from_millis(25)
        }]
    );
}

#[cfg(all(test, not(target_arch = "wasm32")))]
#[test]
fn retry_with_fewer_shields_clears_live_and_queued_effects_without_damage()
-> Result<(), Box<dyn std::error::Error>> {
    use crate::{PilotInput, RunRules, route::STEP};
    use nara::{
        ecs::schedule::IntoScheduleConfigs, input::HapticCapability,
        scene::spatial::SpatialFixedSet,
    };

    let mut app = crate::replay_probe::test_app()?;
    app.init_resource::<Campaign>()?
        .init_resource::<Settings>()?
        .init_resource::<HapticsMixer>()?
        .add_systems(
            FixedUpdate,
            update_appearance.in_set(SpatialFixedSet::TransformWriters),
        )?;
    let world = app.world_mut()?;
    dress_arena(world).unwrap();
    // The replay fixture strips rendering components. Attach the actual game emitters.
    let owner = world.resource::<ArenaEffects>().owner;
    let pilot = world.spawn(Transform::default()).id();
    let tail = spawn_tail(world, owner, pilot).unwrap();
    let sparks = spawn_cell_sparks(world, owner, Transform::default(), 0).unwrap();
    let camera = world
        .spawn((CameraShake::default(), CameraShakeState::default()))
        .id();
    let mut effects = world.resource_mut::<ArenaEffects>();
    effects.tail = Some(tail);
    effects.cells[0] = Some(sparks);
    effects.camera = Some(camera);
    app.step_fixed(STEP)?;
    for entity in [tail, sparks] {
        app.world_mut()?
            .get_mut::<ParticleEmitterState2d>(entity)
            .unwrap()
            .emit(4);
    }
    app.step_fixed(STEP)?;
    let world = app.world_mut()?;
    for entity in [tail, sparks] {
        let mut state = world.get_mut::<ParticleEmitterState2d>(entity).unwrap();
        assert_eq!(state.particle_count(), 4);
        state.emit(2);
    }
    world
        .get_mut::<CameraShakeState>(camera)
        .unwrap()
        .add_trauma(0.8);
    world.resource_mut::<HapticsMixer>().route_device(
        1,
        1,
        InputSeatId::PRIMARY,
        HapticCapability::Available,
    );
    play_flight_haptics(
        world.resource_mut::<HapticsMixer>().into_inner(),
        true,
        false,
        false,
    );
    assert!(world.resource::<HapticsMixer>().active_sources(1) > 0);
    world
        .query::<&mut RunRules>()
        .single_mut(world)?
        .shield_charges = 2;
    world.resource_mut::<PilotInput>().restart = true;
    app.step_fixed(STEP)?;
    let world = app.world();
    assert_eq!(world.resource::<Round>().shields(), 2);
    assert_eq!(world.resource::<ArenaEffects>().shields, 2);
    assert_eq!(world.get::<CameraShakeState>(camera).unwrap().trauma(), 0.0);
    assert_eq!(world.resource::<HapticsMixer>().active_sources(1), 0);
    for entity in [tail, sparks] {
        assert_eq!(
            world
                .get::<ParticleEmitterState2d>(entity)
                .unwrap()
                .particle_count(),
            0
        );
    }
    Ok(())
}

#[cfg(all(test, not(target_arch = "wasm32")))]
#[test]
fn world_clocks_freeze_while_suspended_and_after_escape_but_retry_still_works()
-> Result<(), Box<dyn std::error::Error>> {
    use crate::{
        PilotInput,
        route::{self, STEP},
    };
    let mut app = crate::replay_probe::test_app()?;
    super::install_world_clocks(&mut app)?;
    let world = app.world_mut()?;
    let owner = SceneMember(world.resource::<ArenaInstance>().0);
    let sparks = spawn_cell_sparks(world, owner, Transform::default(), 0).unwrap();
    let tween_entity = world
        .spawn((
            Transform::default(),
            Tween2d::new(Duration::from_millis(300), Easing::CubicOut)
                .with_scale(Vec2::ONE, Vec2::splat(2.0)),
        ))
        .id();
    app.step_fixed(STEP)?;
    let count = |app: &App| {
        app.world()
            .get::<ParticleEmitterState2d>(sparks)
            .unwrap()
            .particle_count()
    };
    let tween_scale = |app: &App| app.world().get::<Transform>(tween_entity).unwrap().scale;
    let queue = |world: &mut World| {
        world
            .get_mut::<ParticleEmitterState2d>(sparks)
            .unwrap()
            .emit(1)
    };
    let frozen_scale = tween_scale(&app);
    queue(app.world_mut()?);
    app.insert_resource(GameplayActive(false))?;
    app.step_fixed(STEP)?;
    assert_eq!(count(&app), 0);
    assert_eq!(tween_scale(&app), frozen_scale);
    app.insert_resource(GameplayActive(true))?;
    app.step_fixed(STEP)?;
    assert_eq!(count(&app), 1);
    assert_ne!(tween_scale(&app), frozen_scale);
    route::follow_points(
        &mut app,
        route::ESCAPE_ROUTE.map(|(x, y)| route::at(x, y)),
        &mut |app, input| {
            *app.world_mut()?.resource_mut::<PilotInput>() = input;
            app.step_fixed(STEP)?;
            Ok(())
        },
    )?;
    assert_eq!(
        app.world().resource::<Round>().status(),
        RoundStatus::Escaped
    );
    queue(app.world_mut()?);
    app.update_with_delta(STEP * 2)?;
    assert_eq!(count(&app), 0);
    app.world_mut()?.resource_mut::<PilotInput>().restart = true;
    app.step_fixed(STEP)?;
    assert_eq!(
        app.world().resource::<Round>().status(),
        RoundStatus::Running
    );
    Ok(())
}
