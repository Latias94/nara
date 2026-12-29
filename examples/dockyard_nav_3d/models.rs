//! Rigid assemblies share unit geometry and batch paint by primitive.
use crate::{DemoResult, sim::HALF};
use nara::prelude::*;
use std::sync::Arc;

const fn v(x: f32, y: f32, z: f32) -> Vec3 {
    Vec3::new(x, y, z)
}
const INK: Vec3 = v(0.017, 0.038, 0.061);
const SLATE: Vec3 = v(0.075, 0.139, 0.174);
const STEEL: Vec3 = v(0.26, 0.395, 0.425);
const SALT: Vec3 = v(0.97, 0.91, 0.74);
const GOLD: Vec3 = v(1., 0.52, 0.018);
const RED: Vec3 = v(0.84, 0.052, 0.026);
const SEA: Vec3 = v(0.015, 0.41, 0.39);
const BLUE: Vec3 = v(0.032, 0.16, 0.32);
const GLASS: Vec3 = v(0.018, 0.105, 0.148);
const SIDES: [f32; 2] = [-1., 1.];

pub struct Kit {
    pub cube: Arc<MeshAsset>,
    pub drum: Arc<MeshAsset>,
    paint: StandardMaterial,
}
impl Kit {
    pub fn new() -> DemoResult<Self> {
        Ok(Self {
            cube: geometry::cuboid(Vec3::ONE)?,
            drum: geometry::cylinder(0.5, 1., 16)?,
            paint: StandardMaterial::matte(Color::WHITE, 0.76),
        })
    }
}
#[derive(Default)]
pub struct Model {
    boxes: Vec<MultiMesh3dInstance>,
    rounds: Vec<MultiMesh3dInstance>,
    lights: Vec<MultiMesh3dInstance>,
}
fn piece(p: Vec3, size: Vec3, q: Quat, color: Vec3) -> MultiMesh3dInstance {
    MultiMesh3dInstance {
        transform: Affine3A::from_scale_rotation_translation(size, q, p),
        color: color.extend(1.),
        ..Default::default()
    }
}
impl Model {
    fn block(&mut self, p: Vec3, size: Vec3, c: Vec3) {
        self.boxes.push(piece(p, size, Quat::IDENTITY, c));
    }
    fn round(&mut self, p: Vec3, size: Vec3, c: Vec3) {
        self.rounds.push(piece(p, size, Quat::IDENTITY, c));
    }
    fn lit(&mut self, p: Vec3, size: Vec3) {
        self.lights.push(piece(p, size, Quat::IDENTITY, Vec3::ONE));
    }
    fn beam(&mut self, a: Vec3, b: Vec3, r: f32, c: Vec3) {
        let d = b - a;
        self.boxes.push(piece(
            a.midpoint(b),
            v(r, d.length(), r),
            Quat::from_rotation_arc(Vec3::Y, d.normalize()),
            c,
        ));
    }
    pub fn spawn(&self, w: &mut World, k: &Kit, name: &str) -> DemoResult<Entity> {
        let root = w
            .spawn((Name::new(name), Transform::default(), Visibility::Inherited))
            .id();
        for (parts, mesh, mat) in [
            (&self.boxes, &k.cube, k.paint.clone()),
            (&self.rounds, &k.drum, k.paint.clone()),
            (
                &self.lights,
                &k.cube,
                StandardMaterial::matte(Color::WHITE, 0.4).emissive(v(4., 1.75, 0.36)),
            ),
        ] {
            if !parts.is_empty() {
                w.spawn((
                    ChildOf(root),
                    MultiMesh3d::from_mesh(mesh.clone(), MultiMesh3dInstances::new(parts.clone())?),
                    mat,
                ));
            }
        }
        Ok(root)
    }
    fn container(&mut self, p: Vec3, c: Vec3) {
        self.block(p, v(4.8, 1.92, 2.1), c);
        for s in SIDES {
            for i in 0..15 {
                self.block(
                    p + v(-2.24 + i as f32 * 0.32, 0., s * 1.06),
                    v(0.11, 1.84, 0.055),
                    c * 0.78,
                );
            }
            for t in SIDES {
                self.block(p + v(2.37 * s, 0., t * 0.54), v(0.12, 1.85, 0.94), c * 0.67);
                self.block(p + v(2.45 * s, 0., t * 0.28), v(0.06, 1.72, 0.05), STEEL);
            }
            self.block(p + v(0., 0.34, s * 1.105), v(0.98, 0.4, 0.025), SALT);
        }
        for i in 0..12 {
            self.block(
                p + v(i as f32 * 0.4 - 2.2, 0.97, 0.),
                v(0.1, 0.035, 2.),
                c * 0.7,
            );
        }
    }
    fn lamp(&mut self, x: f32, z: f32) {
        self.round(v(x, 0.28, z), v(0.36, 0.56, 0.36), INK);
        self.round(v(x, 1.5, z), v(0.105, 3., 0.105), SLATE);
        self.block(v(x, 3., z), v(0.46, 0.09, 0.46), INK);
        self.lit(v(x, 3.22, z), v(0.29, 0.36, 0.29));
        self.block(v(x, 3.44, z), v(0.44, 0.1, 0.44), GOLD);
    }
    fn quay(&mut self) {
        for (x, z, n, m) in [(-6., -3., 15, 11), (24., 3., 4, 5)] {
            let (width, depth) = (n as f32 * 2., m as f32 * 2.);
            self.block(
                v(x + width / 2., -1., z + depth / 2.),
                v(width, 1.8, depth),
                SLATE,
            );
            for i in 0..n {
                for j in 0..m {
                    let value = 0.42 + ((i * 3 + j * 7) % 5) as f32 * 0.016;
                    self.block(
                        v(x + 2. * i as f32 + 1., -0.08, z + 2. * j as f32 + 1.),
                        v(1.975, 0.16, 1.975),
                        v(value, value * 1.04, value),
                    );
                }
            }
            for s in SIDES {
                let edge = z + depth * (1. + s) / 2.;
                self.block(v(x + width / 2., -0.24, edge), v(width, 0.28, 0.24), INK);
                for i in 0..n {
                    let u = x + 2. * i as f32 + 1.;
                    self.block(
                        v(u, 0.07, edge),
                        v(1.86, 0.14, 0.24),
                        if i % 3 == 0 { INK } else { GOLD },
                    );
                    self.block(v(u, -0.85, edge), v(0.33, 1.32, 0.43), SLATE * 0.77);
                    if i % 3 == 1 {
                        let a = v(u, 0., edge - s * 0.47);
                        self.round(a + Vec3::Y * 0.22, v(0.29, 0.44, 0.29), INK);
                        self.round(a + Vec3::Y * 0.46, v(0.45, 0.12, 0.45), GOLD);
                    }
                }
            }
        }
        for z in [1., 15., 4.75, 11.25] {
            for i in 0..10 {
                self.block(v(1. + 2. * i as f32, 0.009, z), v(1.2, 0.014, 0.075), SALT);
            }
        }
        for s in SIDES {
            for x in [26., 30.] {
                self.lamp(x, 8. + s * 4.55);
            }
            for x in [2., 20.] {
                self.lamp(x, 8. + s * 10.25);
            }
            for i in 0..4 {
                self.block(
                    v(31.85, 0.04, 8. + s * (1.5 + i as f32)),
                    v(0.22, 0.08, 0.88),
                    GOLD,
                );
            }
        }
        for (i, c) in [RED, BLUE, SEA, GOLD].into_iter().enumerate() {
            let x = -2.75 + 5.08 * i as f32;
            self.container(v(x, 0.96, -1.32), c);
            if i < 2 {
                self.container(v(x, 2.9, -1.32), [SEA, RED][i]);
            }
        }
        for (i, c) in [BLUE, RED, SEA].into_iter().enumerate() {
            self.container(v(-3., 0.96, 3.5 + 4.6 * i as f32), c);
        }
        self.container(v(-3., 2.89, 3.5), GOLD);
        self.container(v(-2.8, 0.96, 17.35), BLUE);
    }
    fn shed(&mut self) {
        self.block(v(12., 1.35, 8.), v(7.86, 2.7, 3.86), BLUE);
        for s in SIDES {
            let z = 8. + s * 1.94;
            for i in 0..38 {
                self.block(
                    v(8.16 + i as f32 * 0.208, 1.36, z),
                    v(0.065, 2.68, 0.08),
                    STEEL,
                );
            }
            for i in 0..7 {
                self.block(
                    v(9. + i as f32, 2.05, z + s * 0.05),
                    v(0.91, 0.62, 0.046),
                    GLASS,
                );
            }
            self.block(v(12., 0.28, z), v(7.98, 0.52, 0.12), SLATE);
            let x = 12. + s * 3.95;
            self.block(v(x, 1.08, 8.), v(0.075, 2.16, 2.8), INK);
            for i in 0..10 {
                self.block(
                    v(x + s * 0.045, 0.14 + 0.19 * i as f32, 8.),
                    v(0.056, 0.17, 2.63),
                    STEEL,
                );
            }
            self.lit(v(x + s * 0.1, 2.44, 8.), v(0.12, 0.09, 1.42));
            let q = Quat::from_rotation_x(s * 0.21);
            self.boxes
                .push(piece(v(12., 2.91, 8. + s), v(8.18, 0.18, 2.1), q, SLATE));
            for i in 0..11 {
                self.boxes.push(piece(
                    v(8.18 + i as f32 * 0.76, 3.03, 8. + s),
                    v(0.06, 0.055, 2.1),
                    q,
                    STEEL,
                ));
            }
            for i in 0..3 {
                self.boxes.push(piece(
                    v(9.32 + i as f32 * 0.76, 3.03, 8. + s),
                    v(0.66, 0.06, 1.58),
                    q,
                    GLASS,
                ));
            }
        }
        self.block(v(12., 3.18, 8.), v(8.28, 0.14, 0.18), SALT);
        for x in [13., 14.7] {
            self.round(v(x, 3.36, 8.), v(0.68, 0.54, 0.68), STEEL);
            self.round(v(x, 3.68, 8.), v(0.84, 0.12, 0.84), INK);
        }
    }
    fn gate(&mut self) {
        for s in SIDES {
            let z = 8. + s * 2.22;
            self.block(v(23., 1.9, z), v(1.18, 3.8, 0.44), BLUE);
            for x in [22.35, 23.65] {
                self.block(v(x, 1.9, z), v(0.14, 3.8, 0.46), GOLD);
                self.lit(v(x, 2.86, z), v(0.16, 0.48, 0.26));
            }
            for i in 0..11 {
                self.block(
                    v(23., 1.1, z + s * (0.4 + i as f32 * 0.77)),
                    v(0.15, 2.2, 0.15),
                    SLATE,
                );
            }
            for h in [0.34, 1.14, 2.] {
                self.block(v(23., h, z + s * 4.), v(0.12, 0.12, 8.), STEEL);
            }
        }
        self.block(v(23., 3.75, 8.), v(1.52, 0.6, 5.14), INK);
        for i in 0..10 {
            self.boxes.push(piece(
                v(23., 3.75, 5.75 + 0.5 * i as f32),
                v(1.55, 0.5, 0.23),
                Quat::from_rotation_x(-0.4),
                GOLD,
            ));
        }
    }
    fn gantry(&mut self) {
        // Back truss and two cantilevers keep the foreground of the lift bay open.
        for x in [7.4, 16.6] {
            self.block(v(x, 0.23, 10.26), v(0.75, 0.46, 0.52), INK);
            self.block(v(x, 3., 10.26), v(0.38, 6., 0.36), GOLD);
            self.beam(v(x, 4., 10.26), v(x, 6., 13.), 0.22, RED);
            self.block(v(x, 6., 11.86), v(0.44, 0.46, 4.28), GOLD);
            for j in 0..5 {
                self.block(
                    v(x, 0.55 + j as f32 * 0.27, 10.26),
                    v(0.4, 0.115, 0.38),
                    INK,
                );
            }
        }
        for y in [5.9, 6.94] {
            self.block(v(12., y, 10.26), v(10.3, 0.21, 0.34), GOLD);
        }
        for i in 0..10 {
            let x = 7. + i as f32;
            let dir = if i % 2 == 0 { 1. } else { -1. };
            self.beam(
                v(x, 6.42 - dir * 0.51, 10.26),
                v(x + 1., 6.42 + dir * 0.51, 10.26),
                0.14,
                GOLD,
            );
        }
        self.block(v(12., 6., 13.), v(10., 0.45, 0.45), RED);
        self.block(v(12., 6.26, 13.), v(10.2, 0.1, 0.5), GOLD);
        for x in [10., 14.] {
            self.block(v(x, 5.95, 13.), v(0.96, 0.67, 0.72), SLATE);
            self.lit(v(x, 5.86, 13.39), v(0.48, 0.11, 0.09));
            for s in SIDES {
                self.beam(
                    v(x + 0.25 * s, 5.7, 13.),
                    v(x + 0.63 * s, 5.08, 13.),
                    0.055,
                    INK,
                );
            }
            self.block(v(x, 5.11, 13.), v(1.6, 0.19, 0.52), GOLD);
        }
        self.block(v(7.4, 5.24, 11.64), v(1.18, 1.4, 1.16), RED);
        self.block(v(7.4, 5.35, 11.64), v(1.21, 0.68, 1.19), GLASS);
    }
    fn channel(&mut self) {
        for (x, z) in [
            (28., -10.),
            (44., -6.),
            (49., 13.),
            (31., 19.),
            (37., -4.),
            (16., -8.),
        ] {
            self.round(v(x, -0.94, z), v(0.91, 0.58, 0.91), RED);
            self.round(v(x, -0.29, z), v(0.22, 1., 0.22), SALT);
            self.lit(v(x, 0.26, z), Vec3::splat(0.26));
        }
        self.block(v(16., -1., -18.), v(60., 2.3, 3.4), SLATE);
        for i in 0..30 {
            self.block(v(-13. + i as f32 * 2., 0.29, -17.), v(1.9, 0.3, 0.5), STEEL);
        }
        for i in 0..5 {
            self.round(
                v(40., 0.55 + i as f32 * 0.99, -18.),
                v(2.2 - i as f32 * 0.16, 0.99, 2.2 - i as f32 * 0.16),
                if i % 2 == 0 { SALT } else { RED },
            );
        }
        self.round(v(40., 5.12, -18.), v(2., 0.25, 2.), INK);
        self.lit(v(40., 5.76, -18.), v(0.92, 1., 0.92));
        self.round(v(40., 6.37, -18.), v(1.72, 0.25, 1.72), RED);
        for i in 0..6 {
            let x = -2. + i as f32 * 4.5;
            let h = 5. + (i % 3) as f32 * 0.9;
            self.round(v(x, h * 0.5 - 0.8, -21.), v(4., h, 4.), STEEL);
            self.round(v(x, h - 0.8, -21.), v(4.12, 0.22, 4.12), SALT);
            self.round(v(x, h - 1.44, -21.), v(4.025, 0.35, 4.025), RED);
            self.round(v(x, h - 0.61, -21.), v(0.74, 0.31, 0.74), SLATE);
        }
    }
}
pub fn harbor() -> Model {
    let mut m = Model::default();
    m.quay();
    m.shed();
    m.gate();
    m.gantry();
    m.channel();
    m
}

