use crate::LabResult;
use Finish::*;
use Shape::*;
use nara::{audio::AudioAcousticMaterial3d, geometry_gen as geo, prelude::*};
use std::{
    f32::consts::{FRAC_PI_2, TAU},
    sync::Arc,
};

pub const PARK: f32 = -2.8;
const X: f32 = 3.5;
const Y: f32 = 1.85;
const SOURCE: Vec3 = Vec3::new(-X, Y, 0.);
const EAR: Vec3 = Vec3::new(X, Y, 0.);
const RAYS: usize = 64;
const BARS: usize = 19;

#[derive(Resource, Clone, Copy)]
pub struct Stage {
    pub emitter: Entity,
    pub door: Entity,
    camera: Entity,
    rings: [Entity; 3],
    bars: [Entity; BARS],
    ray: [Entity; RAYS],
    beacon: Entity,
    spill: Entity,
}

#[derive(Clone, Copy)]
enum Shape {
    Block,
    Drum,
    Ring,
    Ball,
}
#[derive(Clone, Copy)]
enum Finish {
    Carbon,
    Slate,
    Steel,
    Brass,
    Gold,
    Ice,
    Red,
    Pearl,
}

impl Finish {
    fn surface(self) -> StandardMaterial {
        let color =
            |hex: u32| Color::from_srgb_u8((hex >> 16) as u8, (hex >> 8) as u8, hex as u8, 255);
        let mat = |hex| StandardMaterial::matte(color(hex), 0.44);
        let glow = |rgb| mat(0x09131a).emissive(rgb);
        match self {
            Carbon => mat(0x16212c),
            Slate => mat(0x344759).metallic(0.25),
            Steel => mat(0x75899e).metallic(0.49),
            Brass => mat(0xe8a959).metallic(0.51),
            Ice => glow(Vec3::new(0.008, 2.25, 2.1)),
            Gold => glow(Vec3::new(3.8, 1.48, 0.21)),
            Red => glow(Vec3::new(4.5, 0.19, 0.037)),
            Pearl => glow(Vec3::new(2.1, 3.4, 3.9)),
        }
    }
}

struct Kit<'a> {
    world: &'a mut World,
    meshes: [Arc<MeshAsset>; 4],
}

fn v(x: f32, y: f32, z: f32) -> Vec3 {
    Vec3::new(x, y, z)
}
fn round(d: f32, h: f32) -> Vec3 {
    v(d, h, d)
}

