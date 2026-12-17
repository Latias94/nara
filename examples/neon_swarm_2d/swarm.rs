//! The flock flies above the piers. Ground-level pulses and the player hit solid cover.
use super::*;
use MultiMesh2dInstance as Quad;
use std::f32::consts::TAU;

const BOLTS: usize = 36;
const SHARDS: usize = 180;
const MAX_DRONES: usize = Preset::Extreme.count() - SHARDS - BOLTS;
const LANES: usize = 7;

// Reuse cell storage across ticks. Each sweep only visits cells within its expanded AABB.
const STRIDE: usize = 48;
const ROWS: usize = 26;
fn cell(pos: Vec2) -> (usize, usize) {
    let p = pos / 32. + Vec2::new(24., 13.);
    ((p.x as usize).min(STRIDE - 1), (p.y as usize).min(ROWS - 1))
}

#[derive(Component, Clone, Copy)]
pub enum Batch {
    Drones,
    Shards,
    Pulses,
}

struct Drone {
    phase: f32,
    speed: f32,
    scatter: f32,
    lane: f32,
    size: f32,
    color: Color,
}
impl Drone {
    fn new(i: usize) -> Self {
        let rand = |k| (art::hash(i as u32 * 11 + k) >> 8) as f32 / 16_777_216.;
        let arm = i % LANES;
        let color = match arm {
            0 | 3 | 5 => PINK,
            1 | 4 => Color::rgb(0.45, 0.135, 1.35),
            2 => Color::rgb(0.05, 0.63, 1.35),
            _ => AMBER,
        };
        Self {
            phase: rand(0),
            speed: 0.055 + rand(1) * 0.11,
            scatter: (rand(2) + rand(3) - 1.) * 0.52,
            lane: arm as f32 * TAU / LANES as f32,
            size: 2.7 + rand(4).powi(5) * 7.6,
            color: color.with_alpha(0.14 + rand(5).powi(2) * 0.84),
        }
    }
    fn advance(&mut self, time: f32, dt: f32, scale: f32) -> Quad {
        self.phase = (self.phase + dt * self.speed).fract();
        let r = 1. - self.phase;
        let theta = self.lane
            + self.scatter
            + 1.53 * r
            + 0.26 * (7. * r + self.lane + time * 0.6).sin()
            + time * 0.08;
        let dir = Vec2::from_angle(theta);
        let translation = Vec2::new(-45., 0.) + dir * Vec2::new(100. + r * 588., 72. + r * 308.);
        Quad {
            translation,
            rotation: theta + 3.6,
            scale: Vec2::splat(self.size * scale),
            color: self.color.with_alpha(self.color.a * scale.min(1.)),
            ..Default::default()
        }
    }
}

#[derive(Default, Clone, Copy)]
struct Bolt {
    pos: Vec2,
    velocity: Vec2,
    life: f32,
}

#[derive(Resource)]
pub struct Swarm {
    cells: Vec<Vec<usize>>,
    drones: Vec<Drone>,
    body: Vec<Quad>,
    shards: [Quad; SHARDS],
    shots: [Quad; BOLTS],
    bolts: [Bolt; BOLTS],
    shape: PreparedShape2d,
    impacts: [Vec2; BLAST_COUNT],
    hits: usize,
}

impl Swarm {
    pub fn spawn(world: &mut World, a: &art::Art) -> DemoResult<()> {
        for (batch, image, size, count, layer) in [
            (Batch::Drones, a.drone, Vec2::ONE, MAX_DRONES, 1),
            (Batch::Shards, a.shard, Vec2::ONE, SHARDS, 5),
            (Batch::Pulses, a.pulse, Vec2::new(19., 4.), BOLTS, 7),
        ] {
            world.spawn((
                batch,
                MultiMesh2d::default()
                    .with_instances(MultiMesh2dInstances::new(vec![Quad::default(); count])?)
                    .with_texture(image)
                    .with_layer(layer)
                    .with_size(size)
                    .with_lit(false),
            ));
        }
        // Initialize even hidden instances so a larger preset can be selected while paused.
        let mut drones: Vec<_> = (0..MAX_DRONES).map(Drone::new).collect();
        let body = drones.iter_mut().map(|d| d.advance(0., 0., 1.)).collect();
        world.insert_resource(Self {
            cells: vec![Vec::new(); STRIDE * ROWS],
            drones,
            body,
            shards: [Quad::default(); SHARDS],
            shots: [Quad::default(); BOLTS],
            bolts: [Bolt::default(); BOLTS],
            shape: PreparedShape2d::new(Collider2d::circle(1.6))?,
            impacts: [START; BLAST_COUNT],
            hits: 0,
        });
        Ok(())
    }

    fn fly(&mut self, game: &mut Game, dt: f32, count: usize) {
        for bucket in &mut self.cells {
            bucket.clear();
        }
        let scale = match game.preset {
            Preset::Extreme => 0.71,
            Preset::Swarm => 1.,
            _ => 1.48,
        };
        for (i, (drone, quad)) in self
            .drones
            .iter_mut()
            .zip(&mut self.body)
            .take(count)
            .enumerate()
        {
            *quad = drone.advance(game.time, dt, scale);
            // A subset breaks formation for a dive on the colony. Hits send them back out.
            if i.is_multiple_of(83) {
                let weight = ((drone.phase - 0.5) * 2.).clamp(0., 1.);
                quad.translation = quad.translation.lerp(harbor::BASE, weight);
                quad.rotation = (harbor::BASE - quad.translation).to_angle();
                quad.scale = Vec2::splat(15.);
                quad.color = PINK;
                if quad.translation.distance_squared(harbor::BASE) < 42. * 42. {
                    drone.phase = 0.;
                    game.shield = (game.shield - 1.).max(0.);
                    self.impacts[self.hits % BLAST_COUNT] = quad.translation;
                    self.hits += 1;
                    continue;
                }
            }
            let (x, y) = cell(quad.translation);
            self.cells[y * STRIDE + x].push(i);
        }
        for (i, q) in self.shards.iter_mut().enumerate() {
            let k = i as f32;
            let t = (k * 0.618_034 + game.time * 0.13).fract();
            let angle = k * 2.4 + game.time * 0.48 + t * 2.5 + (k * 7.1).sin() * 0.22;
            let center = if i % 3 == 0 {
                harbor::BASE
            } else {
                game.player
            };
            *q = Quad {
                translation: center + Vec2::from_angle(angle) * (55. + t * t * 180.),
                rotation: angle + game.time,
                scale: Vec2::splat(5. + (angle * 11.).sin() * 2.5),
                color: AMBER,
                ..Default::default()
            };
        }
    }

