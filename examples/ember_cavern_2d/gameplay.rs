#![forbid(unsafe_code)]

use super::{
    AMBER, CYAN, DemoResult, Preset,
    art::{Art, Image, grain},
    cavern::{self, SEAM, Wall},
};
use nara::{
    core::geom2d::{LineCap2d, Path2d, StrokeStyle2d},
    prelude::*,
    render2d::{
        material::{SdfPrimitive2d, SdfShape2d},
        mesh2d::{DynamicBlend2d, DynamicDraw2d, DynamicMesh2d, DynamicVertex2d},
    },
};
use std::time::Duration;

const START: Vec2 = Vec2::new(6., -173.);
const JUMP: JumpTimers = JumpTimers::new(Duration::from_millis(105), Duration::from_millis(135));
const FLASH: f32 = 0.56;

#[derive(Resource)]
pub struct Game {
    pub preset: Preset,
    pub aim: Option<Vec2>,
    pub time: f32,
    pub has_relic: bool,
    pub restored: bool,
    pub player: Vec2,
    velocity: Vec2,
    facing: f32,
    grounded: bool,
    jump: JumpTimers,
    bomb: Option<Throw>,
    blast: Option<(Vec2, f32)>,
}
impl Default for Game {
    fn default() -> Self {
        Self {
            preset: Preset::Sanctuary,
            aim: None,
            time: 0.,
            has_relic: false,
            restored: false,
            player: START,
            velocity: Vec2::ZERO,
            facing: 1.,
            grounded: false,
            jump: JUMP,
            bomb: None,
            blast: None,
        }
    }
}

// The preview and the fixed-step projectile share a quadratic in normalized flight time.
#[derive(Clone, Copy)]
struct Throw {
    start: Vec2,
    control: Vec2,
    end: Vec2,
    duration: f32,
    t: f32,
}
impl Throw {
    fn aimed(game: &Game) -> Self {
        let target = game.aim.unwrap_or(SEAM);
        let start = game.player + Vec2::new(if target.x < game.player.x { -17. } else { 17. }, 1.);
        let end = start + (target - start).clamp_length_max(550.);
        let duration = (start.distance(end) / 510.).clamp(0.36, 0.89);
        let control = start.midpoint(end) + Vec2::Y * (460. * duration * duration);
        Self {
            start,
            control,
            end,
            duration,
            t: 0.,
        }
    }
    fn point(self) -> Vec2 {
        self.start
            .lerp(self.control, self.t)
            .lerp(self.control.lerp(self.end, self.t), self.t)
    }
    fn path(self) -> DemoResult<Path2d> {
        let mut path = Path2d::new();
        path.move_to(self.start)?;
        path.quad_to(self.control, self.end)?;
        Ok(path)
    }
}

#[derive(Component)]
pub struct Aim {
    path: CachedPath2d,
    texture: Image,
}

impl Aim {
    // Reuse the streamed geometry buffers as the launch point follows the player.
    fn draw(&mut self, game: &Game, mesh: &mut DynamicMesh2d) -> SystemResult {
        if game.bomb.is_some()
            || game.blast.is_some()
            || game.restored
            || game.preset == Preset::Relief
        {
            mesh.clear();
            return Ok(());
        }
        let path = Throw::aimed(game).path()?;
        if !mesh.draws.is_empty() && self.path.path() == &path {
            return Ok(());
        }
        self.path.set_path(path);
        let arc = self.path.mesh()?;
        mesh.begin_write();
        for v in arc.vertices() {
            mesh.extend_vertices(&[DynamicVertex2d {
                position: v.position.to_array(),
                uv: v.uv.to_array(),
                color: v.color,
                dark_color: [0.; 4],
            }]);
        }
        mesh.extend_indices(arc.indices());
        mesh.push_draw(DynamicDraw2d::new(
            self.texture,
            0,
            arc.indices().len() as u32,
        ));
        mesh.finish_write()?;
        Ok(())
    }
}
#[derive(Component)]
pub enum Glow {
    Lantern,
    Ember,
    Guide,
    Flash,
}
#[derive(Component)]
pub enum Ribbon {
    Scarf(Image),
    Wave(Image),
}

