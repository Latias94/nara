use super::*;
use std::f32::consts::TAU;

#[derive(Component)]
pub(super) struct Jet {
    phase: f32,
    offset: Vec3,
}
#[derive(Component)]
pub(super) struct Pulse;
const HERO_PHASE: f32 = -0.85;
const RADIUS: f32 = 7.2;
const HEIGHT: f32 = 2.15;

// Match the rotation in escort.3d.wgsl, including when virtual time is frozen.
fn turn(t: f32, phase: f32) -> Quat {
    Quat::from_rotation_y(t * 0.85 + phase)
}

pub fn camera(i: usize, t: f32) -> Transform {
    let (eye, aim) = match i {
        0 => (Vec3::new(21., 31., 35.), Vec3::new(0., 0., 3.)),
        1 => {
            let q = turn(t, HERO_PHASE);
            let centre = Vec3::new(0., HEIGHT, RADIUS);
            (
                q * (centre + Vec3::new(-4.1, 1.34, 2.35)),
                q * (centre + Vec3::new(1.2, 0.28, -0.12)),
            )
        }
        2 => (Vec3::new(-7.2, 4.45, 16.1), Vec3::new(-4.2, 0.12, 9.6)),
        3 => (Vec3::new(3.1, 3.15, 14.1), Vec3::new(1.9, 3.55, 0.)),
        _ => (Vec3::new(-9., 14., -5. + t.sin()), Vec3::new(1., 1., 1.)),
    };
    Transform::from_translation(eye).looking_at(aim, Vec3::Y)
}

fn centre(i: usize) -> Vec3 {
    Vec3::new(
        0.,
        HEIGHT + [0., 0.2, 2.7, 1.1, 2.3, 0.6][i],
        RADIUS + (i % 2) as f32 * 2.,
    )
}

