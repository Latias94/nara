use super::*;
use std::sync::Arc;

pub const BASE: Vec2 = Vec2::new(-344., -36.);
const BRIDGES: [f32; 2] = [-160., 160.];

#[derive(Component)]
pub struct Search(pub f32);
#[derive(Component)]
pub struct Beacon;
#[derive(Component)]
pub struct Flanker {
    index: usize,
    returning: bool,
    home: Vec2,
}

#[derive(Clone, Copy)]
struct Block {
    center: Vec2,
    size: Vec2,
    kind: Kind,
}
#[derive(Clone, Copy)]
enum Kind {
    Pier,
    Cargo,
    Pylon,
}
impl Block {
    const fn new(x: f32, y: f32, w: f32, h: f32, kind: Kind) -> Self {
        Self {
            center: Vec2::new(x, y),
            size: Vec2::new(w, h),
            kind,
        }
    }
    fn corners(self) -> Vec<Vec2> {
        let Vec2 { x, y } = self.size * 0.5;
        let cut = match self.kind {
            Kind::Pylon => 8.,
            _ => 4.,
        };
        [
            (-x + cut, y),
            (x - cut, y),
            (x, y - cut),
            (x, -y + cut),
            (x - cut, -y),
            (-x + cut, -y),
            (-x, -y + cut),
            (-x, y - cut),
        ]
        .map(|(x, y)| Vec2::new(x, y))
        .into()
    }
}
use Kind::*;
const BLOCKS: &[Block] = &[
    Block::new(-460., 126., 120., 44., Cargo),
    Block::new(-436., 174., 120., 44., Cargo),
    Block::new(-492., -192., 128., 32., Pier),
    Block::new(-264., -198., 108., 40., Cargo),
    Block::new(-224., 104., 92., 36., Cargo),
    Block::new(-202., 144., 92., 36., Cargo),
    Block::new(-60., 252., 120., 32., Pier),
    Block::new(-40., -256., 112., 36., Cargo),
    Block::new(28., 66., 28., 72., Pier),
    Block::new(28., -66., 28., 72., Pier),
    Block::new(228., 0., 32., 112., Pier),
    Block::new(296., 214., 96., 36., Cargo),
    Block::new(328., -234., 114., 32., Pier),
    Block::new(420., 80., 112., 44., Cargo),
    Block::new(432., 32., 112., 44., Cargo),
    Block::new(494., -112., 96., 36., Cargo),
    Block::new(-154., -96., 24., 24., Pylon),
    Block::new(-296., 40., 24., 24., Pylon),
    Block::new(-566., -72., 24., 24., Pylon),
    Block::new(310., -60., 24., 24., Pylon),
    Block::new(342., 114., 24., 24., Pylon),
    Block::new(536., 198., 24., 24., Pylon),
];

// Cut both banks along expanded obstacle edges so even the smallest post is a hole.
fn navigation() -> DemoResult<NavMesh2dQuery> {
    let mut vertices = Vec::new();
    let mut faces = Vec::new();
    for (left, right) in [(-624., 36.), (220., 624.)] {
        let mut xs = vec![left, right];
        let mut ys = vec![-344., 344.];
        for b in BLOCKS {
            if b.center.x < left || b.center.x > right {
                continue;
            }
            let half = b.size * 0.5 + Vec2::splat(10.);
            xs.extend([
                (b.center.x - half.x).max(left),
                (b.center.x + half.x).min(right),
            ]);
            ys.extend([b.center.y - half.y, b.center.y + half.y]);
        }
        for axis in [&mut xs, &mut ys] {
            axis.sort_by(f32::total_cmp);
            axis.dedup();
        }
        let base = vertices.len() as u32;
        let stride = xs.len() as u32;
        for &y in &ys {
            vertices.extend(xs.iter().map(|&x| Vec2::new(x, y)));
        }
        for (j, y) in ys.windows(2).enumerate() {
            for (i, x) in xs.windows(2).enumerate() {
                let p = Vec2::new(x[0] + x[1], y[0] + y[1]) * 0.5;
                if BLOCKS.iter().any(|b| {
                    (p - b.center)
                        .abs()
                        .cmplt(b.size * 0.5 + Vec2::splat(10.))
                        .all()
                }) {
                    continue;
                }
                let a = base + j as u32 * stride + i as u32;
                faces.extend([[a, a + 1, a + stride + 1], [a, a + stride + 1, a + stride]]);
            }
        }
    }
    let links = BRIDGES.map(|y| OffMeshLink2d {
        start: Vec2::new(32., y),
        end: Vec2::new(224., y),
        area: NavAreaId(0),
        tag: u32::from(y > 0.),
        bidirectional: true,
        cost_multiplier: 1.,
        max_snap_distance: 0.,
    });
    let areas = vec![NavAreaId(0); faces.len()];
    let mesh =
        NavMesh2dAsset::new(vertices, faces)?.with_navigation(areas, [1.; 64], links.into())?;
    Ok(NavMesh2dQuery::new(Arc::new(mesh))?)
}