pub fn build(world: &mut World, art: &Art) -> DemoResult {
    use KeyCode::*;
    let mut map = ActionMapBuilder::gameplay();
    map.bind_key("jump", KeyW)?
        .bind_key("jump", ArrowUp)?
        .bind_key("throw", Space)?
        .bind_key("throw", KeyE)?
        .bind_mouse("throw", MouseButton::Left)?
        .bind_key("rewind", KeyR)?;
    world.insert_resource(ActionMaps::new(map.build()?));
    let game = Game::default();
    let controller = PlatformerCharacter::new(
        Collider2d::capsule_y(13., 14.),
        PlatformerConfig {
            snap_to_ground: Some(5.),
            ..PlatformerConfig::for_pixels_per_meter(48.)
        },
    )?;
    world.spawn((
        controller,
        Transform::from_xy(START.x, START.y),
        Sprite::from_image(art.explorer.color, Vec2::splat(64.))
            .with_layer(10)
            .with_normal_map(art.explorer.normal),
    ));
    world.spawn((
        DynamicMesh2d::default(),
        Aim {
            texture: art.white,
            path: CachedPath2d::new(
                Throw::aimed(&game).path()?,
                PathStyle2d {
                    fill: None,
                    stroke: Some((
                        StrokeStyle2d {
                            width: 2.,
                            cap: LineCap2d::Round,
                            dash_pattern: vec![6., 8.],
                            ..Default::default()
                        },
                        [1.5, 0.82, 0.29, 0.88],
                    )),
                    ..Default::default()
                },
            ),
        },
        RenderOrder2d {
            layer: 8,
            ..Default::default()
        },
        Unlit2d,
    ));
    for (effect, layer) in [(Ribbon::Scarf(art.silk), 9), (Ribbon::Wave(art.silk), 13)] {
        world.spawn((
            effect,
            DynamicMesh2d::default(),
            RenderOrder2d {
                layer,
                ..Default::default()
            },
        ));
    }
    for (kind, radius, color) in [
        (Glow::Lantern, 5., AMBER),
        (Glow::Ember, 9., AMBER),
        (Glow::Guide, 3., CYAN),
    ] {
        let id = cavern::sdf(
            world,
            None,
            Vec2::ZERO,
            SdfShape2d {
                primitive: SdfPrimitive2d::Circle { radius },
                fill_color: color,
                stroke_color: Color::rgb(1.65, 1.3, 0.8),
                stroke_width: 1.,
                layer: 11,
                ..Default::default()
            },
            radius * 1.7,
            color.with_alpha(0.6),
        )?;
        world.entity_mut(id).insert((
            kind,
            Visibility::Hidden,
            Emissive2d {
                color,
                intensity: 1.,
                gi_strength: 3.,
                ..Default::default()
            },
        ));
    }
    // Feed the flash into radiance cascades without drawing an opaque sprite over the gap.
    world.spawn((
        Glow::Flash,
        Transform::IDENTITY,
        Visibility::Hidden,
        SdfShape2d {
            primitive: SdfPrimitive2d::Circle { radius: 33. },
            ..Default::default()
        },
        Emissive2d {
            color: AMBER,
            intensity: 1.,
            ..Default::default()
        },
    ));
    world.insert_resource(game);
    Ok(())
}