pub fn cargo() -> Model {
    let mut m = Model::default();
    m.block(Vec3::ZERO, HALF * 2., v(1., 0.19, 0.012));
    for s in SIDES {
        for i in 0..12 {
            m.block(
                v(-1.42 + i as f32 * 0.26, 0., s * 0.63),
                v(0.085, 1.42, 0.046),
                RED,
            );
        }
        for x in [-1.33, 1.33] {
            m.block(v(x, 0., s * 0.65), v(0.16, 1.55, 0.042), INK);
            m.block(v(x, 0.77, 0.), v(0.16, 0.04, 1.31), INK);
        }
        m.block(v(0., s * 0.735, 0.), v(3.33, 0.09, 1.32), GOLD);
    }
    for i in 0..6 {
        m.boxes.push(piece(
            v(-0.85 + i as f32 * 0.34, 0.793, 0.),
            v(0.16, 0.034, 1.15),
            Quat::from_rotation_y(0.41),
            INK,
        ));
    }
    m
}

pub fn vessel() -> Model {
    let mut m = Model::default();
    m.block(v(4.7, -0.81, 0.), v(9.68, 1.45, 4.65), BLUE);
    m.block(v(4.7, -1.12, 0.), v(9.74, 0.36, 4.72), RED);
    m.block(v(4.7, -0.13, 0.), v(9.84, 0.22, 4.8), SALT);
    m.block(v(2., -0.025, 0.), v(4.25, 0.05, 4.24), v(0.54, 0.31, 0.15));
    for i in 0..12 {
        m.block(
            v(0.1 + i as f32 * 0.34, 0., 0.),
            v(0.022, 0.015, 4.24),
            SLATE,
        );
    }
    for i in 0..5 {
        let x = 9.7 + i as f32 * 0.28;
        let width = 4.59 - i as f32 * 0.61;
        m.block(v(x, -0.78, 0.), v(0.29, 1.44, width), BLUE);
        m.block(v(x, -0.05, 0.), v(0.29, 0.17, width + 0.05), SALT);
    }
    m.block(v(6.56, 1., 0.), v(4.88, 2.05, 3.54), SALT);
    m.block(v(6.56, 0.19, 0.), v(4.95, 0.34, 3.58), SEA);
    for s in SIDES {
        for i in 0..7 {
            m.block(
                v(4.67 + i as f32 * 0.63, 1.23, 1.79 * s),
                v(0.47, 0.72, 0.063),
                GLASS,
            );
        }
        m.block(v(4.1, 0.84, s * 0.79), v(0.065, 1.67, 0.96), SEA);
        m.block(v(4.04, 1.23, s * 0.79), v(0.065, 0.6, 0.74), GLASS);
        for i in 0..10 {
            m.block(
                v(0.25 + i as f32, 0.43, s * 2.2),
                v(0.061, 0.89, 0.061),
                SALT,
            );
        }
        for y in [0.35, 0.86] {
            m.block(
                v(4.75, y, s * 2.2),
                v(9.14, 0.052, 0.06),
                if y > 0.5 { RED } else { SALT },
            );
        }
        for x in [0.6, 3., 6.8, 9.] {
            m.round(v(x, -0.53, s * 2.42), v(0.35, 0.93, 0.35), INK);
        }
        m.lit(v(7.41, 3.65, s * 1.71), v(0.24, 0.16, 0.17));
    }
    m.block(v(6.54, 2.02, 0.), v(5.2, 0.17, 3.94), SEA);
    m.block(v(7.52, 2.73, 0.), v(2.22, 1.38, 3.24), SALT);
    m.block(v(7.52, 2.91, 0.), v(2.25, 0.74, 3.28), GLASS);
    for x in [6.46, 7.54, 8.57] {
        for s in SIDES {
            m.block(v(x, 2.91, 1.66 * s), v(0.086, 0.76, 0.077), SALT);
        }
    }
    m.block(v(7.52, 3.51, 0.), v(2.61, 0.18, 3.65), SALT);
    for (y, h, c) in [
        (2.62, 1.1, RED),
        (3.4, 0.46, SALT),
        (3.87, 0.48, RED),
        (4.17, 0.17, INK),
    ] {
        m.round(v(5.31, y, 0.), v(1.18, h, 1.18), c);
    }
    m.round(v(7.62, 4.63, 0.), v(0.093, 2.27, 0.093), SLATE);
    m.block(v(7.62, 4.75, 0.), v(0.11, 0.087, 1.53), SLATE);
    m.block(v(7.12, 5.44, 0.), v(1., 0.49, 0.057), RED);
    m
}
pub fn ramp() -> Model {
    let mut m = Model::default();
    m.block(v(0., -0.07, 0.), v(1., 0.14, 1.6), STEEL);
    for s in SIDES {
        m.block(v(0., 0.035, s * 0.74), v(1., 0.08, 0.13), GOLD);
        m.block(v(0., 0.84, s * 0.74), v(1., 0.064, 0.06), GOLD);
        for x in [-0.47, 0., 0.47] {
            m.block(v(x, 0.43, s * 0.74), v(0.018, 0.82, 0.05), INK);
        }
    }
    for i in 0..12 {
        m.block(
            v(-0.46 + i as f32 * 0.082, 0.012, 0.),
            v(0.014, 0.024, 1.33),
            SLATE,
        );
    }
    m
}
#[derive(Clone, Copy)]
pub enum Uniform {
    Pilot,
    Worker,
    Hauler,
}
pub fn person(style: Uniform) -> Model {
    let (coat, cap, vest) = match style {
        Uniform::Worker => (SEA, SALT, SALT),
        Uniform::Pilot => (BLUE, RED, RED),
        Uniform::Hauler => (RED, GOLD, GOLD),
    };
    let mut m = Model::default();
    for s in SIDES {
        let x = 0.124 * s;
        m.block(v(x, 0.31, 0.064 * s), v(0.182, 0.58, 0.207), SLATE);
        m.block(v(x, 0.086, 0.064 * s - 0.045), v(0.2, 0.17, 0.31), INK);
        m.beam(
            v(0.285 * s, 1., 0.),
            v(0.31 * s, 0.67, -0.125 * s),
            0.14,
            coat,
        );
        m.block(v(0.31 * s, 0.61, -0.125 * s), v(0.14, 0.15, 0.15), INK);
        m.block(v(x, 0.915, 0.), v(0.072, 0.49, 0.37), vest);
    }
    m.block(v(0., 0.84, 0.), v(0.46, 0.65, 0.35), coat);
    m.block(v(0., 0.74, 0.), v(0.48, 0.084, 0.38), vest);
    m.round(v(0., 1.33, 0.), v(0.352, 0.36, 0.352), v(0.74, 0.39, 0.21));
    m.block(v(0., 1.37, -0.149), v(0.32, 0.112, 0.09), INK);
    m.round(v(0., 1.56, 0.), v(0.434, 0.18, 0.434), cap);
    m.round(v(0., 1.49, -0.04), v(0.5, 0.06, 0.52), cap);
    m.block(v(0., 1.649, 0.), v(0.11, 0.053, 0.364), cap);
    m
}