pub fn build(world: &mut World, a: &art::Art) -> DemoResult<()> {
    world.insert_resource(navigation()?);
    for i in -2..=2 {
        world.spawn((
            Sprite::from_image(a.water, Vec2::new(192., 256.)).with_layer(-6),
            Transform::from_xy(128., i as f32 * 256.),
        ));
    }
    for side in [-1., 1.] {
        for i in 0..8 {
            for j in -7..7 {
                world.spawn((
                    Sprite::from_image(a.deck, Vec2::new(128., 64.))
                        .with_normal_map(a.normal)
                        .with_layer(-5),
                    Transform::from_xy(
                        128. + side * (144. + 128. * i as f32),
                        32. + 64. * j as f32,
                    ),
                ));
            }
        }
        for i in -6..=6 {
            let x = 128. + side * 84.;
            let y = i as f32 * 64.;
            world.spawn((
                Sprite::from_image(a.pier, Vec2::new(64., 12.)).with_layer(-4),
                Transform {
                    translation: Vec3::new(x, y, 0.0),
                    rotation: Quat::from_rotation_z(side * std::f32::consts::FRAC_PI_2),
                    ..Default::default()
                },
            ));
            world.spawn((
                Sprite::from_color(Vec2::new(3., 26.), CYAN).with_layer(-3),
                Transform::from_xy(x - side * 7., y),
                Unlit2d,
            ));
        }
    }
    for y in BRIDGES {
        world.spawn((
            Sprite::from_image(a.bridge, Vec2::new(176., 80.)).with_layer(-2),
            Transform::from_xy(128., y),
        ));
    }
    for b in BLOCKS {
        let sprite = match b.kind {
            Cargo => Sprite::from_image(a.cargo, b.size).with_tint(if b.center.y > 0. {
                Color::rgb(0.76, 0.97, 1.4)
            } else {
                Color::rgb(1.6, 0.74, 0.55)
            }),
            Pier => Sprite::from_image(a.pier, b.size),
            Pylon => Sprite::from_image(a.tower, b.size),
        };
        world.spawn((
            sprite.with_layer(2),
            Transform::from_translation(b.center.extend(0.0)),
            Collider2d::rect(b.size),
            LightOccluder2d::rect(b.size),
            LightOccluderShape2d::polygon(b.corners())?,
            Unlit2d,
        ));
    }
    world.spawn((
        Sprite::from_image(a.colony, Vec2::splat(112.)).with_layer(3),
        Transform::from_translation(BASE.extend(0.0)),
        Unlit2d,
        Beacon,
        PointLight2d::default().with_radius(210.).with_color(CYAN),
    ));
    world.spawn((
        Sprite::from_image(a.ring, Vec2::splat(150.))
            .with_layer(4)
            .with_tint(CYAN),
        Transform::from_translation(BASE.extend(0.0)),
        Unlit2d,
    ));
    for (x, y, angle, color) in [
        (-548., -268., 0.58, AMBER),
        (-266., 286., -1.09, CYAN),
        (-248., -121., -0.24, AMBER),
        (-106., -292., 1.31, CYAN),
        (18., 296., -1.9, AMBER),
        (244., -286., 1.09, PINK),
        (572., 274., -2.34, CYAN),
        (584., -238., 2.6, AMBER),
    ] {
        let pos = Transform::from_xy(x, y);
        world.spawn((
            pos,
            Search(angle),
            SpotLight2d::default()
                .with_color(color)
                .with_radius(510.)
                .with_intensity(12.)
                .with_angles(0.14, 0.29),
            LightShadow2d::default().with_source_radius(4.),
            Sprite::from_image(a.tower, Vec2::splat(46.)).with_layer(4),
            Unlit2d,
        ));
        world.spawn((
            pos,
            Sprite::from_image(a.glow, Vec2::splat(96.))
                .with_layer(5)
                .with_tint(color.with_alpha(0.48)),
            Unlit2d,
        ));
    }
    for index in 0..12 {
        let sign = if index % 2 == 0 { 1. } else { -1. };
        let home = Vec2::new(260. + (index / 2) as f32 * 62., sign * 160.);
        // The banks already include clearance. Keep single-file queues moving through
        // a shared link endpoint without steering away from the next agent in line.
        let agent = NavAgent2d::autonomous(flank(index, START))
            .with_speed(160.)
            .with_acceleration(0.)
            .with_radius(0.)
            .with_max_snap_distance(48.)
            .with_arrival_distance(3.);

        world.spawn((
            Flanker {
                index,
                home,
                returning: false,
            },
            Transform::from_translation(home.extend(0.0)),
            agent,
            Sprite::from_image(a.drone, Vec2::splat(30.))
                .with_tint(PINK)
                .with_layer(8),
            Unlit2d,
            trail(PINK, 4.),
        ));
    }
    Ok(())
}

fn flank(i: usize, player: Vec2) -> Vec2 {
    player + Vec2::from_angle(i as f32 * 2.4) * 82.
}

pub fn agents(
    mut game: ResMut<Game>,
    nav: Res<NavMesh2dQuery>,
    mut squad: Query<(&mut Flanker, &mut NavAgent2d, &mut Transform)>,
) {
    for (mut unit, mut agent, mut t) in &mut squad {
        if agent.velocity().length_squared() > 1. {
            t.rotation = Quat::from_rotation_z(agent.velocity().to_angle());
        }
        if agent.active_off_mesh_link().is_some() {
            game.saw_bridge = true;
            continue;
        }
        if agent.is_finished() {
            unit.returning = !unit.returning;
        }
        if agent.is_finished() || (game.tick + unit.index).is_multiple_of(90) {
            let goal = if unit.returning {
                unit.home
            } else {
                flank(unit.index, game.player)
            };
            if let Some(p) = nav.closest_point(goal, nav.filter()) {
                agent.set_destination(p);
            }
        }
    }
}
