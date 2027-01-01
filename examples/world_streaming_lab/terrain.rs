//! Retained mesh groups keyed by live cooked placements in the simulation.
use super::*;
use Vec3 as V;
use nara::geometry_gen as geo;
use nara_ecs::bevy_ecs::world::WorldId;
use std::f32::consts::{FRAC_PI_2, TAU};
type Mat = StandardMaterial;
// The six stationary placements per sector are followed by two mobile units.
const PROPS: usize = ROVER;
const VEHICLE: usize = 9 * PROPS;
const ESCORT: usize = VEHICLE + 1;
const DARK: u32 = 0x19283e;
const TRIM: u32 = 0x627997;
const WHITE: u32 = 0xe1e9ec;
const AMBER: u32 = 0xff921c;
const MINT: u32 = 0x37ffdf;
const RED: u32 = 0xff4b35;
const BIOMES: [u32; 9] = [
    0x977d70, 0x507fa2, 0x8c6b92, 0x71906a, 0x448485, 0xaa7050, 0x998a52, 0x7e7399, 0x476e98,
];
fn v(x: f32, y: f32, z: f32) -> V {
    V::new(x, y, z)
}
fn rgb(hex: u32) -> V {
    let ch = |s: u32| (((hex >> s) & 255) as f32 / 255.).powf(2.2);
    v(ch(16), ch(8), ch(0))
}
fn paint(hex: u32) -> Mat {
    let c = rgb(hex);
    Mat::matte(Color::rgb(c.x, c.y, c.z), 0.68)
}
fn neon(hex: u32) -> Mat {
    paint(hex).emissive(rgb(hex) * 3.)
}
#[cfg(feature = "world-3d")]
pub fn populate(w: &mut World) -> DemoResult {
    let mut catalog = WorldStreamingCatalog::default();
    for (i, hex) in BIOMES.into_iter().enumerate() {
        let mut tile = Terrain3d::new(Heightfield3dAsset::from_fn(
            33,
            33,
            Vec2::splat(20.),
            1.,
            |x, z| {
                let rim = ((x.abs().max(z.abs()) - 7.) / 3.).clamp(0., 1.);
                -0.45 * (rim * std::f32::consts::PI).sin().powi(2) * (0.7 + 0.3 * (x + z).cos())
            },
        )?);
        let c = rgb(hex);
        tile.settings.layers[0].base_color = Color::rgb(c.x, c.y, c.z);
        tile.settings.skirt_depth = 0.;
        tile.settings.far_shadow_steps = 24;
        tile.settings.far_shadow_max_distance = 50.;
        catalog.0.insert(
            region(i).scene,
            StreamedTerrain3d {
                center: center(i).as_dvec3().to_array(),
                terrain: tile,
                scatter: None,
            },
        );
    }
    w.insert_resource(catalog);
    let mut vista = Terrain3d::new(Heightfield3dAsset::from_fn(
        161,
        161,
        Vec2::splat(160.),
        1.,
        |x, z| {
            let rim = ((x.abs().max(z.abs()) - 30.) / 22.).clamp(0., 1.);
            let ridge = 0.48
                + 0.22 * (0.21 * x + 0.17 * z).cos()
                + 0.19 * (0.4 * z - 0.13 * x).sin()
                + 0.11 * (0.69 * x + 0.33 * z).sin();
            18. * rim * rim * ridge
        },
    )?);
    vista.settings.is_vista = true;
    vista.settings.layers[0].base_color = Color::rgb(0.085, 0.19, 0.17);
    vista.settings.layers[1].base_color = Color::rgb(0.31, 0.38, 0.47);
    vista.settings.slope_layer = Some(1);
    vista.settings.ring_grid_resolution = 128;
    let entity = w.spawn(vista).id();
    w.insert_resource(Vista(entity));
    Ok(())
}
#[cfg(feature = "world-3d")]
#[derive(Resource)]
struct Vista(Entity);