impl Kit<'_> {
    fn part(&mut self, shape: Shape, finish: Finish, pos: Vec3, scale: Vec3) -> Entity {
        self.world
            .spawn((
                Mesh3d::from_mesh(self.meshes[shape as usize].clone()),
                finish.surface(),
                Transform::from_translation(pos).with_scale(scale),
            ))
            .id()
    }
    fn rotate(&mut self, id: Entity, rotation: Quat) {
        self.world.get_mut::<Transform>(id).unwrap().rotation = rotation;
    }
    fn rod(&mut self, finish: Finish, a: Vec3, b: Vec3, d: f32) {
        let id = self.part(Drum, finish, a.midpoint(b), round(d, a.distance(b)));
        self.rotate(id, Quat::from_rotation_arc(Vec3::Y, (b - a).normalize()));
    }
    fn light(&mut self, pos: Vec3, color: Color, intensity: f32) -> Entity {
        self.world
            .spawn((
                PointLight {
                    color,
                    intensity,
                    range: 5.5,
                    shadows_enabled: false,
                },
                Transform::from_translation(pos),
            ))
            .id()
    }
    fn room(&mut self) {
        self.part(Block, Carbon, v(0., -0.16, 0.), v(32., 0.24, 22.));
        for i in -8..=8 {
            let x = i as f32 * 1.48;
            self.part(Block, Slate, v(x, -0.04, 0.), v(1.465, 0.08, 14.));
        }
        for z in [-3.9, -1.72, 1.72, 3.9] {
            self.part(Block, Carbon, v(0., 0.004, z), v(24., 0.008, 0.052));
            self.part(Block, Brass, v(0., 0.009, z), v(24., 0.008, 0.018));
        }
        // Diffuser fins alternate depth along a slow wave across the back wall.
        self.part(Block, Carbon, v(0., 3., -5.65), v(36., 9., 0.3));
        for i in -44..=44 {
            let x = i as f32 * 0.31;
            let z = -5.21 + 0.21 * (x * 1.74).cos();
            self.part(Block, Slate, v(x, 3., z), v(0.21, 6., 0.68));
            if i % 9 == 0 {
                self.part(Block, Brass, v(x, 2.8, z + 0.35), v(0.09, 5.5, 0.04));
                self.part(Block, Gold, v(x, 2.8, z + 0.38), v(0.024, 5.5, 0.02));
            }
        }
        for (y, h, finish) in [
            (0.26, 0.52, Carbon),
            (0.52, 0.04, Gold),
            (0.61, 0.12, Brass),
        ] {
            self.part(Block, finish, v(0., y, -4.47), v(30., h, 0.27));
        }
        for i in -3..=3 {
            self.light(v(i as f32 * 3., 1., -4.), Color::rgb(0.22, 0.46, 0.85), 5.);
        }
        for x in [-X, X] {
            for (y, d, h, finish) in [
                (0.08, 2.8, 0.16, Carbon),
                (0.17, 2.67, 0.035, Brass),
                (0.225, 2.56, 0.08, Slate),
                (0.27, 2.16, 0.018, Carbon),
            ] {
                self.part(Drum, finish, v(x, y, 0.), round(d, h));
            }
            self.part(
                Ring,
                if x < 0. { Ice } else { Gold },
                v(x, 0.266, 0.),
                round(2.41, 0.85),
            );
            for i in 0..40 {
                let r = Quat::from_rotation_y(i as f32 * TAU / 40.);
                let pos = v(x, 0.28, 0.) + r * Vec3::Z * 1.12;
                let mark = self.part(Block, Brass, pos, v(0.024, 0.02, 0.085));
                self.rotate(mark, r);
            }
        }
    }

    fn pillar(&mut self) -> ([Entity; 3], [Entity; BARS]) {
        for (y, d, h, finish) in [
            (0.44, 1.56, 0.31, Steel),
            (0.62, 1.44, 0.09, Gold),
            (0.76, 1.31, 0.2, Carbon),
            (1.78, 0.86, 1.87, Ice),
            (1.78, 0.64, 2.17, Pearl),
            (2.81, 1.14, 0.2, Brass),
            (2.96, 1.25, 0.11, Carbon),
            (3.05, 1.01, 0.07, Ice),
            (3.12, 0.72, 0.09, Steel),
        ] {
            self.part(Drum, finish, v(-X, y, 0.), round(d, h));
        }
        for i in 0..12 {
            let r = Quat::from_rotation_y(TAU * i as f32 / 12.);
            let id = self.part(
                Block,
                Brass,
                SOURCE + r * Vec3::Z * 0.48,
                v(0.08, 1.99, 0.12),
            );
            self.rotate(id, r);
        }
        let rings = std::array::from_fn(|i| {
            self.part(
                Ring,
                [Ice, Gold, Pearl][i],
                SOURCE,
                Vec3::splat(1.76 + i as f32 * 0.26),
            )
        });
        let bars = std::array::from_fn(|i| {
            let x = (i as f32 - 9.) * 0.096;
            self.part(
                Block,
                if i % 5 == 0 { Gold } else { Ice },
                v(-X + x, 0.3, 1.04 - 0.45 * x * x),
                v(0.061, 0.2, 0.07),
            )
        });
        self.light(v(-X, 1.85, 0.98), Color::rgb(0.01, 0.94, 1.), 7.);
        (rings, bars)
    }

    fn tripod(&mut self) {
        for i in 0..3 {
            let dir = Quat::from_rotation_y(TAU * (i as f32 + 0.5) / 3.) * Vec3::Z;
            let foot = v(X, 0.34, 0.) + dir * 0.94;
            self.part(Drum, Brass, foot, round(0.27, 0.13));
            let hub = v(X, 1.32, 0.);
            self.rod(Steel, foot, hub, 0.11);
            self.rod(Carbon, foot.lerp(hub, 0.46), hub, 0.17);
            self.rod(Brass, foot.lerp(hub, 0.17), v(X, 0.81, 0.), 0.053);
        }
        for (y, d, h, f) in [
            (0.98, 0.19, 0.64, Brass),
            (1.24, 0.44, 0.26, Carbon),
            (1.39, 0.38, 0.06, Gold),
            (1.61, 0.32, 0.39, Brass),
            (1.99, 0.45, 0.55, Carbon),
            (1.78, 0.46, 0.055, Ice),
        ] {
            self.part(Drum, f, v(X, y, 0.), round(d, h));
        }
        self.part(Ball, Steel, v(X, 2.26, 0.), Vec3::splat(0.44));
        for i in 0..7 {
            self.part(
                Drum,
                Brass,
                v(X, 1.85 + i as f32 * 0.066, 0.),
                round(0.476, 0.035),
            );
        }
        for (d, f) in [(1.64, Brass), (1.52, Gold)] {
            let ring = self.part(Ring, f, EAR + Vec3::Y * 0.13, round(d, 2.6));
            self.rotate(ring, Quat::from_rotation_x(FRAC_PI_2));
        }
        for side in [-1., 1.] {
            self.rod(
                Brass,
                v(X + side * 0.2, 2., 0.),
                v(X + side * 0.82, 2., 0.),
                0.08,
            );
        }
        self.light(v(X, 2.56, 1.1), Color::rgb(1., 0.5, 0.18), 6.);
    }

    fn baffle(&mut self) -> LabResult<(Entity, Entity)> {
        for x in [-0.47, 0.47] {
            self.part(Block, Carbon, v(x, 0.024, -1.3), v(0.21, 0.047, 5.56));
            self.part(Block, Brass, v(x, 0.058, -1.3), v(0.065, 0.04, 5.56));
        }
        let door = self
            .world
            .spawn((
                Transform::from_translation(v(0., 1.65, PARK))
                    .with_rotation(Quat::from_rotation_y(-0.64)),
                Collider3d::Cuboid {
                    half_extents: v(0.27, 1.58, 1.31),
                },
                AudioAcousticMaterial3d::new(0.045, 0.009)?,
            ))
            .id();
        let mut panel = |f, pos, size| {
            let id = self.part(Block, f, pos, size);
            self.world.entity_mut(id).insert(ChildOf(door));
            id
        };
        panel(Carbon, Vec3::ZERO, v(0.5, 3.16, 2.62));
        for side in [-1., 1.] {
            panel(Steel, v(0., side * 1.42, 0.), v(0.62, 0.23, 2.66));
            panel(Brass, v(0., 0., side * 1.28), v(0.6, 3.12, 0.12));
            panel(Steel, v(0., 0., side * 1.36), v(0.43, 2.58, 0.08));
            panel(Gold, v(0.27, side * 1.21, 0.), v(0.04, 0.032, 2.3));
        }
        for i in -4..=4 {
            panel(Slate, v(0.276, 0., i as f32 * 0.259), v(0.07, 2.27, 0.223));
        }
        panel(Carbon, v(0.327, 0., 0.), v(0.082, 0.68, 2.49));
        let beacon = panel(Ice, v(0.38, 0., 0.), v(0.032, 0.084, 2.14));
        for y in [-1.42, 1.42] {
            for z in [-1.18, 1.18] {
                let bolt = self.part(Drum, Carbon, v(0.33, y, z), round(0.109, 0.046));
                self.rotate(bolt, Quat::from_rotation_z(FRAC_PI_2));
                self.world.entity_mut(bolt).insert(ChildOf(door));
            }
        }
        for i in -4..=4 {
            let id = self.part(
                Block,
                Brass,
                v(0.32, -1.42, i as f32 * 0.24),
                v(0.026, 0.22, 0.105),
            );
            self.rotate(id, Quat::from_rotation_x(-0.48));
            self.world.entity_mut(id).insert(ChildOf(door));
        }
        Ok((door, beacon))
    }
}

