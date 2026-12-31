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

const BERTH_MIN: Vec2 = Vec2::new(-132., -228.);
const BERTH_MAX: Vec2 = Vec2::new(4., -92.);

const GRID_ORIGIN: Vec2 = Vec2::new(-644., -348.);
const TILE_SIZE: f32 = 256.;

// End runs on grid lines before triangulating. This keeps long, thin fans
// from producing rounded slivers at seams and preserves the berth diagonal.
fn bank(left: f32, right: f32, spans: &mut Vec<(Vec2, Vec2)>) {
    let mut xs = vec![left, right];
    let mut ys = vec![-344., 344.];
    let boundaries = |origin: f32, min: f32, max: f32| {
        let first = ((min - origin) / TILE_SIZE).floor() as i32 + 1;
        let end = ((max - origin) / TILE_SIZE).ceil() as i32;
        (first..end).map(move |i| origin + i as f32 * TILE_SIZE)
    };
    xs.extend(boundaries(GRID_ORIGIN.x, left, right));
    ys.extend(boundaries(GRID_ORIGIN.y, -344., 344.));
    if left < 0. {
        xs.extend([EMP_MIN.x, BERTH_MIN.x, BERTH_MAX.x]);
        ys.extend([EMP_MIN.y, EMP_MAX.y, BERTH_MIN.y, BERTH_MAX.y]);
    }
    let mut holes = vec![(BERTH_MIN, BERTH_MAX)];
    for b in BLOCKS {
        if !(left..=right).contains(&b.center.x) {
            continue;
        }
        let half = b.size * 0.5 + Vec2::splat(10.);
        let (min, max) = (b.center - half, b.center + half);
        holes.push((min, max));
        xs.extend([min.x.max(left), max.x.min(right)]);
        ys.extend([min.y, max.y]);
    }
    for axis in [&mut xs, &mut ys] {
        axis.sort_by(f32::total_cmp);
        axis.dedup();
    }
    for y in ys.windows(2) {
        let mut start = None;
        for x in xs.windows(2) {
            let p = Vec2::new(x[0] + x[1], y[0] + y[1]) * 0.5;
            let blocked = holes
                .iter()
                .any(|&(lo, hi)| p.cmpgt(lo).all() && p.cmplt(hi).all());
            if !blocked {
                start.get_or_insert(x[0]);
            }
            let seam = (x[1] - GRID_ORIGIN.x) % TILE_SIZE == 0.
                || x[1] == EMP_MIN.x && (EMP_MIN.y..EMP_MAX.y).contains(&y[0]);
            if !blocked && x[1] != right && !seam {
                continue;
            }
            let Some(x0) = start.take() else { continue };
            let x1 = if blocked { x[0] } else { x[1] };
            // Keep short portals at the landing and explicit cost boundaries.
            if (y[0] - GRID_ORIGIN.y) % TILE_SIZE != 0.
                && x0 != BERTH_MAX.x
                && y[0] != EMP_MIN.y
                && y[0] != EMP_MAX.y
                && let Some((_, hi)) = spans
                    .iter_mut()
                    .rev()
                    .find(|(lo, hi)| lo.x == x0 && hi.x == x1 && hi.y == y[0])
            {
                hi.y = y[1];
            } else {
                spans.push((Vec2::new(x0, y[0]), Vec2::new(x1, y[1])));
            }
        }
    }
}

fn corners(lo: Vec2, hi: Vec2) -> [Vec2; 4] {
    [lo, Vec2::new(hi.x, lo.y), hi, Vec2::new(lo.x, hi.y)]
}