#[derive(Resource)]
struct Kit {
    meshes: [Mesh3d; 5],
    #[cfg(feature = "world-3d")]
    vista: Entity,
    groups: Vec<Group>,
    camera: Entity,
}
#[derive(Default)]
struct Group {
    source: Option<(WorldId, Entity, bool)>,
    pieces: Vec<(Entity, V)>,
}
struct Builder<'a> {
    w: &'a mut World,
    meshes: &'a [Mesh3d; 5],
    group: &'a mut Group,
    base: V,
}
impl Builder<'_> {
    fn put(&mut self, mesh: usize, p: V, s: V, q: Quat, m: Mat) {
        let t = Transform::from_translation(self.base + p)
            .with_scale(s)
            .with_rotation(q);
        let e = self.w.spawn((self.meshes[mesh].clone(), m, t)).id();
        self.group.pieces.push((e, p));
    }
    fn block(&mut self, p: V, s: V, m: u32) {
        self.put(0, p, s, Quat::IDENTITY, paint(m))
    }
    fn light(&mut self, p: V, s: V, m: u32) {
        self.put(0, p, s, Quat::IDENTITY, neon(m))
    }
    fn drum(&mut self, y: f32, d: f32, h: f32, m: u32) {
        self.put(1, V::Y * y, v(d, h, d), Quat::IDENTITY, paint(m))
    }
    fn ring(&mut self, y: f32, d: f32, m: u32) {
        self.put(2, V::Y * y, v(d, 1., d), Quat::IDENTITY, neon(m))
    }
    fn beam(&mut self, a: V, b: V, width: f32, m: u32) {
        self.put(
            0,
            (a + b) * 0.5,
            v(width, width, a.distance(b)),
            Quat::from_rotation_arc(V::Z, (b - a).normalize()),
            paint(m),
        );
    }
    fn runway(&mut self, i: usize) {
        self.block(v(0., 0.014, 0.), v(19.58, 0.03, 3.6), 0x34495c);
        for j in -6..=6 {
            self.block(v(j as f32 * 1.5, 0.036, 0.), v(0.74, 0.02, 0.082), WHITE);
        }
        for k in 0..4 {
            let q = Quat::from_rotation_y(k as f32 * FRAC_PI_2);
            self.put(
                0,
                q * v(0., 0.04, 9.8),
                v(19.48, 0.088, 0.095),
                q,
                neon(0x45d5ff),
            );
            for side in [-1., 1.] {
                self.put(
                    0,
                    q * v(side * 6., 0.15, 9.42),
                    v(6.4, 0.31, 0.42),
                    q,
                    paint(DARK),
                );
                self.put(
                    0,
                    q * v(side * 6., 0.32, 9.42),
                    v(4.2, 0.05, 0.12),
                    q,
                    neon(MINT),
                );
                self.put(
                    0,
                    q * v(side * 2., 0.07, 9.44),
                    v(0.36, 0.14, 0.6),
                    q,
                    paint(WHITE),
                );
            }
            let corner = q * v(9.1, 0.35, 9.1);
            self.block(corner, v(0.85, 0.7, 0.85), TRIM);
            self.light(corner + V::Y * 0.4, v(0.6, 0.14, 0.6), AMBER);
        }
        // The empty loading bay remains visible after collection.
        let bay = v(if i.is_multiple_of(3) { -6.8 } else { 6.8 }, 0.02, 5.8);
        self.block(bay, v(4.5, 0.04, 2.7), DARK);
        for k in -4..=4 {
            self.put(
                0,
                bay + v(k as f32 * 0.46, 0.03, 1.1),
                v(0.23, 0.02, 0.42),
                Quat::from_rotation_y(0.5),
                paint(AMBER),
            );
        }
        for z in [-1.55, 1.55] {
            self.block(v(0., 0.038, z), v(19.4, 0.02, 0.08), AMBER);
        }
    }
    fn pad(&mut self, i: usize) {
        self.drum(0.15, 6.3, 0.3, DARK);
        self.drum(0.32, 5.8, 0.14, TRIM);
        self.drum(0.4, 5.1, 0.04, 0x233752);
        self.ring(0.43, 4.65, AMBER);
        for side in [-1., 1.] {
            self.block(v(side * 0.72, 0.45, 0.), v(0.42, 0.06, 2.5), WHITE);
        }
        self.block(v(0., 0.45, 0.), v(1.1, 0.06, 0.46), WHITE);
        for k in 0..8 {
            let q = Quat::from_rotation_y(k as f32 * TAU / 8.);
            self.put(0, q * v(0., 0.41, 2.74), v(0.4, 0.1, 0.19), q, neon(WHITE));
        }
        // North launch complex and south observatory occupy the same modular pad.
        match i {
            1 | 6 => {
                self.drum(3.4, 1.76, 5.7, WHITE);
                self.drum(5.3, 1.8, 0.75, DARK);
                self.drum(2.2, 1.8, 0.58, RED);
                self.put(
                    4,
                    V::Y * 7.25,
                    v(1.78, 2., 1.78),
                    Quat::IDENTITY,
                    paint(RED),
                );
                for s in [-1., 1.] {
                    self.put(
                        1,
                        v(s * 1.27, 2., 0.),
                        v(0.85, 3., 0.85),
                        Quat::IDENTITY,
                        paint(AMBER),
                    );
                    self.put(
                        4,
                        v(s * 1.27, 4., 0.),
                        v(0.85, 1., 0.85),
                        Quat::IDENTITY,
                        paint(WHITE),
                    );
                }
            }
            7 | 0 => {
                self.drum(1.4, 4.1, 1.86, WHITE);
                self.drum(1.85, 4.16, 0.52, DARK);
                self.ring(1.7, 4.15, MINT);
                self.put(
                    3,
                    V::Y * 2.42,
                    v(4.55, 4.3, 4.55),
                    Quat::IDENTITY,
                    paint(0x6eb1e6).metallic(0.42),
                );
                self.ring(2.5, 4.49, WHITE);
            }
            _ => {}
        }
    }
    fn solar(&mut self) {
        for row in [-1., 1.] {
            let p = v(0., 1.28, row * 1.64);
            let q = Quat::from_rotation_x(0.42);
            for side in [-1., 1.] {
                self.block(p + v(1.9 * side, -0.7, 0.), v(0.28, 1.42, 0.48), TRIM);
            }
            self.put(0, p, v(6., 0.18, 2.8), q, paint(0x91b4dd));
            for j in 0..6 {
                for z in [-0.65, 0.65] {
                    self.put(
                        0,
                        p + q * v(j as f32 * 0.96 - 2.4, 0.12, z),
                        v(0.89, 0.08, 1.2),
                        q,
                        paint(0x214789).metallic(0.32),
                    );
                }
            }
        }
    }
    fn tower(&mut self, i: usize) {
        let h = 4.6 + ((i * 5) % 7) as f32 * 0.57;
        self.drum(0.5, 4., 1., DARK);
        self.drum(1., 3.65, 0.3, WHITE);
        for j in 0..4 {
            let q = Quat::from_rotation_y(FRAC_PI_2 * j as f32);
            self.beam(q * v(1.3, 1., 1.3), q * v(0.47, h, 0.47), 0.26, WHITE);
            self.beam(q * v(1.15, 1.1, 1.15), q * v(-0.48, h, 0.48), 0.12, TRIM);
        }
        self.drum(h / 2., 1., h, DARK);
        self.drum(h * 0.64, 1.4, 0.76, AMBER);
        self.drum(h, 2., 0.42, TRIM);
        self.ring(h + 0.18, 1.8, MINT);
        if i % 2 == 1 {
            let q = Quat::from_rotation_z(-0.8) * Quat::from_rotation_x(0.47);
            let p = V::Y * (h + 1.48);
            self.drum(h + 0.65, 0.34, 1.35, DARK);
            self.put(1, p, v(3.42, 0.24, 3.42), q, paint(WHITE));
            self.put(2, p + q * V::Y * 0.17, v(3.2, 1., 3.2), q, paint(TRIM));
            self.beam(p, p + q * V::Y * 1.5, 0.15, DARK);
            self.light(p + q * V::Y * 1.5, V::splat(0.32), RED);
        } else {
            self.drum(h + 1.5, 0.25, 3., WHITE);
            for s in [-1., 1.] {
                self.block(v(s * 0.63, h + 1.1, 0.), v(0.43, 1.6, 0.55), AMBER);
            }
            self.light(V::Y * (h + 3.), V::splat(0.39), RED);
        }
    }
    fn signal(&mut self, on: bool) {
        let c = if on { MINT } else { RED };
        self.drum(0.29, 3.2, 0.58, DARK);
        self.drum(0.75, 2.46, 0.45, WHITE);
        self.ring(1., 2.15, c);
        for k in 0..3 {
            let q = Quat::from_rotation_y(k as f32 * TAU / 3.);
            self.put(0, q * v(0., 1.6, 1.18), v(0.46, 2.68, 0.48), q, paint(DARK));
            self.light(q * v(0., 2.94, 1.18), V::splat(0.4), c);
        }
        self.put(3, V::Y * 2., v(1., 2., 1.), Quat::IDENTITY, neon(c));
        if on {
            self.light(V::Y * 4.7, v(0.16, 5.6, 0.16), MINT);
            for (y, d) in [(3.7, 2.8), (4.2, 2.1), (6.3, 1.2)] {
                self.ring(y, d, c);
            }
            self.put(3, V::Y * 7.5, v(0.9, 1.6, 0.9), Quat::IDENTITY, neon(MINT));
        }
    }
    fn cargo(&mut self) {
        for j in 0..3 {
            let p = match j {
                0 => v(-1., 0.8, 0.),
                1 => v(1., 0.8, 0.),
                _ => v(0., 2.4, 0.),
            };
            self.block(p, v(1.94, 1.58, 1.8), if j == 2 { WHITE } else { AMBER });
            for side in [-0.6, 0.6] {
                self.block(p + V::X * side, v(0.23, 1.61, 1.85), DARK);
            }
            self.light(p + V::Z * 0.915, v(0.55, 0.24, 0.04), MINT);
        }
    }
    fn rover(&mut self) {
        self.ring(0.1, 5.6, MINT);
        self.block(v(0., 0.94, 0.), v(4.15, 0.88, 2.38), WHITE);
        self.block(v(0.46, 1.66, 0.), v(2.2, 0.76, 2.14), 0x14364b);
        self.block(v(0.28, 2.1, 0.), v(2., 0.17, 2.21), WHITE);
        self.light(v(0.28, 2.2, 0.), v(1.3, 0.07, 0.38), MINT);
        self.block(v(-1.46, 1.67, 0.), v(0.93, 0.7, 1.98), 0xff4329);
        self.beam(v(-1.6, 2., -0.62), v(-1.84, 3.3, -0.62), 0.08, DARK);
        self.light(v(-1.84, 3.3, -0.62), V::splat(0.22), RED);
        for side in [-1., 1.] {
            self.light(v(2.1, 1.1, side * 0.79), v(0.1, 0.28, 0.54), MINT);
            for x in [-1.46, 0., 1.46] {
                let q = Quat::from_rotation_x(FRAC_PI_2);
                self.put(
                    1,
                    v(x, 0.73, side * 1.27),
                    v(1.37, 0.71, 1.37),
                    q,
                    paint(0x0b101b),
                );
                self.put(
                    1,
                    v(x, 0.73, side * 1.64),
                    v(0.77, 0.09, 0.77),
                    q,
                    paint(TRIM),
                );
            }
        }
    }
    fn drone(&mut self) {
        let gold = 0xffb500;
        self.put(
            3,
            V::ZERO,
            v(2.1, 1.65, 1.7),
            Quat::IDENTITY,
            paint(gold).emissive(v(0.78, 0.26, 0.)),
        );
        self.put(
            1,
            V::Y * 0.74,
            v(0.88, 0.23, 0.88),
            Quat::IDENTITY,
            paint(DARK),
        );
        self.light(V::Y * 0.89, v(0.36, 0.09, 0.36), gold);
        self.block(v(0.32, 0.03, 0.62), v(0.97, 0.36, 0.37), DARK);
        self.light(v(0.45, 0.05, 0.82), v(0.45, 0.18, 0.06), WHITE);
        for s in [-1., 1.] {
            self.block(v(1.04 * s, 0., 0.), v(1.2, 0.29, 0.39), DARK);
            self.put(
                2,
                v(s * 1.47, 0.1, 0.),
                v(1.24, 2.5, 1.24),
                Quat::IDENTITY,
                neon(gold),
            );
            self.put(
                1,
                v(s * 1.47, 0., 0.),
                v(0.58, 0.42, 0.58),
                Quat::IDENTITY,
                paint(gold),
            );
        }
        self.ring(-2.25, 2.4, gold);
    }
}