pub fn build(world: &mut World, target: RenderTarget, clip: Handle<AudioClip>) -> LabResult {
    let camera = world
        .spawn((
            Camera {
                target,
                projection: CameraProjection::Perspective {
                    fov_y: 33f32.to_radians(),
                    near: 0.08,
                    far: None,
                },
                pipeline: CameraPipeline::Pbr3d(Pbr3dCameraConfig {
                    msaa: MsaaSamples::X4,
                    ..Default::default()
                }),
                ..Camera::pbr_3d()
            },
            HdrSettings::aces(),
            BloomSettings {
                enabled: true,
                mode: BloomMode::MipChain,
                threshold: 1.04,
                soft_knee: 0.24,
                intensity: 0.26,
                radius: 7.,
            },
            GtaoSettings {
                enabled: true,
                radius: 0.65,
                intensity: 1.1,
                ..Default::default()
            },
            Transform::default(),
        ))
        .id();
    let mut sun = Transform::from_translation(v(5., 8., 4.));
    sun.look_at(Vec3::ZERO, Vec3::Y);
    world.spawn((
        DirectionalLight {
            color: Color::rgb(1., 0.88, 0.72),
            intensity: 2.35,
            shadows_enabled: true,
        },
        sun,
    ));
    world.spawn(AmbientLight {
        color: Color::rgb(0.63, 0.77, 1.),
        intensity: 0.26,
    });
    world.insert_resource(ShadowConfig3d {
        cascade_resolution: 2048,
        shadow_distance: 25.,
        softness: 1.1,
        ..Default::default()
    });
    let mut listener = Transform::from_translation(EAR);
    listener.look_at(SOURCE, Vec3::Y);
    world.spawn((listener, AudioListener3d));
    // The solo spatial monitor bypasses the music sidechain so the door remains audible.
    let emitter = world
        .spawn((
            Transform::from_translation(SOURCE),
            AudioPlayer {
                looping: true,
                bus: AudioBusId::VOICE,
                ..AudioPlayer::new(clip)
            },
            SpatialAudio3d {
                min_distance: 8.,
                max_distance: 20.,
                ..Default::default()
            },
            AudioOcclusion3d {
                occluded_cutoff_hz: 720.,
                max_gain_attenuation_db: 24.,
                smoothing_speed: 16.,
                ..Default::default()
            },
            AudioOcclusionProbe3d {
                spread_radius: 0.14,
                ..Default::default()
            },
        ))
        .id();
    let mut kit = Kit {
        world,
        meshes: [
            geo::cuboid(Vec3::ONE)?,
            geo::cylinder(0.5, 1., 64)?,
            geo::torus(0.49, 0.011, 80, 10)?,
            geo::sphere(0.5, 32, 16)?,
        ],
    };
    kit.room();
    let (rings, bars) = kit.pillar();
    kit.tripod();
    let (door, beacon) = kit.baffle()?;
    let spill = kit.light(v(0., 1.6, 1.), Color::rgb(0.02, 0.84, 1.), 5.);
    let ray = std::array::from_fn(|i| {
        let pos = SOURCE.lerp(EAR, (i as f32 + 0.5) / RAYS as f32);
        kit.part(Block, Ice, pos, v(0.08, 0.05, 0.046))
    });
    world.insert_resource(Stage {
        emitter,
        door,
        camera,
        rings,
        bars,
        ray,
        beacon,
        spill,
    });
    Ok(())
}