    fn shoot(&mut self, game: &mut Game, physics: &PhysicsWorld2d, dt: f32) -> SystemResult {
        for (i, bolt) in self.bolts.iter_mut().enumerate() {
            if bolt.life <= 0. {
                let dir = Vec2::from_angle(i as f32 * TAU / BOLTS as f32 + game.time * 0.84);
                let origin = if i % 4 == 0 {
                    harbor::BASE
                } else {
                    game.player
                };
                *bolt = Bolt {
                    pos: origin,
                    velocity: dir * (440. + (i % 7) as f32 * 29.),
                    life: 0.45 + (i % 11) as f32 * 0.039,
                };
            }
            let motion = bolt.velocity * dt;
            let length_squared = motion.length_squared();
            if length_squared == 0. {
                continue;
            }
            let wall = physics.cast_prepared(
                &self.shape,
                PhysicsPose2d::new(bolt.pos, 0.),
                motion,
                PhysicsQueryFilter2d::default(),
            )?;
            let mut fraction = wall.map_or(1., |h| h.fraction);
            let mut target = None;
            // Test the swept segment up to the first wall, keeping the nearest drone.
            let inverse = length_squared.recip();
            let end = bolt.pos + motion * fraction;
            let (x0, y0) = cell(bolt.pos.min(end) - Vec2::splat(7.));
            let (x1, y1) = cell(bolt.pos.max(end) + Vec2::splat(7.));
            for j in (y0..=y1).flat_map(|y| {
                self.cells[y * STRIDE + x0..=y * STRIDE + x1]
                    .iter()
                    .flatten()
                    .copied()
            }) {
                if self.drones[j].phase == 0. {
                    continue;
                }
                let q = &self.body[j];
                let delta = q.translation - bolt.pos;
                let t = delta.dot(motion) * inverse;
                let chord =
                    (1.6 + q.scale.x * 0.34).powi(2) - (delta - motion * t).length_squared();
                if chord < 0. {
                    continue;
                }
                let half = (chord * inverse).sqrt();
                if t + half >= 0. && t - half < fraction {
                    target = Some(j);
                    fraction = (t - half).max(0.);
                }
            }
            bolt.pos += motion * fraction;
            bolt.life -= dt;
            if let Some(j) = target {
                self.drones[j].phase = 0.;
                game.score += 1;
                if j.is_multiple_of(83) {
                    game.shield = (game.shield + 2.).min(100.);
                }
            }
            if wall.is_some() || target.is_some() {
                bolt.life = 0.;
                self.impacts[self.hits % BLAST_COUNT] = bolt.pos;
                self.hits += 1;
            }
            self.shots[i] = Quad {
                translation: bolt.pos,
                rotation: bolt.velocity.to_angle(),
                color: if i % 4 == 0 { AMBER } else { CYAN },
                ..Default::default()
            };
        }
        Ok(())
    }
}

#[derive(Component)]
pub struct Blast(pub usize, pub f32);

pub fn combat(
    mut swarm: ResMut<Swarm>,
    mut game: ResMut<Game>,
    physics: Res<PhysicsWorld2d>,
    clock: Res<FixedTime>,
    mut fx: Query<(&mut Blast, &mut Transform2d, &mut ParticleEmitterState2d)>,
) -> SystemResult {
    let count = game.preset.count() - SHARDS - BOLTS;
    let start = swarm.hits;
    swarm.fly(&mut game, clock.delta_seconds(), count);
    swarm.shoot(&mut game, &physics, clock.delta_seconds())?;
    for (mut blast, mut pose, mut state) in &mut fx {
        blast.1 = (blast.1 - clock.delta_seconds() * 5.).max(0.);
        if (start..swarm.hits).any(|k| k % BLAST_COUNT == blast.0) {
            pose.translation = swarm.impacts[blast.0];
            blast.1 = 1.;
            state.burst(8);
        }
    }
    Ok(())
}

pub fn upload(
    game: Res<Game>,
    swarm: Res<Swarm>,
    mut batches: Query<(&Batch, &mut MultiMesh2d)>,
    mut uploaded: Local<Option<Preset>>,
) -> SystemResult {
    if !swarm.is_changed() && *uploaded == Some(game.preset) {
        return Ok(());
    }
    for (batch, mut mesh) in &mut batches {
        let data: &[Quad] = match batch {
            Batch::Drones => &swarm.body[..game.preset.count() - SHARDS - BOLTS],
            Batch::Shards => &swarm.shards,
            Batch::Pulses => &swarm.shots,
        };
        mesh.instances.set_range(0, data)?;
        mesh.visible_count = Some(data.len() as u32);
    }
    *uploaded = Some(game.preset);
    Ok(())
}
