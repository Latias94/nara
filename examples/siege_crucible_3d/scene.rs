//! Shared scenery, peer-specific dynamic layers, and a tactical projection of the same state.
use super::*;
use Vec3 as V;
use nara::texture_gen::{Field2d, PackedOrm, WrapMode, height_to_normal};
use std::f32::consts::{FRAC_PI_2, PI, TAU};
type Mat = StandardMaterial;
const MAP: RenderLayers = RenderLayers::layer(3);
fn side(peer: usize) -> RenderLayers {
    RenderLayers::layer(1 + peer as u8)
}
fn paint(rgb: u32) -> Mat {
    let c = |s: u32| (((rgb >> s) & 255) as f32 / 255.).powf(2.2);
    Mat::matte(Color::rgb(c(16), c(8), c(0)), 0.72)
}
fn paving() -> DemoResult<Mat> {
    let field = Field2d::from_fn(256, 256, |u, v| {
        let y = v * 8.;
        let x = u * 4. + (y.floor() % 2.) * 0.5;
        let edge = ((x.fract() - 0.5).abs() * 2.).max((y.fract() - 0.5).abs() * 2.);
        let grain = (x * 197. + y * 57.).sin() * (y * 183.).cos();
        let tint = (x.floor() * 31. + y.floor() * 52.).sin();
        (0.77 + 0.07 * tint + 0.038 * grain) * (0.32 + 0.68 * ((1. - edge) * 9.).min(1.))
    })?;
    let slot = |im| TextureRef::Image(nara::asset::AssetSlot::inline(im));
    let base = slot(
        field
            .map(|h| h * 0.77)?
            .to_grayscale_image(ImageColorSpace::Srgb)?,
    );
    let normal = slot(height_to_normal(&field, 0.014, WrapMode::Repeat)?);
    let orm = slot(
        PackedOrm {
            ao: Some(&field),
            roughness: &field.map(|h| 1. - 0.3 * h)?,
            metallic: None,
        }
        .pack()?,
    );
    Ok(paint(0xbdbbc2)
        .base_color_texture(base)
        .normal_map(normal)
        .metallic_roughness_texture(orm.clone())
        .occlusion_texture(orm))
}
#[derive(Component)]
pub(super) struct Lens(usize);
#[derive(Component, Clone, Copy)]
enum Motion {
    Body(usize, usize),
    Hammer(usize),
    Flag(f32),
    Fire(f32),
    Arrow(usize),
    Arm(usize),
    Gate,
}
#[derive(Component)]
pub(super) struct Part(Motion, Transform);
struct Kit<'a> {
    w: &'a mut World,
    mesh: [Mesh3d; 5],
    layer: RenderLayers,
    anchor: Option<Motion>,
}
impl Kit<'_> {
    fn piece(&mut self, mesh: usize, p: V, size: V, q: Quat, m: &Mat) {
        let t = Transform::from_translation(p)
            .with_rotation(q)
            .with_scale(size);
        let mut e = self
            .w
            .spawn((self.mesh[mesh].clone(), m.clone(), t, self.layer));
        if let Some(a) = self.anchor {
            e.insert(Part(a, t));
        }
    }
    fn block(&mut self, p: V, size: V, m: &Mat) {
        self.piece(0, p, size, Quat::IDENTITY, m);
    }
    fn drum(&mut self, p: V, size: V, m: &Mat) {
        self.piece(1, p, size, Quat::IDENTITY, m);
    }
    fn beam(&mut self, a: V, b: V, width: f32, m: &Mat) {
        self.piece(
            0,
            (a + b) * 0.5,
            V::new(width, width, a.distance(b)),
            Quat::from_rotation_arc(V::Z, (b - a).normalize()),
            m,
        );
    }
    fn fortress(&mut self) -> DemoResult {
        let stone = paint(0x9a91a1);
        let trim = paint(0xc7bcaa);
        let dark = paint(0x393f55);
        let gold = paint(0xffb33d).metallic(0.45);
        let oak = paint(0x91502d);
        let paving = paving()?;
        let masonry = paving.clone().roughness(0.9);
        self.block(
            V::new(0., -1.6, -6.),
            V::new(100., 0.3, 60.),
            &paint(0x12677e).roughness(0.22),
        );
        for i in 0..120 {
            let x = (i * 19 % 37) as f32 - 18.;
            let z = -((i * i * 17 + i * 23) % 137) as f32 * 0.1;
            self.block(
                V::new(x, -1.44, z),
                V::new(0.35 + (i % 7) as f32 * 0.16, 0.028, 0.096),
                &paint(0x4ca8ac),
            );
        }
        for x in -4..4 {
            for z in 0..5 {
                self.block(
                    V::new(x as f32 * 5. + 2.5, -1., z as f32 * 5. + 2.5),
                    V::new(5., 2., 5.),
                    &paving,
                );
            }
        }
        self.block(
            V::new(0., -0.95, -20.),
            V::new(100., 1.8, 13.),
            &paint(0x637050),
        );
        for i in 0..35 {
            let z = -0.2 - i as f32 * 0.4;
            self.block(
                V::new(0., -0.14, z),
                V::new(8.25, 0.28, 0.38),
                &paint([0x9d6037, 0xae7242, 0x875638, 0xbc8050][i % 4]),
            );
        }
        for s in [-1., 1.] {
            let x = s * 4.05;
            for i in 0..5 {
                let a = V::new(s * (7.2 + i as f32 * 2.35), -0.1, -0.9);
                self.block(a + V::Y * 1.6, V::new(0.84, 4.1, 1.35), &stone);
                self.block(a + V::Y * 3.57, V::new(1.1, 0.34, 1.58), &trim);
            }
            for i in 0..7 {
                let z = -1.35 - i as f32 * 2.;
                self.block(V::new(x, -0.48, z), V::new(0.32, 2.65, 0.32), &oak);
                self.block(V::new(x, 0.85, z), V::new(0.39, 0.15, 0.39), &dark);
            }
            self.block(V::new(x, 0.61, -7.), V::new(0.19, 0.19, 13.), &oak);
            self.block(
                V::new(2.95 * s, 0.015, -7.),
                V::new(0.05, 0.02, 13.8),
                &gold,
            );
            for z in [-4., -10.] {
                self.brazier(V::new(x, 1., z));
            }
            for z in [0., 13.] {
                self.block(V::new(10. * s, 2., z), V::new(14., 4., 2.), &masonry);
                for h in [0.3, 3.85] {
                    self.block(V::new(10. * s, h, z), V::new(14., 0.35, 2.36), &trim);
                }
                for i in 0..12 {
                    self.block(
                        V::new(s * (3.6 + i as f32 * 1.17), 4.4, z),
                        V::new(0.69, 0.93, 1.8),
                        &stone,
                    );
                }
                let center = V::new(s * 5.35, 0., z);
                self.drum(center + V::Y * 3.25, V::new(4.9, 6.5, 4.9), &masonry);
                for (h, r) in [
                    (0.44, 5.34),
                    (1., 5.06),
                    (4.9, 5.05),
                    (5.94, 5.28),
                    (6.33, 5.57),
                ] {
                    self.drum(center + V::Y * h, V::new(r, 0.34, r), &trim);
                }
                for j in 0..14 {
                    let q = Quat::from_rotation_y(j as f32 * TAU / 14.);
                    let radial = q * V::Z;
                    self.piece(
                        0,
                        center + radial * 2.36 + V::Y * 6.94,
                        V::new(0.71, 1.01, 0.74),
                        q,
                        &stone,
                    );
                    if j % 2 == 0 {
                        self.piece(
                            0,
                            center + radial * 2.45 + V::Y * 3.68,
                            V::new(0.19, 1.11, 0.08),
                            q,
                            &dark,
                        );
                    }
                }
                self.brazier(center + V::Y * 6.5);
                self.banner(center + V::new(1.15 * s, 6.5, -0.72), s);
                for i in 0..3 {
                    let x = s * (4.85 + 0.26 * i as f32);
                    self.block(
                        V::new(x, 3.95, z - 2.49),
                        V::new(0.26, 2.9 - 0.35 * (i as f32 - 1.).abs(), 0.1),
                        &paint(0x1545ae),
                    );
                }
                self.block(
                    V::new(5.11 * s, 4.3, z - 2.56),
                    V::new(0.11, 1.12, 0.08),
                    &gold,
                );
                self.block(
                    V::new(5.11 * s, 4.45, z - 2.56),
                    V::new(0.57, 0.12, 0.08),
                    &gold,
                );
            }
            self.block(V::new(11. * s, 2., 7.), V::new(1.6, 4., 14.), &masonry);
            for i in 0..10 {
                self.block(
                    V::new(11. * s, 4.4, 1. + i as f32 * 1.3),
                    V::new(1.55, 0.85, 0.78),
                    &trim,
                );
            }
            for i in 0..9 {
                self.block(
                    V::new(s * 3.15, 0.23 + i as f32 * 0.47, -0.69),
                    V::new(0.55, 0.45, 1.6),
                    &trim,
                );
            }
            self.brazier(V::new(3.35 * s, 2.24, -1.84));
        }
        self.block(V::new(0., 5.65, 0.), V::new(7., 1.84, 1.62), &masonry);
        for s in [-1., 1.] {
            for i in 0..7 {
                let x = (i as f32 - 3.) * 0.83;
                self.block(V::new(x, 5.6, s * 0.84), V::new(0.77, 0.57, 0.13), &stone);
            }
            self.piece(
                0,
                V::new(0., 5.73, s * 0.98),
                V::new(0.73, 0.73, 0.18),
                Quat::from_rotation_z(PI * 0.25),
                &gold,
            );
        }
        for j in 0..15 {
            let a = (j as f32 + 0.5) * PI / 15.;
            let x = 3.17 * a.cos();
            let y = 3.35 + 1.68 * a.sin();
            self.piece(
                0,
                V::new(x, y, -0.1),
                V::new(0.72, 0.62, 2.16),
                Quat::from_rotation_z((-1.68 * a.cos()).atan2(3.17 * a.sin())),
                if j == 7 { &gold } else { &trim },
            );
        }
        for i in -3..=3 {
            self.block(V::new(i as f32, 6.88, 0.), V::new(0.58, 0.83, 1.52), &trim);
        }
        self.block(V::new(0., 6.32, 0.), V::new(7., 0.17, 2.), &trim);
        // Silhouettes on the distant ridge and a warm horizon behind the parapet.
        for i in 0..21 {
            let h = 3. + (i * 19 % 7) as f32;
            self.piece(
                3,
                V::new(i as f32 * 4. - 40., h * 0.5, 24. + (i % 4) as f32),
                V::new(23., h, 14.),
                Quat::IDENTITY,
                &paint(0x9d7386),
            );
        }
        Ok(())
    }
    fn brazier(&mut self, p: V) {
        self.drum(p, V::new(0.7, 0.32, 0.7), &paint(0x362b35));
        self.drum(p + V::Y * 0.17, V::new(0.8, 0.12, 0.8), &paint(0xe79b44));
        for i in -1..=1 {
            let f = i as f32;
            self.anchor = Some(Motion::Fire(p.x + f));
            self.piece(
                3,
                p + V::new(f * 0.17, 0.57, 0.),
                V::new(0.42, 1.15 - 0.4 * f.abs(), 0.45),
                Quat::from_rotation_z(0.3 * f),
                &paint(0xff8926).emissive(V::new(4., 0.78, 0.03)),
            );
        }
        self.anchor = None;
        self.w.spawn((
            PointLight {
                color: Color::rgb(1., 0.26, 0.04),
                intensity: 19.,
                range: 5.,
                shadows_enabled: false,
            },
            Transform::from_translation(p + V::Y * 0.7),
        ));
    }
    fn banner(&mut self, p: V, s: f32) {
        self.drum(p + V::Y * 1.6, V::new(0.08, 3.4, 0.08), &paint(0xebbc6c));
        for i in 0..10 {
            let t = i as f32 * 0.18;
            self.anchor = Some(Motion::Flag(t));
            self.block(
                p + V::new(s * (t + 0.1), 2.58, 0.),
                V::new(0.19, 1.13 - t * 0.19, 0.06),
                &paint(if i == 2 { 0xffb736 } else { 0x194acf }),
            );
        }
        self.anchor = None;
    }
}
impl Kit<'_> {
    fn army(&mut self, peer: usize) {
        self.layer = side(peer);
        let iron = paint(0x273347).metallic(0.36);
        let steel = paint(0xd6ddea).metallic(0.36);
        let gold = paint(0xffb531).metallic(0.32);
        let oak = paint(0x804229);
        for i in 0..=HERO {
            self.anchor = Some(Motion::Body(peer, i));
            let hero = i == HERO;
            let ally = i < ATTACKERS || hero;
            let cloth = paint(if ally { 0xda1e2d } else { 0x1751e9 });
            let trim = if hero { &gold } else { &steel };
            self.block(V::new(0., 0.27, 0.), V::new(0.53, 0.76, 0.38), &iron);
            self.block(V::new(0., 0.36, -0.23), V::new(0.56, 0.9, 0.12), &cloth);
            self.piece(
                0,
                V::new(0., 0.43, -0.302),
                V::new(0.17, 0.17, 0.035),
                Quat::from_rotation_z(PI * 0.25),
                &gold,
            );
            for x in [-0.16, 0.16] {
                self.block(V::new(x, -0.15, 0.02), V::new(0.19, 0.34, 0.36), &iron);
            }
            self.drum(V::new(0., 0.93, 0.), V::new(0.43, 0.42, 0.43), trim);
            self.block(V::new(0., 0.96, 0.19), V::new(0.32, 0.09, 0.09), &iron);
            self.block(V::new(0., 1.21, -0.08), V::new(0.11, 0.24, 0.52), &cloth);
            self.block(V::new(0., 0.66, 0.), V::new(0.79, 0.21, 0.36), trim);
            self.block(V::new(-0.36, 0.32, 0.24), V::new(0.48, 0.74, 0.12), &cloth);
            self.block(V::new(-0.36, 0.32, 0.31), V::new(0.075, 0.63, 0.04), &gold);
            if hero {
                self.anchor = Some(Motion::Hammer(peer));
            }
            self.drum(V::new(0.42, 0.71, 0.12), V::new(0.065, 1.75, 0.065), &oak);
            if hero {
                self.block(V::new(0.42, 1.45, 0.12), V::new(0.32, 0.4, 0.77), &gold);
            } else {
                self.piece(
                    3,
                    V::new(0.42, 1.67, 0.12),
                    V::new(0.18, 0.4, 0.18),
                    Quat::IDENTITY,
                    &steel,
                );
            }
        }
        self.anchor = Some(Motion::Body(peer, ROCK));
        self.piece(2, V::ZERO, V::ONE, Quat::IDENTITY, &paint(0x3c4052));
        for i in SLAB..BODIES {
            self.anchor = Some(Motion::Body(peer, i));
            self.block(
                V::ZERO,
                V::new(0.974, 4., 0.42),
                &paint(if i % 2 == 0 { 0x783622 } else { 0x914626 }),
            );
            for y in [-1.48, 0., 1.48] {
                self.block(V::new(0., y, 0.), V::new(1., 0.21, 0.51), &iron);
                self.drum(V::new(0., y, -0.26), V::splat(0.13), &gold);
            }
        }
        self.anchor = Some(Motion::Arm(peer));
        self.block(V::new(0., 0., -0.63), V::new(0.28, 0.28, 3.1), &oak);
        self.anchor = None;
    }
    fn engine(&mut self) {
        let oak = paint(0x66361f);
        let p = V::new(-2., 0., -11.);
        for s in [-1., 1.] {
            let x = s * 0.71;
            self.block(p + V::new(x, 0.57, 0.), V::new(0.28, 0.29, 2.96), &oak);
            for z in [-1., 1.] {
                self.beam(p + V::new(x, 0.6, z), p + V::new(x, 2., 0.), 0.19, &oak);
                self.piece(
                    1,
                    p + V::new(s, 0.56, z),
                    V::new(1.11, 0.24, 1.11),
                    Quat::from_rotation_z(FRAC_PI_2),
                    &paint(0x382b2a),
                );
                self.block(
                    p + V::new(0., 0.56, z),
                    V::new(2.42, 0.16, 0.16),
                    &paint(0xd29857),
                );
            }
        }
        self.block(p + V::Y * 1.86, V::new(1.9, 0.25, 0.44), &oak);
    }
    fn tactical(&mut self) {
        self.layer = MAP;
        let grid = Mat::unlit(Color::rgb(0.03, 0.62, 0.69));
        let flow = Mat::unlit(Color::rgb(0.77, 1., 0.19));
        let (v, faces) = tactics::mesh();
        for [i, _, _] in faces.into_iter().step_by(2) {
            let a = v[i as usize].with_y(0.045);
            if (a.z as i32) % 2 == 0 {
                self.beam(a, a + V::X, 0.052, &grid);
            }
            if (a.x as i32) % 2 == 0 {
                self.beam(a, a + V::Z, 0.052, &grid);
            }
        }
        for i in 0..108 {
            self.anchor = Some(Motion::Arrow(i));
            self.block(V::ZERO, V::new(0.105, 0.08, 0.82), &flow);
            for x in [-0.24, 0.24] {
                self.beam(V::Z * 0.41, V::new(x, 0., 0.12), 0.105, &flow);
            }
        }
        for i in 0..=HERO {
            self.anchor = Some(Motion::Body(0, i));
            self.piece(
                4,
                V::new(0., 1.78, 0.),
                V::splat(if i == HERO { 2.3 } else { 0.94 }),
                Quat::IDENTITY,
                &Mat::unlit(if i < ATTACKERS || i == HERO {
                    Color::rgb(1., 0.1, 0.055)
                } else {
                    Color::rgb(0.08, 0.55, 1.)
                }),
            );
        }
        self.anchor = Some(Motion::Gate);
        self.block(
            V::Y * 0.23,
            V::new(6., 0.16, 0.42),
            &Mat::unlit(Color::rgb(1., 0.25, 0.03)),
        );
    }
}
pub fn build(w: &mut World, target: RenderTarget) -> DemoResult {
    let mesh = [
        geometry::cuboid(V::ONE)?,
        geometry::cylinder(0.5, 1., 16)?,
        geometry::icosphere(0.5, 2)?,
        geometry::cone(0.5, 1., 8)?,
        geometry::torus(0.39, 0.035, 20, 5)?,
    ]
    .map(Mesh3d::from_mesh);
    let mut kit = Kit {
        w,
        mesh,
        layer: RenderLayers::DEFAULT,
        anchor: None,
    };
    kit.fortress()?;
    kit.engine();
    kit.army(0);
    kit.army(1);
    kit.tactical();
    w.spawn((
        AmbientLight {
            color: Color::rgb(0.54, 0.69, 1.),
            intensity: 0.81,
        },
        RenderLayers::ALL,
    ));
    w.spawn((
        DirectionalLight {
            color: Color::rgb(1., 0.73, 0.46),
            intensity: 3.55,
            shadows_enabled: true,
        },
        Transform::from_xyz(8., 11., -7.).looking_at(V::ZERO, V::Y),
        RenderLayers::ALL,
    ));
    for i in 0..2 {
        w.spawn((
            Lens(i),
            Camera {
                target,
                render_layers: RenderLayers::DEFAULT.union(side(i)),
                projection: CameraProjection::Perspective {
                    fov_y: 49_f32.to_radians(),
                    near: 0.1,
                    far: None,
                },
                order: i as i32,
                clear_color: Some(Color::rgb(0.99, 0.45, 0.22)),
                viewport_clear: true,
                ..Camera::pbr_3d()
            },
            Transform::default(),
            HdrSettings::aces(),
            BloomSettings {
                threshold: 1.35,
                intensity: 0.13,
                ..BloomSettings::hdr()
            },
        ));
    }
    Ok(())
}
pub fn draw(
    duel: NonSend<Match>,
    view: Res<View>,
    mut cameras: Query<(&Lens, &mut Camera, &mut Transform)>,
    mut parts: Query<(&Part, &mut Transform), Without<Lens>>,
) {
    let states = [duel.reference(), duel.game()];
    let s = states[0];
    let t = s.tick as f32 / 60.;
    for (&Lens(i), mut cam, mut pose) in &mut cameras {
        cam.enabled = i == 0 || !view.map;
        cam.normalized_viewport = if view.map {
            None
        } else {
            NormalizedViewport::new(i as f32 * 0.5, 0., 0.5, 1.)
        };
        cam.render_layers = RenderLayers::DEFAULT.union(side(i)).union(if view.map {
            MAP
        } else {
            RenderLayers::NONE
        });
        let (eye, aim) = if view.map {
            (V::new(11., 33., 8.), V::new(0., 0., 0.))
        } else if s.breach > 0 {
            (V::new(0., 11.2, 15.), V::new(0., 1.1, 2.5))
        } else if duel.lag_ms > 0 {
            (V::new(7.7, 7.6, -18.4), V::new(0., 2.2, -4.))
        } else {
            (V::new(2.8, 9.5, -24.), V::new(0., 2.75, -3.9))
        };
        *pose = Transform::from_translation(eye).looking_at(aim, V::Y);
    }
    for (&Part(motion, local), mut out) in &mut parts {
        let mut tr = local;
        match motion {
            Motion::Body(peer, _) | Motion::Hammer(peer) => {
                let index = match motion {
                    Motion::Body(_, n) => n,
                    _ => HERO,
                };
                let body = if peer == 0 {
                    sim::pose(s.poses[index])
                } else {
                    duel.shown[index]
                };
                let mut q = body.rotation;
                if (ATTACKERS..UNITS).contains(&index) {
                    q = Quat::from_rotation_y(PI);
                }
                let scale = if index == HERO { 1.24 } else { 1. };
                if matches!(motion, Motion::Hammer(_)) {
                    let swing = Quat::from_rotation_x(states[peer].swing() * 1.7);
                    tr.translation = V::Y * 0.5 + swing * (local.translation - V::Y * 0.5);
                    tr.rotation = swing * local.rotation;
                }
                tr.translation = body.position + q * tr.translation * scale;
                tr.rotation = q * tr.rotation;
                tr.scale *= scale;
            }
            Motion::Flag(x) => {
                tr.translation.z += 0.19 * (t * 5. - x * 3.).sin() * x;
                tr.translation.y += 0.05 * (t * 7. - x).cos();
            }
            Motion::Fire(x) => {
                tr.scale.y *= 1. + 0.21 * (t * 14. + x * 4.).sin();
            }
            Motion::Arm(peer) => {
                let a = states[peer].launch;
                let phase = if a > 0 {
                    ((s.tick - a) as f32 / 9.).min(1.)
                } else {
                    0.
                };
                let q = Quat::from_rotation_x(phase * 1.8);
                tr.translation = V::new(-2., 1.87, -11.) + q * local.translation;
                tr.rotation = q;
            }
            Motion::Arrow(i) => {
                if let Some(&(p, v)) = s.arrows.get(i) {
                    let q = Quat::from_rotation_y(v.x.atan2(v.y));
                    tr.translation = p + q * local.translation;
                    tr.rotation = q * local.rotation;
                } else {
                    tr.translation.y = -10.;
                }
            }
            Motion::Gate => {
                if s.route {
                    tr.translation.y = -10.;
                }
            }
        }
        *out = tr;
    }
}
