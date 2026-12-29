use super::{art::*, *};
use nara::sprite_anim::TextureRegion;

pub const KEEPER: Vec3 = Vec3::new(-5.4, 0., -0.76);
pub const GUARD: Vec3 = Vec3::new(3.03, 0., -0.49);

#[derive(Component)]
pub(super) struct Actor(usize);
#[derive(Component)]
pub(super) struct Foot;
#[derive(Component)]
pub(super) struct Spirit(Vec3);
#[derive(Component)]
pub(super) struct Tree;
#[derive(Component)]
pub(super) struct Spark(Vec3);

fn frame(step: usize, row: usize) -> TextureRegion {
    TextureRegion::new(
        Vec2::new(step as f32 / 3., row as f32 * 0.25),
        Vec2::new(1. / 3., 0.25),
    )
}

pub fn spawn(world: &mut World) -> Demo<Entity> {
    let shadow = Mesh3d::from_mesh(geometry::cylinder(0.45, 0.014, 12)?);
    let mut hero = Entity::PLACEHOLDER;
    for (role, p) in [Vec3::ZERO, KEEPER, GUARD].into_iter().enumerate() {
        let sprite = person(role)?
            .with_rim(LinearRgb::new(1., 0.51, 0.15), 0.5)
            .with_uv_rect(frame(0, 0));
        let id = world
            .spawn((Actor(role), sprite, Transform::from_translation(p)))
            .id();
        let mut foot = world.spawn((
            shadow.clone(),
            StandardMaterial::unlit(ink(0x292339)),
            NotShadowCaster,
            Transform::from_translation(p + Vec3::Y * 0.01).with_scale(Vec3::new(1., 1., 0.55)),
        ));
        if role == 0 {
            foot.insert(Foot);
            hero = id;
        }
    }
    world.entity_mut(hero).insert(Sprite3dDirectionalSet {
        slices: (0..4).map(|i| Sprite3dSlice::new(frame(0, i))).collect(),
        ..Default::default()
    });
    let light = lantern()?;
    for (x, y, z) in [
        (-3.05, 2.07, 1.35),
        (3.85, 2., 0.86),
        (-1.95, 1.36, -1.4),
        (2.15, 1.36, -1.4),
        (-7.4, 1.7, -2.57),
        (-4.6, 1.7, -2.57),
        (6.2, 1.68, 2.),
        (7.7, 1.7, 2.65),
        (-1.5, -1.92, 4.),
        (1.6, -2.1, 5.2),
        (-0.38, -2., 6.55),
        (1.43, -1.6, -5.),
        (-2., -1.25, -8.),
    ] {
        let p = Vec3::new(x, y, z);
        world.spawn((
            light.clone(),
            Transform::from_translation(p),
            Spirit(p),
            PointLight {
                color: Color::rgb(1., 0.28, 0.048),
                intensity: 12.,
                range: 4.6,
                shadows_enabled: false,
            },
        ));
    }
    let crowns = [
        maple(12, [0x5b2137, 0x9a2833, 0xc23820, 0xff6b18, 0xffb334])?,
        maple(71, [0x743430, 0xaf5620, 0xe5851a, 0xffbf32, 0xffeb7b])?,
        maple(92, [0x142639, 0x193e42, 0x256053, 0x558045, 0xa1ac4e])?,
    ];
    for i in 0..34 {
        let n = noise(i, 56);
        let z = -5. - (n % 120) as f32 * 0.1;
        let x = (5. + (n / 256 % 105) as f32 * 0.1) * if i % 2 == 0 { 1. } else { -1. };
        let y = (-z - 5.) * 0.3;
        let k = if z < -10. { 2 } else { i as usize % 3 };
        world.spawn((
            Tree,
            crowns[k].clone(),
            Transform::from_xyz(x, y, z)
                .with_scale(Vec3::splat(0.72 + (n / 19 % 46) as f32 * 0.01)),
        ));
    }
    for (x, y, z, k) in [
        (-9.2, 0., -1.9, 0),
        (-8.6, 0., 3.2, 1),
        (9., 0., -2., 0),
        (8.3, -1.5, 5.7, 2),
        (-6.5, -1.5, 6.9, 0),
    ] {
        world.spawn((Tree, crowns[k].clone(), Transform::from_xyz(x, y, z)));
    }
    let spark = Mesh3d::from_mesh(geometry::cuboid(Vec3::splat(0.036))?);
    let gold = StandardMaterial::default().emissive(Vec3::new(5., 1.6, 0.04));
    for i in 0..96 {
        let n = noise(i, 26);
        let p = Vec3::new(
            (n % 170) as f32 * 0.1 - 8.5,
            (n / 300 % 52) as f32 * 0.1 - 0.7,
            (n / 16000 % 125) as f32 * 0.1 - 7.,
        );
        world.spawn((
            Spark(p),
            spark.clone(),
            gold.clone(),
            Transform::from_translation(p),
            NotShadowCaster,
        ));
    }
    Ok(hero)
}