pub fn spawn(world: &mut World) -> DemoResult {
    let orbit = ShaderMaterial3d::from_wgsl_with_options(
        include_str!("escort.3d.wgsl"),
        Material3dOptions {
            tier: MaterialLayoutTier::LeanPbr,
            // Twice the outermost wing radius covers a half turn.
            vertex_bounds_padding: 24.,
            ..Default::default()
        },
    )?;
    let white = StandardMaterial::matte(Color::rgb(0.72, 0.83, 0.93), 0.29).metallic(0.36);
    let glass = StandardMaterial::matte(Color::rgb(0.012, 0.045, 0.09), 0.18).metallic(0.72);
    let cyan = bay::glow(Vec3::new(0.01, 2.4, 4.8));
    let pink = bay::glow(Vec3::new(4.5, 0.022, 1.25));
    let mut shell = geometry::MeshBuilder3d::new();
    let mut trim = geometry::MeshBuilder3d::new();
    let mut engine = geometry::MeshBuilder3d::new();
    let mut lamps = geometry::MeshBuilder3d::new();
    let shift = Affine3A::from_translation;
    let axial = |x: f32, z: f32| {
        Affine3A::from_rotation_translation(Quat::from_rotation_z(-TAU / 4.), Vec3::new(x, 0., z))
    };
    shell.add_mesh(
        &*geometry::ellipsoid(Vec3::new(1.43, 0.24, 0.39), 24, 12)?,
        shift(Vec3::X * 0.18),
        0,
    )?;
    trim.add_mesh(
        &*geometry::ellipsoid(Vec3::new(0.61, 0.255, 0.28), 24, 12)?,
        shift(Vec3::new(0.27, 0.17, 0.)),
        0,
    )?;
    engine.add_mesh(&*geometry::cylinder(0.15, 0.18, 20)?, axial(-1.22, 0.), 0)?;
    for side in [-1., 1.] {
        let z = side * 0.91;
        let wing = Affine3A::from_rotation_translation(
            Quat::from_rotation_y(-side * 0.8),
            Vec3::new(-0.09, 0., side * 0.53),
        );
        shell.add_mesh(
            &*geometry::beveled_box(Vec3::new(0.58, 0.13, 1.37), 0.044)?,
            wing,
            0,
        )?;
        trim.add_mesh(&*geometry::cylinder(0.23, 1.19, 12)?, axial(-0.36, z), 0)?;
        shell.add_mesh(&*geometry::cone(0.23, 0.71, 12)?, axial(0.59, z), 0)?;
        engine.add_mesh(&*geometry::cylinder(0.18, 0.09, 16)?, axial(-0.98, z), 0)?;
        lamps.add_mesh(&*geometry::torus(0.22, 0.025, 24, 8)?, axial(-0.91, z), 0)?;
        let fin = Quat::from_rotation_z(0.6) * Quat::from_rotation_x(0.35 * side);
        shell.add_mesh(
            &*geometry::beveled_box(Vec3::new(0.28, 0.54, 0.09), 0.038)?,
            Affine3A::from_rotation_translation(fin, Vec3::new(-0.62, 0.33, z)),
            0,
        )?;
        lamps.add_mesh(
            &*geometry::beveled_box(Vec3::new(0.78, 0.047, 0.12), 0.02)?,
            shift(Vec3::new(-0.21, 0.22, z)),
            0,
        )?;
        lamps.add_mesh(
            &*geometry::beveled_box(Vec3::new(0.45, 0.04, 0.075), 0.015)?,
            shift(Vec3::new(-0.59, 0.184, side * 0.14)),
            0,
        )?;
    }
    // One draw per finish, all relative to the same orbital origin. This keeps
    // opaque replay order independent of the tracking camera's changing distance.
    for (builder, mat) in [(shell, white), (trim, glass), (engine, pink), (lamps, cyan)] {
        let mesh = Mesh3d::from_mesh(builder.build()?);
        for i in 0..6 {
            let phase = HERO_PHASE + i as f32 * TAU / 6.;
            let p = centre(i);
            let mut part = world.spawn((
                mesh.clone(),
                mat.clone(),
                orbit.clone(),
                MaterialInstanceData3d(p.extend(phase)),
                Transform::default(),
            ));
            if i == 0 {
                part.insert(Outline3d::VISIBLE.with_color(Color::rgb(0.04, 1.5, 2.5)));
            }
        }
    }
    for i in 0..6 {
        for side in [-1., 1.] {
            let phase = HERO_PHASE + i as f32 * TAU / 6.;
            let offset = centre(i) + Vec3::new(-1.03, 0., side * 0.91);
            let color = if side < 0. {
                Color::rgb(0.04, 2.2, 4.)
            } else {
                Color::rgb(4., 0.035, 1.2)
            };
            world.spawn((
                Jet { phase, offset },
                Transform::from_translation(turn(0., phase) * offset),
                Trail3d::new(TrailSettings3d {
                    lifetime: 0.78,
                    min_distance: 0.025,
                    max_points: 128,
                    width: LifetimeCurve::linear(0.19, 0.),
                    color: LifetimeCurve::linear(color, color.with_alpha(0.)),
                    ..Default::default()
                }),
            ));
        }
    }
    for i in 0..10 {
        let weld = i >= 8;
        let a = i as f32 * TAU / 8.;
        let origin = if weld {
            Vec3::new(if i == 8 { -10. } else { 10. }, 6.8, -7.)
        } else {
            Vec3::new(a.cos() * 2.15, 0.75, a.sin() * 2.15)
        };
        let color = if weld || i % 2 == 0 {
            Color::rgb(6., 2., 0.16)
        } else {
            Color::rgb(0.05, 2.8, 5.)
        };
        world.spawn((
            Transform::from_translation(origin),
            ParticleEmitter3d::new(ParticleSettings3d {
                shape: ParticleShape3d::VelocityStretched {
                    stretch_seconds: 0.041,
                },
                rate: 66.,
                lifetime: 0.78,
                velocity: Vec3::Y * if weld { -1. } else { 4.2 },
                velocity_spread: Vec3::new(1.2, 1.1, 1.2),
                gravity: Vec3::NEG_Y * if weld { 9. } else { 1. },
                drag: 0.25,
                size: LifetimeCurve::linear(0.086, 0.017),
                color: LifetimeCurve::linear(color, color.with_alpha(0.)),
                texture: None,
                soft_depth: 0.1,
                max_particles: 64,
                seed: 341 + i as u64,
            }),
        ));
    }
    Ok(())
}

pub fn animate(
    time: Res<VirtualTime>,
    mut jets: Query<(&Jet, &mut Transform)>,
    mut lamps: Query<&mut PointLight, With<Pulse>>,
) {
    let t = time.elapsed_seconds() as f32;
    for (jet, mut pose) in &mut jets {
        pose.translation = turn(t, jet.phase) * jet.offset;
    }
    for mut lamp in &mut lamps {
        lamp.intensity = 36. + 16. * (t * 4.).sin();
    }
}