pub fn fixed_embers(world: &mut World) -> SystemResult {
    let dt = world.resource::<FixedTime>().delta_seconds();
    let actions = world.resource::<FixedActionState>();
    let rewind = actions.just_pressed("rewind");
    let fire = actions.just_pressed("throw");
    world.resource_scope(|world, mut wall: Mut<Wall>| -> SystemResult {
        wall.remember(world);
        if rewind {
            wall.rewind(world)?;
            let mut game = world.resource_mut::<Game>();
            *game = Game {
                preset: game.preset,
                aim: game.aim,
                ..Default::default()
            };
            return Ok(());
        }
        let mut game = world.resource_mut::<Game>();
        game.time += dt;
        game.blast = game
            .blast
            .and_then(|(p, age)| (age + dt < FLASH).then_some((p, age + dt)));
        if fire && game.bomb.is_none() {
            game.bomb = Some(Throw::aimed(&game));
            game.blast = None;
        }
        let Some(mut shot) = game.bomb else {
            return Ok(());
        };
        let from = shot.point();
        shot.t = (shot.t + dt / shot.duration).min(1.);
        let delta = shot.point() - from;
        let hit = if let Some(dir) = delta.try_normalize() {
            world.resource::<PhysicsWorld2d>().cast_ray(
                from,
                dir,
                delta.length(),
                Default::default(),
            )?
        } else {
            None
        };
        if hit.is_some() || shot.t >= 1. {
            let impact = hit.map_or(shot.point(), |h| h.point);
            // Center near misses on the keystone so a single direct hit opens a walkable gap.
            let center = if impact.distance(SEAM) < 65. {
                SEAM
            } else {
                impact
            };
            wall.breach(world, center)?;
            let mut game = world.resource_mut::<Game>();
            game.bomb = None;
            game.blast = Some((impact, 0.));
        } else {
            world.resource_mut::<Game>().bomb = Some(shot);
        }
        Ok(())
    })
}

pub fn move_explorer(
    mut game: ResMut<Game>,
    time: Res<FixedTime>,
    keys: Res<ButtonInput<KeyCode>>,
    actions: Res<FixedActionState>,
    physics: Res<PhysicsWorld2d>,
    wall: Res<Wall>,
    mut actor: Single<(&PlatformerCharacter, &mut Transform, &mut Sprite)>,
) -> SystemResult {
    use KeyCode::*;
    let (controller, pose, sprite) = &mut *actor;
    let dt = time.delta_seconds();
    let x = f32::from(keys.pressed(KeyD) || keys.pressed(ArrowRight))
        - f32::from(keys.pressed(KeyA) || keys.pressed(ArrowLeft));
    let change = if x == 0. { 2600. } else { 1800. } * dt;
    game.velocity.x += (x * 253. - game.velocity.x).clamp(-change, change);
    let grounded = game.grounded;
    if game
        .jump
        .tick(time.delta(), grounded, actions.just_pressed("jump"))
    {
        game.velocity.y = 732.;
    } else if actions.just_released("jump") && game.velocity.y > 0. {
        game.velocity.y *= 0.55;
    }
    game.velocity.y = (game.velocity.y - 1420. * dt).max(-870.);
    let sweep = |p, delta| {
        physics.move_platformer(
            controller,
            PhysicsPose2d::new(p, 0.),
            delta,
            time.delta(),
            Default::default(),
        )
    };
    let mut delta = game.velocity * dt;
    // Lift the sweep over tiny joins in the flattened spline, then settle the feet.
    // All three legs are swept so the explorer cannot climb through a low ceiling.
    if grounded && delta.y <= 0. && delta.x != 0. {
        let lift = sweep(game.player, Vec2::Y * delta.x.abs())?.translation;
        game.player += lift;
        let travel = sweep(game.player, Vec2::X * delta.x)?.translation;
        game.player += travel;
        delta = Vec2::Y * (delta.y - lift.y - delta.x.abs());
    }
    let motion = sweep(game.player, delta)?;
    game.player += motion.translation;
    game.player.x = game.player.x.clamp(-612., 612.);
    game.grounded = motion.grounded && game.velocity.y <= 0.;
    if game.grounded || motion.hit_ceiling {
        game.velocity.y = 0.;
    }
    if cavern::in_lava(game.player) || game.player.y < -360. {
        game.player = START;
        game.velocity = Vec2::ZERO;
        game.jump = JUMP;
        game.grounded = false;
    }
    game.has_relic |= game.player.distance(cavern::RELIC) < 43.;
    game.restored |= game.has_relic && wall.is_open() && game.player.distance(cavern::PORTAL) < 67.;
    if x != 0. {
        game.facing = x;
    }
    pose.set_xy(game.player);
    sprite.flip_x = game.facing < 0.;
    let stride = if game.grounded {
        (game.time * 19.).sin() * game.velocity.x.abs() * 0.008
    } else {
        2.
    };
    sprite.size = Vec2::new(64. - stride, 64. + stride);
    Ok(())
}

