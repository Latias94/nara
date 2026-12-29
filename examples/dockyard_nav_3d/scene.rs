use crate::{
    DemoResult,
    ferry::PIER,
    flow,
    models::{self, Kit, Uniform},
    sim::{CREW, CROWD, HALF, LOCAL, Yard},
};
use nara::prelude::*;

#[derive(Clone, Copy, Default)]
pub enum View {
    #[default]
    Overview,
    Causeways,
    Boarding,
    Doorway,
}
impl View {
    pub const ALL: [Self; 4] = [
        Self::Overview,
        Self::Causeways,
        Self::Boarding,
        Self::Doorway,
    ];
    fn camera(self, ferry: Vec3) -> Transform {
        let (eye, focus) = match self {
            Self::Overview => (Vec3::new(27., 29.4, 42.7), Vec3::new(19., 0.72, 8.)),
            Self::Causeways => (Vec3::new(4., 20., 21.), Vec3::new(11.8, 0.36, 8.)),
            Self::Boarding => {
                let center = ferry + Vec3::new(2.4, 2.05, -0.4);
                (center + Vec3::new(-9.6, 9.2, 16.6), center)
            }
            Self::Doorway => (Vec3::new(31., 4.25, 10.7), Vec3::new(22.94, 1.18, 8.)),
        };
        let mut t = Transform::from_translation(eye);
        t.look_at(focus, Vec3::Y);
        t
    }
}
fn daylight(w: &mut World, target: RenderTarget) -> Entity {
    let sun = Vec3::new(-0.45, 0.95, 0.48).normalize();
    let mut t = Transform::from_translation(sun * 30.);
    t.look_at(Vec3::ZERO, Vec3::Y);
    w.spawn((
        DirectionalLight {
            color: Color::rgb(1., 0.92, 0.8),
            intensity: 3.3,
            shadows_enabled: true,
        },
        t,
    ));
    w.spawn(AmbientLight {
        color: Color::rgb(0.69, 0.84, 1.),
        intensity: 0.38,
    });
    w.insert_resource(ShadowConfig3d {
        cascade_resolution: 2048,
        shadow_distance: 62.,
        softness: 1.25,
        ..Default::default()
    });
    let mut sea = WaterPreset3d::CoastalHarbor.water();
    sea.wave_amplitude = 0.115;
    w.spawn((
        Name::new("Outer harbor"),
        Transform::from_xyz(18., -1.16, 8.),
        sea,
    ));
    w.spawn((
        Name::new("Harbor camera"),
        HdrSettings::aces(),
        Camera {
            target,
            projection: CameraProjection::Perspective {
                fov_y: 42f32.to_radians(),
                near: 0.09,
                far: None,
            },
            pipeline: CameraPipeline::Pbr3d(Pbr3dCameraConfig {
                msaa: MsaaSamples::X4,
                ..Default::default()
            }),
            ..Camera::pbr_3d()
        },
        AtmosphericSky3d {
            sun_direction: sun,
            sun_intensity: 8.4,
            horizon_haze: 0.15,
            cirrus_coverage: 0.3,
            turbidity: 0.87,
            ..AtmosphericSky3d::CLEAR
        },
        Fog3d {
            mode: FogMode3d::Linear {
                start: 45.,
                end: 141.,
            },
            color: Color::rgb(0.5, 0.68, 0.78),
            ..Default::default()
        },
        EnvironmentSettings3d {
            intensity: 0.59,
            ..Default::default()
        },
        GtaoSettings {
            enabled: true,
            radius: 0.76,
            intensity: 0.9,
            ..Default::default()
        },
        Transform::default(),
    ))
    .id()
}
const MARKS: usize = 256;
#[derive(Resource)]
pub struct Scene {
    camera: Entity,
    ship: Entity,
    ramp: Entity,
    people: Vec<Entity>,
    cargo: [Entity; 2],
    mat: Entity,
    marks: Entity,
}
impl Scene {
    pub fn build(w: &mut World, target: RenderTarget) -> DemoResult {
        let camera = daylight(w, target);
        let kit = Kit::new()?;
        models::harbor().spawn(w, &kit, "Ironquay • Pier 03")?;
        let ship = models::vessel().spawn(w, &kit, "Harbor tender")?;
        let ramp = models::ramp().spawn(w, &kit, "Sliding gangway")?;
        let boxes = models::cargo();
        let cargo = [
            boxes.spawn(w, &kit, "Lift A")?,
            boxes.spawn(w, &kit, "Lift B")?,
        ];
        let mut people = Vec::new();
        for (style, count, name) in [
            (Uniform::Worker, LOCAL + CROWD, "Longshore"),
            (Uniform::Pilot, 4, "Pilot"),
            (Uniform::Hauler, CREW, "Cargo"),
        ] {
            let figure = models::person(style);
            for _ in 0..count {
                people.push(figure.spawn(w, &kit, name)?);
            }
        }
        let mat = w
            .spawn((
                Mesh3d::from_mesh(kit.cube.clone()),
                StandardMaterial::unlit(Color::rgba(1., 0.052, 0.008, 0.66))
                    .alpha_mode(AlphaMode::Blend(BlendMode::Straight)),
                Transform::from_xyz(12., 0.035, 3.).with_scale(Vec3::new(4., 0.023, 6.)),
                Visibility::Hidden,
                NotShadowCaster,
            ))
            .id();
        let marks = w
            .spawn((
                MultiMesh3d::from_mesh(
                    kit.cube,
                    MultiMesh3dInstances::new(vec![MultiMesh3dInstance::default(); MARKS])?,
                )
                .with_cast_shadows(false)
                .with_visible_count(0),
                StandardMaterial::unlit(Color::WHITE),
                Transform::default(),
            ))
            .id();
        w.insert_resource(Self {
            camera,
            ship,
            ramp,
            people,
            cargo,
            mat,
            marks,
        });
        Ok(())
    }
}