impl Stage {
    pub fn animate(self, world: &mut World, levels: [f32; 4], blocked: bool, preset: usize) {
        let t = world.resource::<VirtualTime>().elapsed_seconds() as f32;
        let mut camera = world.get_mut::<Transform>(self.camera).unwrap();
        camera.translation = [v(2.6, 4.6, 11.3), v(-3.45, 5.7, 11.2), v(0., 3., 11.)][preset];
        camera.look_at(v(0., 0.96, 0.), Vec3::Y);
        let [master, music, sfx, send] = levels.map(|x| x.sqrt().min(1.));
        for (i, id) in self.rings.into_iter().enumerate() {
            let mut ring = world.get_mut::<Transform>(id).unwrap();
            let phase = t * (0.84 + i as f32 * 0.21) + i as f32 * 2.1;
            ring.rotation =
                Quat::from_rotation_y(phase) * Quat::from_rotation_z(0.31 + 0.25 * master);
            ring.translation.y = Y + (i as f32 - 1.) * 0.53 + 0.12 * phase.sin();
        }
        for (i, id) in self.bars.into_iter().enumerate() {
            let level = [master, music, send, master, sfx][i % 5];
            let mut bar = world.get_mut::<Transform>(id).unwrap();
            bar.scale.y = 0.08 + level * (1.44 + 0.65 * (t * 8. + i as f32).sin());
            bar.translation.y = 0.29 + bar.scale.y / 2.;
        }
        let mut light = world.get_mut::<PointLight>(self.spill).unwrap();
        light.color = if blocked {
            Color::rgb(1., 0.095, 0.014)
        } else {
            Color::rgb(0.01, 0.75, 1.)
        };
        light.intensity = 4. + 9. * master;
        let change = world.resource::<crate::Console>().sealed != blocked;
        for (i, id) in self.ray.into_iter().enumerate() {
            let after = i >= RAYS / 2;
            let phase = i as f32 * 0.37 - t * 6.;
            let wave = phase.sin().abs() * (phase * 0.36).cos().powi(4);
            let energy = if blocked && after { 0.09 } else { master + sfx };
            let mut ray = world.get_mut::<Transform>(id).unwrap();
            let edge = (1. - (i as f32 / RAYS as f32 * 2. - 1.).abs()) * 4.;
            ray.scale.y = 0.038 + energy * wave * edge.min(0.83);
            if change {
                let color = if !blocked {
                    Ice
                } else if after {
                    Red
                } else {
                    Gold
                };
                world.entity_mut(id).insert(color.surface());
            }
        }
        if change {
            world
                .entity_mut(self.beacon)
                .insert((if blocked { Red } else { Ice }).surface());
        }
    }
}