pub fn splash_spring(
    game: Res<Game>,
    pool: Single<(
        Entity,
        &Transform,
        &WaterSurface2d,
        &mut WaterSurface2dState,
    )>,
    actions: Res<FixedActionState>,
    mut last_step: Local<Option<f32>>,
    mut events: MessageWriter<WaterSplash2d>,
) {
    let (entity, pose, surface, mut waves) = pool.into_inner();
    if actions.just_pressed("rewind") {
        waves.reset();
        *last_step = None;
        return;
    }
    let half = surface.width * 0.5;
    let feet = game.player - Vec2::Y * 27. - pose.xy();
    if game.grounded && feet.x.abs() <= half && feet.y.abs() <= surface.depth {
        if last_step.is_none_or(|x| (x - feet.x).abs() >= 34.) {
            events.write(WaterSplash2d {
                entity,
                local_x: feet.x,
                velocity: if last_step.is_none() { -92. } else { -46. },
                radius: 9.,
            });
            *last_step = Some(feet.x);
        }
    } else {
        *last_step = None;
    }
    if let Some((impact, 0.)) = game.blast {
        let local = impact - pose.xy();
        if local.x.abs() <= half + 18. && local.y.abs() <= 36. {
            events.write(WaterSplash2d {
                entity,
                local_x: local.x.clamp(-half, half),
                velocity: -164.,
                radius: 19.,
            });
        }
    }
}

fn strip(mesh: &mut DynamicMesh2d, count: u32, section: impl Fn(f32) -> [(Vec2, Color); 2]) {
    mesh.begin_write();
    for i in 0..=count {
        let u = i as f32 / count as f32;
        for (v, (p, color)) in section(u).into_iter().enumerate() {
            mesh.extend_vertices(&[DynamicVertex2d {
                position: p.to_array(),
                uv: [u, v as f32],
                color: color.to_array(),
                dark_color: [0.52, 0.018, 0.027, 0.],
            }]);
        }
        if i < count {
            let a = i * 2;
            mesh.extend_indices(&[a, a + 1, a + 2, a + 2, a + 1, a + 3]);
        }
    }
}

fn publish(mesh: &mut DynamicMesh2d, texture: Image, indices: u32) -> SystemResult {
    mesh.push_draw(DynamicDraw2d {
        two_color: true,
        blend: DynamicBlend2d::Additive,
        ..DynamicDraw2d::new(texture, 0, indices)
    });
    mesh.finish_write()?;
    Ok(())
}