pub(super) fn navigation() -> DemoResult<NavMesh2dQuery> {
    let mut spans = Vec::new();
    bank(-624., 36., &mut spans);
    bank(220., 624., &mut spans);
    spans.push((BERTH_MIN, BERTH_MAX));
    let mut vertices = Vec::new();
    for &(lo, hi) in &spans {
        for point in corners(lo, hi) {
            if !vertices.contains(&point) {
                vertices.push(point);
            }
        }
    }
    let count = vertices.len();
    let mut faces = Vec::new();
    for (lo, hi) in spans {
        // Split shared edges at the same corners on both sides of every run.
        let ring = corners(lo, hi);
        let edges = std::array::from_fn::<_, 4, _>(|i| {
            let (a, b) = (ring[i], ring[(i + 1) % 4]);
            let mut edge = (0..count)
                .filter(|&k| {
                    let p = vertices[k];
                    p.cmpge(a.min(b)).all() && p.cmple(a.max(b)).all()
                })
                .map(|k| k as u32)
                .collect::<Vec<_>>();
            edge.sort_by(|&k, &l| {
                a.distance_squared(vertices[k as usize])
                    .total_cmp(&a.distance_squared(vertices[l as usize]))
            });
            edge
        });
        let inner = vertices.len() as u32;
        if lo == BERTH_MIN {
            // Only this diagonal intersects the swept hull. Keep all T-junctions
            // outside its inset so exact cuts never reach a split boundary.
            vertices.extend(corners(lo + Vec2::splat(4.), hi - Vec2::splat(4.)));
            faces.extend([[inner, inner + 1, inner + 2], [inner, inner + 2, inner + 3]]);
            for (i, edge) in edges.iter().enumerate() {
                let apex = inner + i as u32;
                faces.extend(edge.windows(2).map(|pair| [pair[0], pair[1], apex]));
                faces.push([*edge.last().unwrap(), inner + (i as u32 + 1) % 4, apex]);
            }
        } else if let Some(i) =
            (0..4).find(|&i| edges[i].len() == 2 && edges[(i + 3) % 4].len() == 2)
        {
            // Fan from an existing corner with two unbroken sides.
            for j in [(i + 1) % 4, (i + 2) % 4] {
                faces.extend(
                    edges[j]
                        .windows(2)
                        .map(|pair| [pair[0], pair[1], edges[i][0]]),
                );
            }
        } else {
            vertices.push(lo.midpoint(hi));
            for edge in edges {
                faces.extend(edge.windows(2).map(|pair| [pair[0], pair[1], inner]));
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
    let mesh = NavMesh2dAsset::new_tiled(vertices, faces, GRID_ORIGIN, TILE_SIZE)?;
    let areas = vec![NavAreaId(0); mesh.triangles().len()];
    let mut costs = [1.; 64];
    costs[1] = 20.;
    let mesh = mesh.with_navigation(areas, costs, links.into())?;
    Ok(NavMesh2dQuery::new(Arc::new(mesh))?)
}

pub fn build(world: &mut World, a: &art::Art) -> DemoResult<()> {
    world.insert_resource(navigation()?);
    // Spread route requests over the fixed steps following a surge.
    world.insert_resource(nara::nav::NavRepathConfig::new(2));
    world.spawn((
        barge_pose(HEADINGS.len() - 1),
        NavObstacle2d::rectangle(BARGE_SIZE * 0.5)
            .with_carve(true)
            .with_avoid(false),
        Collider2d::rect(BARGE_SIZE),
        Sprite::from_image(a.barge, BARGE_SIZE)
            .with_layer(3)
            .with_tint(Color::rgb(1.6, 1.45, 1.5)),
        Unlit2d,
    ));
    world.spawn((
        Surge,
        Transform::from_translation(((EMP_MIN + EMP_MAX) * 0.5).extend(0.)),
        Sprite::from_image(a.surge, EMP_MAX - EMP_MIN)
            .with_layer(0)
            .with_tint(Color::rgb(2.2, 1.1, 1.)),
        Unlit2d,
        Visibility::Hidden,
    ));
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

pub(super) const BARGE_SIZE: Vec2 = Vec2::new(84., 30.);
const EMP_MIN: Vec2 = Vec2::new(-114., 112.);
const EMP_MAX: Vec2 = Vec2::new(36., 208.);

#[derive(Component)]
pub struct Surge;

// Validated Tier 1 headings in the runtime's 1/65536-turn units. Arbitrary
// angles can produce non-representable intersections with the berth diagonal.
pub(super) const HEADINGS: [u16; 49] = [
    5998, 6147, 6292, 6438, 6579, 6722, 6870, 7015, 7159, 7305, 7441, 7601, 7739, 7891, 8032, 8175,
    8319, 8466, 8611, 8755, 8898, 9046, 9190, 9321, 9485, 9623, 9770, 9917, 10057, 10205, 10354,
    10494, 10642, 10783, 10932, 11076, 11227, 11366, 11511, 11658, 11800, 11946, 12087, 12239,
    12376, 12514, 12673, 12807, 12961,
];

pub(super) fn barge_pose(frame: usize) -> Transform {
    let t = frame as f32;
    // A quarter step keeps the conservative padding away from rounding ties.
    let yaw = (f32::from(HEADINGS[frame]) + 0.25) * (std::f32::consts::TAU / 65536.);
    Transform::from_xy(-58. + 0.5 * t, -177. + 0.625 * t).with_rotation(Quat::from_rotation_z(yaw))
}

pub(super) fn set_surge(nav: &mut NavMesh2dQuery, active: bool) -> Result<usize, NavQueryError> {
    if active {
        nav.set_area_in_bounds(EMP_MIN + Vec2::ONE, EMP_MAX - Vec2::ONE, NavAreaId(1))
    } else {
        nav.clear_area_overrides()
    }
}

pub fn traffic(
    clock: Res<FixedTime>,
    mut game: ResMut<Game>,
    mut nav: ResMut<NavMesh2dQuery>,
    mut barge: Single<&mut Transform, With<NavObstacle2d>>,
    mut zone: Single<&mut Visibility, With<Surge>>,
) -> SystemResult {
    nav.begin_tick(clock.tick());
    // Subpixel steps at 15 Hz keep carving independent of the flock size.
    let last = HEADINGS.len() - 1;
    let frame = ((game.tick / 4) % (2 * last)).abs_diff(last);
    barge.set_if_neq(barge_pose(frame));
    if game.tick >= game.toggle_at {
        let active = !game.surge;
        set_surge(&mut nav, active)?;
        **zone = if active {
            Visibility::Visible
        } else {
            Visibility::Hidden
        };
        game.surge = active;
        game.toggle_at = game.tick + 420;
    }
    Ok(())
}