type Cast<'w, 's> = Query<
    'w,
    's,
    (
        &'static Actor,
        &'static mut Transform,
        &'static mut Sprite3d,
        Option<&'static mut Sprite3dDirectionalSet>,
    ),
    Without<Foot>,
>;
pub(super) fn animate(
    j: Res<Journey>,
    clock: Res<VirtualTime>,
    mut cast: Cast,
    mut foot: Single<&mut Transform, With<Foot>>,
) {
    foot.translation = j.pos + Vec3::Y * 0.01;
    for (Actor(role), mut t, mut sprite, dirs) in &mut cast {
        sprite.tint = if j.shot == Shot::Noon {
            Color::rgb(0.74, 0.74, 0.76)
        } else {
            Color::rgb(2.2, 1.96, 1.73)
        };
        if let Some(mut dirs) = dirs {
            t.translation = j.pos;
            dirs.logical_facing = j.facing;
            for (row, slice) in dirs.slices.iter_mut().enumerate() {
                slice.uv_rect = frame([0, 1, 0, 2][j.stride as usize % 4], row);
            }
            sprite.flash_white = j.flash;
            sprite.occluded_silhouette = j.outline.then_some(Sprite3dOccludedSilhouette {
                color: LinearRgb::new(0.06, 0.95, 1.),
                strength: 3.,
                min_depth_gap: 1.55,
                outline_width_texels: 1.,
            });
        } else {
            let beat = (clock.elapsed_seconds() as f32 * 2.2 + *role as f32).sin();
            sprite.uv_rect = frame(usize::from(beat > 0.8), 0);
        }
    }
}

type Sparks<'w, 's> =
    Query<'w, 's, (&'static Spark, &'static mut Transform), (Without<Spirit>, Without<Tree>)>;
pub(super) fn ambient(
    clock: Res<VirtualTime>,
    j: Res<Journey>,
    mut spirits: Query<(&Spirit, &mut Sprite3d, &mut PointLight, &mut Transform)>,
    mut trees: Query<&mut Transform, (With<Tree>, Without<Spirit>)>,
    mut sparks: Sparks,
) {
    let t = clock.elapsed_seconds() as f32;
    for (Spirit(p), mut sprite, mut lamp, mut pose) in &mut spirits {
        let phase = t * 2. + p.x * 5. + p.z;
        let flicker = 1. + 0.09 * (phase * 4.).sin() + 0.12 * phase.cos();
        pose.translation.y = p.y + 0.1 * phase.sin();
        lamp.intensity = if j.shot == Shot::Noon {
            2.
        } else {
            19. * flicker
        };
        sprite.tint = if j.shot == Shot::Noon {
            Color::rgb(1.1, 0.7, 0.46)
        } else {
            Color::rgb(7. * flicker, 3.7 * flicker, 1.4)
        };
        sprite.uv_rect = TextureRegion::new(
            Vec2::new((phase * 3.).floor().rem_euclid(3.) / 3., 0.),
            Vec2::new(1. / 3., 1.),
        );
    }
    for mut tree in &mut trees {
        tree.rotation = Quat::from_rotation_z(0.024 * (t * 1.4 + tree.translation.x).sin());
    }
    for (Spark(p), mut pose) in &mut sparks {
        pose.translation = *p + Vec3::new((t + p.z).sin(), (t + p.x).cos(), 0.) * 0.3;
        pose.scale = Vec3::splat(if j.shot == Shot::Noon {
            0.02
        } else {
            0.84 + 0.72 * (t * 2. + p.z * 3.).sin()
        });
    }
}