pub fn build(w: &mut World, target: RenderTarget) -> DemoResult {
    let meshes = [
        geo::cuboid(V::ONE)?,
        geo::cylinder(0.5, 1., 20)?,
        geo::torus(0.5, 0.018, 40, 6)?,
        geo::icosphere(0.5, 1)?,
        geo::cone(0.5, 1., 6)?,
    ]
    .map(Mesh3d::from_mesh);
    #[cfg(not(feature = "world-3d"))]
    w.spawn((
        meshes[0].clone(),
        paint(0x173956),
        Transform::from_xyz(0., -1.5, 0.).with_scale(v(240., 1., 240.)),
    ));
    #[cfg(feature = "world-3d")]
    let vista = {
        let sim = w.non_send::<Lab>().sim.world();
        let terrain = sim
            .get::<Terrain3d>(sim.resource::<Vista>().0)
            .ok_or("missing simulation vista")?
            .clone();
        w.spawn(terrain).id()
    };
    w.spawn(AmbientLight {
        color: Color::rgb(0.55, 0.73, 1.),
        intensity: 0.92,
    });
    w.spawn((
        DirectionalLight {
            color: Color::rgb(1., 0.8, 0.58),
            intensity: 4.2,
            shadows_enabled: true,
        },
        Transform::from_xyz(-8., 10., 5.).looking_at(V::ZERO, V::Y),
    ));
    let camera = w
        .spawn((
            Camera {
                target,
                clear_color: Some(Color::rgb(0.02, 0.04, 0.08)),
                pipeline: CameraPipeline::Pbr3d(Pbr3dCameraConfig {
                    msaa: MsaaSamples::X4,
                    ..Default::default()
                }),
                ..Camera::pbr_3d()
            },
            Transform::default(),
            HdrSettings::aces(),
            BloomSettings {
                threshold: 1.3,
                intensity: 0.14,
                ..BloomSettings::hdr()
            },
        ))
        .id();
    w.insert_resource(Kit {
        meshes,
        #[cfg(feature = "world-3d")]
        vista,
        groups: (0..=ESCORT).map(|_| Group::default()).collect(),
        camera,
    });
    Ok(())
}