fn shockwave(mesh: &mut DynamicMesh2d, texture: Image, center: Vec2, age: f32) -> SystemResult {
    use std::f32::consts::TAU;
    const SEGMENTS: u32 = 128;
    const SPARKS: u32 = 24;
    let fade = 1. - age / FLASH;
    let radius = 18. + 177. * (1. - fade.powi(3));
    strip(mesh, SEGMENTS, |u| {
        let angle = u * TAU;
        let d = Vec2::from_angle(angle);
        let r = radius + 1.6 * (angle * 11.).sin() + 0.8 * (angle * 17.).cos();
        let alpha = fade * (0.47 + 0.12 * (angle * 5.).sin());
        [
            (center + d * r, Color::rgba(1.8, 0.81, 0.21, alpha)),
            (center + d * (r - 2.6), AMBER.with_alpha(0.)),
        ]
    });
    // Independent tapered cinders keep the center of the expanding ring transparent.
    for i in 0..SPARKS {
        let seed = i as i32;
        let d = Vec2::from_angle(TAU * (i as f32 + grain(seed, 13)) / SPARKS as f32);
        let tip =
            center + d * radius * (0.81 + 0.36 * grain(seed, 31)) - Vec2::Y * (116. * age * age);
        let tail = tip - d * (3. + 7. * grain(seed, 11));
        let width = d.perp() * (0.6 + 0.8 * grain(seed, 7));
        for (p, alpha) in [(tip + width, fade), (tip - width, fade), (tail, 0.)] {
            mesh.extend_vertices(&[DynamicVertex2d {
                position: p.to_array(),
                uv: [0.5, 0.2],
                color: [2.7, 1.23, 0.32, alpha],
                dark_color: [0.; 4],
            }]);
        }
        let a = 2 * (SEGMENTS + 1) + 3 * i;
        mesh.extend_indices(&[a, a + 1, a + 2]);
    }
    publish(mesh, texture, SEGMENTS * 6 + SPARKS * 3)
}

pub fn draw(
    game: Res<Game>,
    wall: Res<Wall>,
    aim: Single<(&mut Aim, &mut DynamicMesh2d)>,
    mut ribbons: Query<(&Ribbon, &mut DynamicMesh2d), Without<Aim>>,
    mut lights: Query<(&Glow, &mut Transform, &mut Visibility, &mut Emissive2d), Without<Aim>>,
) -> SystemResult {
    let (mut aim, mut mesh) = aim.into_inner();
    aim.draw(&game, &mut mesh)?;
    for (kind, mut pose, mut visible, mut emission) in &mut lights {
        let state = match kind {
            Glow::Lantern => Some((
                game.player + Vec2::new(20. * game.facing, -3.),
                1.,
                if game.has_relic { 6. } else { 3. },
            )),
            Glow::Guide => wall.route_position(game.time).map(|p| (p, 1., 1.)),
            Glow::Ember => game.bomb.map(|b| (b.point(), 1., 6.)),
            Glow::Flash => game.blast.map(|(p, age)| {
                let fade = 1. - age / FLASH;
                (p, 0.65 + 0.5 * fade, 14. * fade)
            }),
        };
        if let Some((p, scale, power)) = state {
            *visible = Visibility::Inherited;
            pose.set_xy(p);
            pose.scale = Vec3::splat(scale);
            emission.gi_strength = power;
        } else {
            *visible = Visibility::Hidden;
            emission.gi_strength = 0.;
        }
    }
    for (kind, mut mesh) in &mut ribbons {
        match *kind {
            Ribbon::Scarf(texture) => {
                const SEGMENTS: u32 = 28;
                strip(&mut mesh, SEGMENTS, |u| {
                    let wave = (u * 7.8 - game.time * 6.).sin() * u * 10.;
                    let p = game.player
                        + Vec2::new(
                            -game.facing * (9. + u * (74. + game.velocity.x.abs() * 0.07)),
                            3. + u * 14. + wave - game.velocity.y * 0.024 * u,
                        );
                    let w = 6. * (1. - u.powi(4));
                    [
                        (p + Vec2::Y * w, Color::rgba(2.3, 0.84, 0.12, 1. - u * u)),
                        (p - Vec2::Y * w, Color::rgba(1.4, 0.11, 0.03, 1. - u * u)),
                    ]
                });
                publish(&mut mesh, texture, SEGMENTS * 6)?;
            }
            Ribbon::Wave(texture) => {
                if let Some((center, age)) = game.blast {
                    shockwave(&mut mesh, texture, center, age)?;
                } else if !mesh.draws.is_empty() {
                    mesh.clear();
                }
            }
        }
    }
    Ok(())
}