/// Immutable render input. Verification warms and captures exactly these same poses.
pub struct Frame {
    camera: Transform,
    ship: Transform,
    ramp: Option<Transform>,
    people: Vec<Transform>,
    cargo: [Transform; 2],
    hazard: bool,
    marks: Vec<MultiMesh3dInstance>,
}
impl Frame {
    pub fn sample(y: &Yard, view: View, overlay: bool, parity: bool) -> Self {
        let w = y.world();
        let state = &y.state;
        let f = state.ferry;
        let ship = f.transform(w);
        let policy = f.policy(w);
        let ramp = (policy != OffMeshLinkPolicy::Closed).then(|| {
            let end = f.landing(w);
            Transform::from_translation(PIER.midpoint(end)).with_scale(Vec3::new(
                PIER.distance(end),
                1.,
                1.,
            ))
        });
        let actor = |e| *w.get::<Transform>(e).unwrap();
        let people = state
            .routes
            .iter()
            .map(|r| actor(r.entity))
            .chain(f.riders.map(actor))
            .chain(state.crew.iter().map(|c| c.pose))
            .collect();
        let mut frame = Self {
            camera: view.camera(ship.translation),
            ship,
            ramp,
            people,
            cargo: state.cargo.map(|c| actor(c.body)),
            hazard: state.hazard,
            marks: Vec::with_capacity(MARKS),
        };
        frame.signals(y, policy, parity);
        if overlay {
            frame.routes(y);
        }
        frame
    }
    pub fn apply(&self, w: &mut World) {
        w.resource_scope(|w, scene: Mut<Scene>| {
            *w.get_mut::<Transform>(scene.camera).unwrap() = self.camera;
            *w.get_mut::<Transform>(scene.ship).unwrap() = self.ship;
            if let Some(t) = self.ramp {
                *w.get_mut::<Transform>(scene.ramp).unwrap() = t;
            }
            for (id, show) in [(scene.ramp, self.ramp.is_some()), (scene.mat, self.hazard)] {
                *w.get_mut::<Visibility>(id).unwrap() = if show {
                    Visibility::Visible
                } else {
                    Visibility::Hidden
                };
            }
            for (&id, &t) in scene
                .people
                .iter()
                .zip(&self.people)
                .chain(scene.cargo.iter().zip(&self.cargo))
            {
                *w.get_mut::<Transform>(id).unwrap() = t;
            }
            let mut marks = w.get_mut::<MultiMesh3d>(scene.marks).unwrap();
            marks
                .instances
                .set_range(0, &self.marks)
                .expect("finite dockyard marks");
            marks.visible_count = Some(self.marks.len() as u32);
        });
    }
    fn line(&mut self, a: Vec3, b: Vec3, width: f32, c: Vec3) {
        let d = b - a;
        if d.length_squared() < 0.00001 {
            return;
        }
        self.marks.push(MultiMesh3dInstance {
            transform: Affine3A::from_scale_rotation_translation(
                Vec3::new(width, d.length(), width),
                Quat::from_rotation_arc(Vec3::Y, d.normalize()),
                a.midpoint(b),
            ),
            color: c.extend(1.),
            ..Default::default()
        });
    }
    fn outline(&mut self, center: Vec3, x: Vec3, z: Vec3, c: Vec3) {
        for s in [-1., 1.] {
            self.line(center + s * x - z, center + s * x + z, 0.114, c);
            self.line(center + s * z - x, center + s * z + x, 0.114, c);
        }
    }
    fn signals(&mut self, y: &Yard, policy: OffMeshLinkPolicy, parity: bool) {
        let amber = Vec3::new(1., 0.52, 0.012);
        let mint = Vec3::new(0.018, 1., 0.48);
        let scarlet = Vec3::new(1., 0.013, 0.018);
        let light = match policy {
            OffMeshLinkPolicy::Open => mint,
            OffMeshLinkPolicy::DrainOnly => amber,
            OffMeshLinkPolicy::Closed => scarlet,
        };
        for s in [-1., 1.] {
            let foot = PIER + Vec3::Z * s * 1.06;
            self.line(foot, foot + Vec3::Y * 1.29, 0.15, Vec3::splat(0.03));
            self.line(foot + Vec3::Y * 1.27, foot + Vec3::Y * 1.69, 0.27, light);
        }
        if y.state.ferry.departing && y.state.ferry.distance > 4 {
            // Broken wakes follow the published hull heading, just above mean sea level.
            for side in [-1., 1.] {
                for i in 0..10 {
                    let u = (i as f32 + (y.tick() % 12) as f32 / 12.) * 0.72;
                    let local = Vec3::new(8.7 - u, -1.075, side * (2.44 + u * 0.145));
                    let a = self.ship.translation + self.ship.rotation * local;
                    let b = a + self.ship.rotation * Vec3::new(-0.51, 0., side * 0.078);
                    self.line(a, b, 0.073, Vec3::new(0.58, 0.91, 0.92));
                }
            }
        }
        if parity {
            // A luminous check above the stern records a successful live replay.
            let p = self.ship.translation + Vec3::Y * 2.64 + Vec3::X * 1.9;
            self.line(p - Vec3::X * 0.48, p - Vec3::Y * 0.38, 0.14, mint);
            self.line(
                p - Vec3::Y * 0.38,
                p + Vec3::new(0.86, 0.58, 0.),
                0.14,
                mint,
            );
        }
        if self.hazard {
            self.outline(Vec3::new(12., 0.09, 3.), Vec3::X * 2., Vec3::Z * 3., amber);
            let pulse = 0.6 + 0.4 * (y.tick() as f32 * 0.33).sin();
            for x in [10., 14.] {
                for z in [0.12, 5.88] {
                    let p = Vec3::new(x, 0., z);
                    self.line(p, p + Vec3::Y * 0.64, 0.15, scarlet);
                    self.line(p + Vec3::Y * 0.64, p + Vec3::Y * 1.04, 0.28, amber * pulse);
                }
            }
            for i in 0..5 {
                let p = Vec3::new(10.2, 0.073, i as f32 + 1.38);
                self.line(p, p + Vec3::new(3.6, 0., -0.94), 0.092, amber);
            }
        }
        for c in y.state.cargo {
            if y.world().get::<NavObstacle3d>(c.footprint).unwrap().enabled {
                let t = y.world().get::<Transform>(c.footprint).unwrap();
                self.outline(
                    t.translation.with_y(0.07),
                    t.rotation * Vec3::X * (HALF.x + 0.12),
                    t.rotation * Vec3::Z * (HALF.z + 0.12),
                    amber,
                );
            }
        }
    }
    fn routes(&mut self, y: &Yard) {
        let cyan = Vec3::new(0.006, 0.94, 1.);
        let gold = Vec3::new(1., 0.65, 0.075);
        for r in &y.state.routes[..LOCAL] {
            let mut prev = y.world().get::<Transform>(r.entity).unwrap().translation;
            for &next in y.world().get::<NavAgent3d>(r.entity).unwrap().remaining() {
                self.line(prev.with_y(0.099), next.with_y(0.099), 0.108, cyan);
                prev = next;
            }
        }
        for z in [2.5, 4.5, 11.5, 14.5] {
            for i in 0..10 {
                let p = Vec3::new(1.5 + i as f32 * 2., 0.082, z);
                let Some(d) = flow::direction(y.world(), p).and_then(Vec3::try_normalize) else {
                    continue;
                };
                let wing = d.cross(Vec3::Y) * 0.214;
                for s in [-1., 1.] {
                    let a = p + d * 0.21;
                    let b = p - d * 0.16 + wing * s;
                    self.line(
                        a.with_y(0.022),
                        b.with_y(0.022),
                        0.155,
                        Vec3::new(0.1, 0.079, 0.017),
                    );
                    self.line(a, b, 0.085, gold);
                }
            }
        }
    }
}