fn placement(sim: &Session, index: usize) -> Option<(Entity, bool, V)> {
    let (i, slot) = (index / PROPS, index % PROPS);
    if i == 9 {
        let actor = sim.actor(ROVER + slot)?;
        return Some((actor.entity, false, sim.position(ROVER + slot)?));
    }
    if slot == DECK
        && let Some(id) = sim.partition().instance(proxy(i))
        && let Some(entities) = sim.manager().entities(id)
    {
        return Some((*entities.values().next()?, true, center(i)));
    }
    let entity = sim.prop(i, slot)?;
    Some((
        entity,
        slot == SIGNAL && sim.lit(i),
        sim.world().get::<Transform>(entity)?.translation,
    ))
}

pub fn draw(w: &mut World) {
    w.resource_scope(|w, mut kit: nara_ecs::Mut<Kit>| {
        let Kit {
            groups,
            meshes,
            #[cfg(feature = "world-3d")]
            vista,
            camera,
        } = &mut *kit;
        #[cfg(feature = "world-3d")]
        {
            let sim = w.non_send::<Lab>().sim.world();
            let live = sim.get::<Terrain3d>(sim.resource::<Vista>().0).unwrap();
            if w.get::<Terrain3d>(*vista)
                .unwrap()
                .settings
                .vista_cutout_rects
                != live.settings.vista_cutout_rects
            {
                let rects = live.settings.vista_cutout_rects.clone();
                w.get_mut::<Terrain3d>(*vista)
                    .unwrap()
                    .settings
                    .vista_cutout_rects = rects;
            }
        }
        for (index, group) in groups.iter_mut().enumerate() {
            let sim = &w.non_send::<Lab>().sim;
            let live = placement(sim, index);
            let key = live.map(|(entity, on, _)| (sim.world().id(), entity, on));
            if group.source == key {
                if index >= VEHICLE
                    && let Some((_, _, p)) = live
                {
                    for &(piece, offset) in &group.pieces {
                        w.get_mut::<Transform>(piece).unwrap().translation = p + offset;
                    }
                }
                continue;
            }
            for (e, _) in group.pieces.drain(..) {
                w.despawn(e);
            }
            group.source = key;
            if let Some((_, on, base)) = live {
                let mut b = Builder {
                    w,
                    meshes,
                    group,
                    base,
                };
                #[cfg(not(feature = "world-3d"))]
                if index < VEHICLE && index % PROPS == DECK {
                    let color = if on { DARK } else { BIOMES[index / PROPS] };
                    b.block(v(0., -0.6, 0.), v(19.9, 1.2, 19.9), color);
                }
                match index {
                    VEHICLE => b.rover(),
                    ESCORT => b.drone(),
                    _ => match index % PROPS {
                        DECK if on => {
                            // One distant beacon and a low-poly tower per proxy scene.
                            let p = v(
                                if (index / PROPS).is_multiple_of(3) {
                                    6.3
                                } else {
                                    -6.3
                                },
                                0.,
                                -5.8,
                            );
                            b.put(
                                4,
                                p + V::Y * 2.5,
                                v(2.8, 5., 2.8),
                                Quat::IDENTITY,
                                paint(TRIM),
                            );
                            b.light(p + V::Y * 5., V::splat(0.7), AMBER);
                        }
                        DECK => {
                            #[cfg(feature = "world-3d")]
                            {
                                let sim = b.w.non_send::<Lab>().sim.world();
                                let expected = region(index / PROPS);
                                let Some(terrain) = sim
                                    .resource::<WorldStreamingRuntime>()
                                    .mounted(expected.coord())
                                    .filter(|(key, _)| key.region == expected)
                                    .and_then(|(_, tile)| sim.get::<Terrain3d>(tile?))
                                    .cloned()
                                else {
                                    // Retry the same placement when the payload is published.
                                    b.group.source = None;
                                    continue;
                                };
                                let e =
                                    b.w.spawn((terrain, Transform::from_translation(base))).id();
                                b.group.pieces.push((e, V::ZERO));
                            }
                            b.runway(index / PROPS);
                        }
                        PAD => b.pad(index / PROPS),
                        SOLAR => b.solar(),
                        TOWER => b.tower(index / PROPS),
                        CACHE => b.cargo(),
                        SIGNAL => b.signal(on),
                        _ => continue,
                    },
                }
            }
        }
        let rover = w.non_send::<Lab>().sim.anchor();
        let (focus, eye, height, lift, shift) = match w.resource::<View>().camera {
            0 => (rover * 0.5, v(0.48, 0.98, 1.), 55., -0.7, 0.17),
            1 => (rover, v(0.54, 0.69, 1.), 21., 1.7, 0.08),
            _ => (rover, v(-0.61, 1.28, 1.), 29., 1.2, 0.12),
        };
        let focus = focus + V::Y * lift - V::Y.cross(eye).normalize() * height * shift;
        *w.get_mut::<Transform>(*camera).unwrap() =
            Transform::from_translation(focus + eye.normalize() * 80.).looking_at(focus, V::Y);
        w.get_mut::<Camera>(*camera).unwrap().projection = CameraProjection::Orthographic {
            height,
            zoom: 1.,
            near: 0.1,
            far: 190.,
        };
    });
}
