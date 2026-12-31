use std::{collections::HashSet, fs, path::Path};

use nara::{
    audio::AudioOutput,
    nav::{TiledNavMeshStats, TiledNavRaycastOutcome},
    physics3d::ragdoll::Ragdoll3dSet,
    prelude::*,
    render_core::RenderFrameTarget,
    render_wgpu::{OffscreenRunnerConfig, RenderFrameOutput, write_rgba8_png},
};

use crate::{
    DemoResult, STEP, characters, navigation, setup,
    stage::{BAFFLE, View},
    vehicle,
};

const EXTENT: Extent2d = Extent2d {
    width: 1280,
    height: 720,
};
const WARMUP: u64 = 36;
const DROP: u64 = 45;
const RELEASE: u64 = 88;
const UNBLOCK: u64 = 134;
const STEER: u64 = 156;
const STEERING: f32 = 0.38;
const BRAKE: u64 = 212;
const REST_WINDOW: u64 = 484;
const RESET: u64 = REST_WINDOW + 44;
const FRAMES: u64 = RESET + 8;
const SHOTS: [(u64, View, &str); 5] = [
    (41, View::Overview, "overview_arena.png"),
    (116, View::Acoustics, "acoustic_baffle.png"),
    (144, View::Characters, "ragdoll_and_ik_closeup.png"),
    (151, View::Course, "vehicle_and_nav_course.png"),
    (188, View::Vehicle, "buggy_suspension_closeup.png"),
];

pub(crate) fn run(output_dir: Option<&Path>) -> DemoResult {
    let gpu = OffscreenRunner::request_gpu(None, None)?;
    let adapter = gpu.adapter().get_info();
    println!(
        "GPU {} ({:?}) | {}×{} | fixed step {} ns",
        adapter.name,
        adapter.backend,
        EXTENT.width,
        EXTENT.height,
        STEP.as_nanos()
    );
    let mut app = App::new();
    app.add_plugins(DefaultPlugins::offscreen().with_baryx_3d())?;
    let mut builder = OffscreenRunner::builder(
        gpu,
        app,
        EXTENT,
        OffscreenRunnerConfig {
            warmup_frames: WARMUP,
            assert_zero_steady_allocations: true,
            gpu_timeout: crate::showcase_verify::submission_timeout(
                adapter.device_type,
                OffscreenRunnerConfig::default().gpu_timeout,
            ),
            readback_timeout: crate::showcase_verify::submission_timeout(
                adapter.device_type,
                OffscreenRunnerConfig::default().readback_timeout,
            ),
            ..Default::default()
        },
    )?;
    let image = builder.primary_image();
    let arena = setup(builder.app_mut(), RenderTarget::Image(image.image()), true)?;
    let world = builder.app_mut().world_mut()?;
    world
        .get_mut::<AudioPlayer>(arena.audio.emitter)
        .unwrap()
        .volume = 1.0;
    world
        .get_mut::<AudioPlayback>(arena.audio.emitter)
        .unwrap()
        .play();
    builder.app_mut().init_resource::<RagdollHandoff>()?;
    builder.app_mut().add_systems(
        FixedUpdate,
        capture_ragdoll_handoff
            .in_set(Physics3dSet::Step)
            .after(Ragdoll3dSet::PrepareBodies)
            .before(Physics3dSet::SimulateBodies),
    )?;
    let mut runner = builder.start()?;
    let mixer = runner
        .runtime()
        .world()
        .get_resource::<AudioMixer>()
        .ok_or("headless verifier has no audio mixer")?;
    let output = mixer.output();
    if output != AudioOutput::Mock {
        return Err(format!("headless verifier requires the mock mixer, got {output:?}").into());
    }
    println!("Audio output {output:?}");
    let mut captures = Vec::new();
    let mut allocated = (0, 0);
    let mut steps = 0;
    let mut pose = PoseProof::default();
    let mut ragdoll = None;
    let mut vehicle = None;
    let mut nav = None;
    let mut audio = AudioProof::default();

    for frame in 1..=FRAMES {
        let shot = SHOTS.iter().find(|(at, _, _)| *at == frame);
        let view = shot.map(|&(_, view, _)| view).or(match frame {
            7 => Some(View::Characters),
            14 => Some(View::Course),
            21 => Some(View::Acoustics),
            28 => Some(View::Vehicle),
            35 => Some(View::Overview),
            _ => None,
        });
        if view.is_some() || [DROP, RELEASE, UNBLOCK, STEER, BRAKE, RESET].contains(&frame) {
            let scope = runner.runtime_mut().with_driver_scope(|scope| {
                scope.with_world_mut(|world| {
                    if let Some(view) = view {
                        *world.get_mut::<Transform>(arena.camera).unwrap() = view.transform();
                    }
                    match frame {
                        DROP => {
                            arena.court.toggle_barrier(world);
                            arena.audio.toggle_listener(world);
                            set_drive(world, arena.buggy, 0.79, 0.0, 0.0);
                        }
                        RELEASE => arena.dummy.release(world),
                        UNBLOCK => arena.audio.toggle_listener(world),
                        STEER => set_drive(world, arena.buggy, 0.69, STEERING, 0.0),
                        BRAKE => set_drive(world, arena.buggy, 0.0, 0.0, 0.83),
                        RESET => arena.dummy.reset(world),
                        _ => {}
                    }
                })
            })?;
            if let Some(fault) = scope.post_operation_fault {
                return Err(nara::app::RuntimeScopeError::Faulted { fault }.into());
            }
        }
        let output = runner.step(STEP)?;
        let world = runner.runtime().world();
        if world.resource::<FixedTime>().tick() != frame {
            return Err(format!("frame {frame} did not advance exactly one fixed tick").into());
        }
        if frame > WARMUP {
            steps += 1;
            allocated.0 += output.report.work.created_buffer_calls;
            allocated.1 += output.report.work.created_texture_calls;
        }
        pose.sample(world, arena.pose, frame)?;
        if frame == 1 {
            nav = Some(NavProof::new(world)?);
        }
        if frame == DROP - 1 {
            vehicle = Some(VehicleProof::new(world, arena.buggy));
        }
        if frame == RELEASE - 1 {
            ragdoll = Some(RagdollProof::new(world, arena.dummy)?);
        }
        if let Some(proof) = &mut nav {
            proof.sample(world, arena.court, frame)?;
        }
        if let Some(proof) = &mut vehicle {
            proof.sample(world, arena.buggy, frame);
        }
        if let Some(proof) = &mut ragdoll {
            proof.sample(world, arena.dummy, frame)?;
        }
        if frame >= DROP - 1 {
            audio.sample(world, arena.audio, frame)?;
        }
        if let Some(&(_, _, name)) = shot {
            captures.push(Capture::read(&mut runner, &output, image, name)?);
        }
    }
    let world = runner.runtime().world();
    let mut checks = Checks::default();
    pose.verify(&mut checks);
    ragdoll
        .ok_or("missing ragdoll samples")?
        .verify(world, arena.dummy, &mut checks)?;
    vehicle
        .ok_or("missing vehicle samples")?
        .verify(&mut checks);
    nav.ok_or("missing navigation samples")?
        .verify(world, arena.court, &mut checks);
    audio.verify(&mut checks);
    checks.require(
        allocated == (0, 0) && steps == FRAMES - WARMUP,
        "steady GPU allocations",
    );
    println!(
        "GPU steady frames {steps} | buffer allocations {} | texture allocations {}",
        allocated.0, allocated.1
    );
    let timings = runner.timing_summary();
    runner.finish()?;
    println!("{timings}");
    verify_views(&captures, &mut checks);
    if let Some(dir) = output_dir {
        fs::create_dir_all(dir)?;
        for capture in captures {
            let path = dir.join(capture.name);
            write_rgba8_png(&path, EXTENT.width, EXTENT.height, &capture.pixels)?;
            println!("Saved {}", path.display());
        }
    }
    checks.finish()?;
    println!("All six subsystem checks passed.");
    Ok(())
}

fn set_drive(world: &mut World, buggy: vehicle::Buggy, throttle: f32, steering: f32, brake: f32) {
    *world.get_mut::<VehicleInput3d>(buggy.chassis).unwrap() = VehicleInput3d {
        throttle,
        steering,
        brake,
        handbrake: 0.0,
    };
}

fn position(world: &World, entity: Entity) -> Vec3 {
    world.get::<GlobalTransform>(entity).unwrap().translation()
}

#[derive(Default)]
struct Checks(Vec<&'static str>);

impl Checks {
    fn require(&mut self, passed: bool, check: &'static str) {
        if !passed {
            self.0.push(check);
        }
    }

    fn finish(self) -> DemoResult {
        if self.0.is_empty() {
            Ok(())
        } else {
            Err(format!("verification failed: {}", self.0.join(", ")).into())
        }
    }
}

#[derive(Default)]
struct PoseProof {
    first_lift: Option<f32>,
    lift_travel: f32,
    ankle_error: f32,
    first_target: Option<Vec3>,
    target_travel: f32,
    ik_error: f32,
    length_error: f32,
    shoulder_error: f32,
    elbow_pole_bend: Option<f32>,
    spring_clearance: Option<f32>,
    cloth_clearance: Option<f32>,
    palette: Vec<Mat4>,
    deformed: Vec<Vec3>,
    free_clearance: Option<f32>,
    contact_deflection: f32,
    wind_deflection: f32,
    free_deflection: f32,
    free_wind_deflection: f32,
    scarf_reach: f32,
}

impl PoseProof {
    fn sample(&mut self, world: &World, rig: characters::PoseLab, frame: u64) -> DemoResult {
        use nara::animation::SpatialQuery;
        let physics = world.resource::<PhysicsWorld3d>();
        let all = physics.afterpose_query()?.ok_or("no Baryx scene")?;
        let ground = physics
            .afterpose_query_with_filter(PhysicsQueryFilter3d {
                exclude: Some(rig.body),
                ..Default::default()
            })?
            .ok_or("no filtered Baryx scene")?;
        let mut heights = [0.; 2];
        for (height, ankle) in heights.iter_mut().zip(rig.ankles) {
            let target = world.get::<TwoBoneIk3d>(ankle).unwrap().target;
            let origin = target.with_y(2.1);
            let body = all
                .cast_ray(origin, Vec3::NEG_Y, 2.1)
                .ok_or("missing hip collider")?;
            let step = ground
                .cast_ray(origin, Vec3::NEG_Y, 2.1)
                .ok_or("missing step")?;
            *height = step.point.y;
            let expected = step.point + Vec3::Y * characters::SOLE;
            assert!(body.point.y > 1.9 && target.distance(expected) < 0.0001);
            let error = position(world, ankle).distance(expected);
            assert!(error.is_finite());
            self.ankle_error = self.ankle_error.max(error);
        }
        assert!((heights[0] - 0.5).abs() < 0.001 && heights[1] - heights[0] > 0.2);
        self.lift_travel = self
            .lift_travel
            .max((heights[1] - *self.first_lift.get_or_insert(heights[1])).abs());
        let joints = rig.arm.map(|joint| position(world, joint));
        if !joints.iter().all(|joint| joint.is_finite()) {
            return Err(format!("frame {frame}: non-finite FABRIK joint position").into());
        }
        let target = position(world, rig.beacon);
        let tip_error = joints[3].distance(target);
        if !tip_error.is_finite() {
            return Err(format!("frame {frame}: non-finite FABRIK tip error").into());
        }
        self.ik_error = self.ik_error.max(tip_error);
        for (edge, length) in joints.windows(2).zip(characters::ARM_LENGTHS) {
            let length_error = (edge[0].distance(edge[1]) - length).abs();
            if !length_error.is_finite() {
                return Err(format!("frame {frame}: non-finite FABRIK link error").into());
            }
            self.length_error = self.length_error.max(length_error);
        }
        let [shoulder, elbow, _, tip] = joints;
        let bend_axis = (tip - shoulder).normalize_or_zero();
        let pole = characters::arm_pole() - shoulder;
        let pole_direction = (pole - bend_axis * pole.dot(bend_axis)).normalize_or_zero();
        let elbow_pole_bend = (elbow - shoulder).dot(pole_direction);
        let shoulder_error = shoulder.distance(characters::shoulder_mount());
        let target_travel = target.distance(*self.first_target.get_or_insert(target));
        if !shoulder_error.is_finite() || !elbow_pole_bend.is_finite() || !target_travel.is_finite()
        {
            return Err(format!("frame {frame}: non-finite FABRIK anchor or bend metric").into());
        }
        self.target_travel = self.target_travel.max(target_travel);
        self.shoulder_error = self.shoulder_error.max(shoulder_error);
        self.elbow_pole_bend = Some(
            self.elbow_pole_bend
                .map_or(elbow_pole_bend, |old| old.min(elbow_pole_bend)),
        );
        let torso = position(world, rig.torso);
        let inflated_radius = characters::SCARF_RADIUS + characters::TORSO_RADIUS;
        for &joint in &rig.scarf[1..] {
            let reach = position(world, joint).distance(torso);
            if !reach.is_finite() {
                return Err(format!("frame {frame}: non-finite spring joint reach").into());
            }
            self.scarf_reach = self.scarf_reach.max(reach);
            let distance = reach - inflated_radius;
            self.spring_clearance = Some(
                self.spring_clearance
                    .map_or(distance, |old| old.min(distance)),
            );
        }
        let slot = &world.get::<Mesh3d>(rig.ribbon).unwrap().0;
        let mesh = nara::asset::AssetResolver::resolve(world, Some(slot))
            .value
            .ok_or("scarf mesh is not resident")?;
        let skin = world.get::<MeshSkin3d>(rig.ribbon).unwrap();
        skin.write_palette(world, Mat4::IDENTITY, &mut self.palette);
        self.deformed.clear();
        for (point, vertex) in mesh
            .positions()
            .iter()
            .zip(mesh.attributes().skin.as_ref().unwrap())
        {
            let deformed = vertex.joints.into_iter().zip(vertex.weights).fold(
                Vec3::ZERO,
                |sum, (joint, weight)| {
                    sum + self.palette[usize::from(joint)].transform_point3(*point) * weight
                },
            );
            let offset = deformed - torso;
            let reach = offset.length();
            if !reach.is_finite() {
                return Err(format!("frame {frame}: non-finite skinned scarf reach").into());
            }
            self.scarf_reach = self.scarf_reach.max(reach);
            self.deformed.push(offset);
        }
        for triangle in mesh.draw_triangles() {
            let [a, b, c] = triangle.map(|i| self.deformed[i as usize]);
            let projection_axis = (a + b + c).normalize_or_zero();
            let clearance_bound = a
                .dot(projection_axis)
                .min(b.dot(projection_axis))
                .min(c.dot(projection_axis))
                - characters::TORSO_RADIUS;
            self.cloth_clearance = Some(
                self.cloth_clearance
                    .map_or(clearance_bound, |old| old.min(clearance_bound)),
            );
        }
        let [free_first, free_tip, still_tip, free_still_tip] =
            rig.controls.ok_or("missing scarf controls")?;
        let free = position(world, free_first).distance(torso) - inflated_radius;
        let free_tip = position(world, free_tip);
        let tip = position(world, rig.scarf[rig.scarf.len() - 1]);
        let contact_deflection = tip.distance(free_tip);
        let wind_deflection = tip.distance(position(world, still_tip));
        let free_deflection = free_tip.distance(characters::scarf_bind_tip());
        let free_wind_deflection = free_tip.distance(position(world, free_still_tip));
        if ![
            free,
            contact_deflection,
            wind_deflection,
            free_deflection,
            free_wind_deflection,
        ]
        .into_iter()
        .all(f32::is_finite)
        {
            return Err(format!("frame {frame}: non-finite scarf control metric").into());
        }
        self.free_clearance = Some(self.free_clearance.map_or(free, |old| old.min(free)));
        self.contact_deflection = self.contact_deflection.max(contact_deflection);
        self.wind_deflection = self.wind_deflection.max(wind_deflection);
        self.free_deflection = self.free_deflection.max(free_deflection);
        self.free_wind_deflection = self.free_wind_deflection.max(free_wind_deflection);
        Ok(())
    }

    fn verify(&self, checks: &mut Checks) {
        println!(
            "Foot IK | lift excursion {:.5} m | max ankle error {:.6} m",
            self.lift_travel, self.ankle_error
        );
        checks.require(
            self.lift_travel > 0.075 && self.ankle_error < 0.001,
            "both ankles follow the stepped terrain within 1 mm",
        );
        let clearance = self.spring_clearance.unwrap_or(f32::NAN);
        let cloth = self.cloth_clearance.unwrap_or(f32::NAN);
        let free = self.free_clearance.unwrap_or(f32::NAN);
        let elbow = self.elbow_pole_bend.unwrap_or(f32::NAN);
        let reach_limit = characters::scarf_max_reach();
        println!(
            "FABRIK | target excursion {:.6} m | max tip/link/mount error {:.8}/{:.8}/{:.8} m | min elbow bend toward pole {elbow:+.6} m",
            self.target_travel, self.ik_error, self.length_error, self.shoulder_error
        );
        println!(
            "Spring | max wind/collider deflection {:.6}/{:.6} m | free tip from bind/no wind {:.6}/{:.6} m | max reach {:.6}/{reach_limit:.6} m | min padded joint clearance {clearance:+.8} m | skinned surface clearance ≥ {cloth:+.6} m | no-collider joint clearance {free:+.6} m",
            self.wind_deflection,
            self.contact_deflection,
            self.free_deflection,
            self.free_wind_deflection,
            self.scarf_reach
        );
        checks.require(
            self.shoulder_error < 0.000_1 && elbow > 0.05,
            "FABRIK shoulder stays mounted and elbow bends toward its pole",
        );
        checks.require(
            self.target_travel > 0.66 && self.ik_error < 0.001 && self.length_error < 0.000_1,
            "FABRIK follows orbit within 1 mm",
        );
        checks.require(
            clearance >= -0.000_1
                && cloth >= 0.0
                && free < -0.015
                && self.contact_deflection > 0.06
                && self.wind_deflection > 0.16
                && self.free_deflection > 0.16
                && self.free_wind_deflection > 0.16
                && self.scarf_reach <= reach_limit,
            "spring wind, collider deflection, and clearance",
        );
    }
}

#[derive(Default, Resource)]
struct RagdollHandoff(Option<[Velocity3d; characters::BONE_COUNT]>);

fn capture_ragdoll_handoff(world: &mut World) {
    if world.resource::<FixedTime>().tick() == RELEASE {
        let dummy = world.resource::<crate::Arena>().dummy;
        let velocities = dummy
            .proxy_bodies(world)
            .and_then(|bodies| ragdoll_velocities(world, bodies));
        world.resource_mut::<RagdollHandoff>().0 = velocities;
    }
}

fn ragdoll_velocities(
    world: &World,
    bodies: [Entity; characters::BONE_COUNT],
) -> Option<[Velocity3d; characters::BONE_COUNT]> {
    let mut velocities = [Velocity3d::default(); characters::BONE_COUNT];
    for (velocity, body) in velocities.iter_mut().zip(bodies) {
        *velocity = *world.get::<Velocity3d>(body)?;
    }
    Some(velocities)
}

struct RagdollProof {
    bodies: [Entity; characters::BONE_COUNT],
    start: [Vec3; characters::BONE_COUNT],
    before: [Velocity3d; characters::BONE_COUNT],
    min_linear_in: f32,
    min_angular_in: f32,
    handoff_linear_error: f32,
    handoff_angular_error: f32,
    hip_drop: f32,
    head_drop: f32,
    wrist_drop: f32,
    contacts: u16,
    distinct_bodies: usize,
    joints: usize,
    was_dynamic: bool,
    was_kinematic: bool,
    rest_start: Option<[(Vec3, Quat); characters::BONE_COUNT]>,
    rest_drift: f32,
    rest_rotation: f32,
    rest_speed: f32,
    rest_spin: f32,
    reset_speed: f32,
    reset_spin: f32,
    reset_pose_error: f32,
    reset_rotation_error: f32,
    reset_consumed: bool,
}

impl RagdollProof {
    fn new(world: &World, rig: characters::Dummy) -> DemoResult<Self> {
        let bodies = rig
            .proxy_bodies(world)
            .ok_or("missing pre-release ragdoll proxy")?;
        Ok(Self {
            bodies,
            start: rig.bones.map(|bone| position(world, bone)),
            before: ragdoll_velocities(world, bodies)
                .ok_or("missing pre-release proxy velocity")?,
            min_linear_in: f32::INFINITY,
            min_angular_in: f32::INFINITY,
            handoff_linear_error: 0.0,
            handoff_angular_error: 0.0,
            hip_drop: 0.0,
            head_drop: 0.0,
            wrist_drop: 0.0,
            contacts: 0,
            distinct_bodies: 0,
            joints: 0,
            was_dynamic: false,
            was_kinematic: bodies.iter().all(|&body| {
                world.get::<RigidBody3d>(body) == Some(&RigidBody3d::KinematicPosition)
            }),
            rest_start: None,
            rest_drift: 0.0,
            rest_rotation: 0.0,
            rest_speed: 0.0,
            rest_spin: 0.0,
            reset_speed: 0.0,
            reset_spin: 0.0,
            reset_pose_error: f32::INFINITY,
            reset_rotation_error: f32::INFINITY,
            reset_consumed: false,
        })
    }

    fn sample(&mut self, world: &World, rig: characters::Dummy, frame: u64) -> DemoResult {
        let physics = world.resource::<PhysicsWorld3d>();
        let joints = rig.bones.map(|bone| position(world, bone));
        if frame == RELEASE {
            if rig
                .proxy_bodies(world)
                .ok_or("missing released ragdoll proxy")?
                != self.bodies
            {
                return Err("ragdoll release replaced a proxy".into());
            }
            let after = world
                .resource::<RagdollHandoff>()
                .0
                .ok_or("missing prepared ragdoll handoff velocities")?;
            for (index, (before, after)) in self.before.into_iter().zip(after).enumerate() {
                let linear_speed = before.linear.length();
                let angular_speed = before.angular.length();
                let linear_error = before.linear.distance(after.linear);
                let angular_error = before.angular.distance(after.angular);
                if ![linear_speed, angular_speed, linear_error, angular_error]
                    .into_iter()
                    .all(f32::is_finite)
                {
                    return Err(format!("non-finite ragdoll handoff on bone {index}").into());
                }
                self.min_linear_in = self.min_linear_in.min(linear_speed);
                self.min_angular_in = self.min_angular_in.min(angular_speed);
                self.handoff_linear_error = self.handoff_linear_error.max(linear_error);
                self.handoff_angular_error = self.handoff_angular_error.max(angular_error);
            }
            self.distinct_bodies = self
                .bodies
                .into_iter()
                .filter(|&body| physics.body_pose(body).is_some())
                .collect::<HashSet<_>>()
                .len();
            self.joints = self
                .bodies
                .into_iter()
                .filter(|&body| physics.contains_joint(body))
                .collect::<HashSet<_>>()
                .len();
            self.was_dynamic = self
                .bodies
                .iter()
                .all(|&body| world.get::<RigidBody3d>(body) == Some(&RigidBody3d::Dynamic));
        }
        if (RELEASE..RESET).contains(&frame) {
            self.hip_drop = self.hip_drop.max(self.start[0].y - joints[0].y);
            self.head_drop = self.head_drop.max(self.start[2].y - joints[2].y);
            for wrist in [5, 11] {
                self.wrist_drop = self.wrist_drop.max(self.start[wrist].y - joints[wrist].y);
            }
            for (i, &body) in self.bodies.iter().enumerate() {
                if physics.contacts_with(body).iter().any(|contact| {
                    !contact.is_sensor
                        && rig
                            .supports
                            .iter()
                            .any(|support| *support == contact.a || *support == contact.b)
                }) {
                    self.contacts |= 1 << i;
                }
            }
        }
        if (REST_WINDOW..RESET).contains(&frame) {
            let mut pose = [(Vec3::ZERO, Quat::IDENTITY); characters::BONE_COUNT];
            for ((sample, point), body) in pose.iter_mut().zip(joints).zip(self.bodies) {
                let proxy = physics
                    .body_pose(body)
                    .ok_or("missing resting ragdoll proxy pose")?;
                *sample = (point, proxy.rotation);
            }
            let velocities =
                ragdoll_velocities(world, self.bodies).ok_or("missing resting proxy velocity")?;
            let start = self.rest_start.get_or_insert(pose);
            for (((point, rotation), &(first, initial_rotation)), velocity) in
                pose.into_iter().zip(start.iter()).zip(velocities)
            {
                self.rest_drift = self.rest_drift.max(point.distance(first));
                self.rest_rotation = self
                    .rest_rotation
                    .max(rotation.angle_between(initial_rotation));
                self.rest_speed = self.rest_speed.max(velocity.linear.length());
                self.rest_spin = self.rest_spin.max(velocity.angular.length());
            }
        }
        if frame == RESET {
            self.reset_consumed = world.get::<Teleport3d>(rig.root).is_none();
            self.reset_pose_error = 0.0;
            self.reset_rotation_error = 0.0;
            for ((bone, body), bind) in rig.bones.into_iter().zip(self.bodies).zip(rig.bind_pose) {
                let proxy = physics
                    .body_pose(body)
                    .ok_or("missing previous ragdoll proxy pose on reset")?;
                let (_, rotation, point) = world
                    .get::<GlobalTransform>(bone)
                    .and_then(GlobalTransform::to_scale_rotation_translation)
                    .ok_or("invalid visual ragdoll transform on reset")?;
                let velocity = world
                    .get::<Velocity3d>(body)
                    .ok_or("missing previous proxy velocity on reset")?;
                let position_error = proxy.translation.distance(bind.translation);
                let visual_error = point.distance(bind.translation);
                let rotation_error = proxy.rotation.angle_between(bind.rotation);
                let visual_rotation_error = rotation.angle_between(bind.rotation);
                let speed = velocity.linear.length();
                let spin = velocity.angular.length();
                if ![
                    position_error,
                    visual_error,
                    rotation_error,
                    visual_rotation_error,
                    speed,
                    spin,
                ]
                .into_iter()
                .all(f32::is_finite)
                {
                    return Err(format!("non-finite ragdoll reset on bone {bone:?}").into());
                }
                self.reset_pose_error = self.reset_pose_error.max(position_error).max(visual_error);
                self.reset_rotation_error = self
                    .reset_rotation_error
                    .max(rotation_error)
                    .max(visual_rotation_error);
                self.reset_speed = self.reset_speed.max(speed);
                self.reset_spin = self.reset_spin.max(spin);
            }
        }
        Ok(())
    }

    fn verify(&self, world: &World, rig: characters::Dummy, checks: &mut Checks) -> DemoResult {
        let reset_bodies = rig
            .proxy_bodies(world)
            .ok_or("missing reset ragdoll proxy")?;
        let reused = reset_bodies == self.bodies
            && reset_bodies.into_iter().all(|body| {
                world.get::<RigidBody3d>(body) == Some(&RigidBody3d::KinematicPosition)
            });
        println!(
            "Ragdoll | {} distinct bodies, {} distinct joints | minimum inherited speed {:.6} m/s, spin {:.6} rad/s | max handoff error {:.8} m/s, {:.8} rad/s",
            self.distinct_bodies,
            self.joints,
            self.min_linear_in,
            self.min_angular_in,
            self.handoff_linear_error,
            self.handoff_angular_error
        );
        println!(
            "Ragdoll | hip/head/wrist drop {:.6}/{:.6}/{:.6} m | {} bodies made plinth contact | {}-frame rest drift {:.6} m / {:.5}°, speed {:.6} m/s, spin {:.6} rad/s",
            self.hip_drop,
            self.head_drop,
            self.wrist_drop,
            self.contacts.count_ones(),
            RESET - REST_WINDOW,
            self.rest_drift,
            self.rest_rotation.to_degrees(),
            self.rest_speed,
            self.rest_spin
        );
        println!(
            "Ragdoll reset | all-bone max bind error {:.7} m / {:.7} rad | max speed {:.7} m/s | max spin {:.7} rad/s",
            self.reset_pose_error, self.reset_rotation_error, self.reset_speed, self.reset_spin
        );
        checks.require(
            self.was_kinematic
                && self.was_dynamic
                && self.distinct_bodies == 15
                && self.joints == 14,
            "all ragdoll bodies and joints switch to physical",
        );
        checks.require(
            self.min_linear_in > 0.24
                && self.min_angular_in > 0.04
                && self.handoff_linear_error < 0.000_1
                && self.handoff_angular_error < 0.000_1,
            "all ragdoll bones inherit linear and angular pose velocity",
        );
        checks.require(
            self.hip_drop > 0.70
                && self.head_drop > 1.0
                && self.wrist_drop > 0.57
                && self.contacts.count_ones() >= 5,
            "ragdoll collapses into solid plinth contact",
        );
        checks.require(
            self.rest_start.is_some()
                && self.rest_drift < 0.035
                && self.rest_rotation < 0.10
                && self.rest_speed < 0.09
                && self.rest_spin < 0.50,
            "ragdoll rest stability",
        );
        checks.require(
            reused
                && self.reset_consumed
                && self.reset_pose_error < 0.001
                && self.reset_rotation_error < 0.001
                && self.reset_speed < 0.001
                && self.reset_spin < 0.001,
            "ragdoll teleport restores every bind pose, clears motion and reuses proxies",
        );
        Ok(())
    }
}

struct VehicleProof {
    start: Transform,
    steer_heading: Vec3,
    forward: f32,
    yaw: f32,
    pitch: f32,
    compression: f32,
    min_compression: f32,
    ackermann_gap: f32,
    steering_angles: [f32; 2],
    wrong_steering: bool,
    ground_mask: u8,
    four_on_road: u32,
    on_a_ramp: u32,
    three_on_ramp: u32,
    four_on_ramp: u32,
}

impl VehicleProof {
    fn new(world: &World, buggy: vehicle::Buggy) -> Self {
        Self {
            start: *world.get::<Transform>(buggy.chassis).unwrap(),
            steer_heading: Vec3::ZERO,
            forward: 0.0,
            yaw: 0.0,
            pitch: 0.0,
            compression: 0.0,
            min_compression: f32::INFINITY,
            ackermann_gap: 0.0,
            steering_angles: [0.0; 2],
            wrong_steering: false,
            ground_mask: 0,
            four_on_road: 0,
            on_a_ramp: 0,
            three_on_ramp: 0,
            four_on_ramp: 0,
        }
    }

    fn sample(&mut self, world: &World, buggy: vehicle::Buggy, frame: u64) {
        if !(DROP..=BRAKE + 22).contains(&frame) {
            return;
        }
        let pose = *world.get::<Transform>(buggy.chassis).unwrap();
        let initial = self.start.orientation() * Vec3::NEG_Z;
        let heading = pose.orientation() * Vec3::NEG_Z;
        self.forward = self
            .forward
            .max((pose.translation - self.start.translation).dot(initial));
        if frame == STEER - 1 {
            self.steer_heading = heading;
        }
        self.pitch = self.pitch.max(heading.y.abs().asin());
        let wheels = buggy
            .wheels
            .map(|e| *world.get::<VehicleWheelState3d>(e).unwrap());
        let [left, right, _, _] = wheels;
        if (STEER..BRAKE).contains(&frame) {
            let start = self.steer_heading;
            self.yaw = start
                .cross(heading)
                .y
                .atan2(start.x * heading.x + start.z * heading.z);
            if left.contact.is_some() && right.contact.is_some() {
                let sign = STEERING.signum();
                let [inner, outer] = if STEERING > 0.0 {
                    [left.steering_angle, right.steering_angle]
                } else {
                    [right.steering_angle, left.steering_angle]
                };
                let signed_gap = (inner - outer) * sign;
                self.wrong_steering |= !(inner.is_finite()
                    && outer.is_finite()
                    && signed_gap > 0.0
                    && outer * sign > 0.0);
                if signed_gap > self.ackermann_gap {
                    self.ackermann_gap = signed_gap;
                    self.steering_angles = [inner, outer];
                }
            }
        }
        let mut on_road = 0;
        let mut on_ramp = 0;
        for (i, wheel) in wheels.iter().enumerate() {
            if let Some(contact) = wheel
                .contact
                .filter(|hit| wheel.active && hit.entity == buggy.road && wheel.normal_load > 0.0)
            {
                on_road += 1;
                self.ground_mask |= 1 << i;
                let compressed = vehicle::REST_LENGTH - wheel.suspension_length;
                self.compression = self.compression.max(compressed);
                self.min_compression = self.min_compression.min(compressed);
                on_ramp += u32::from(contact.normal.x.abs() > 0.09);
            }
        }
        self.four_on_road += u32::from(on_road == 4);
        self.on_a_ramp += u32::from(on_ramp > 0);
        self.three_on_ramp += u32::from(on_ramp >= 3);
        self.four_on_ramp += u32::from(on_ramp == 4);
    }

    fn verify(&self, checks: &mut Checks) {
        println!(
            "Vehicle | forward {:.6} m | signed yaw {:+.5}° | pitch {:.5}° | compression [{:.6}, {:.6}] m | signed inner/outer steer {:+.5}/{:+.5}° | {} wheels loaded, {} frames with 4 on course | ramp frames ≥1/≥3/4 wheels {}/{}/{}",
            self.forward,
            self.yaw.to_degrees(),
            self.pitch.to_degrees(),
            self.min_compression,
            self.compression,
            self.steering_angles[0].to_degrees(),
            self.steering_angles[1].to_degrees(),
            self.ground_mask.count_ones(),
            self.four_on_road,
            self.on_a_ramp,
            self.three_on_ramp,
            self.four_on_ramp
        );
        checks.require(
            self.forward > 7.0
                && self.yaw * STEERING.signum() > 0.14
                && !self.wrong_steering
                && self.ackermann_gap > 0.009,
            "buggy drives and turns with signed Ackermann steering",
        );
        checks.require(
            self.pitch > 0.065
                && self.compression > 0.043
                && self.compression - self.min_compression > 0.025
                && self.ground_mask == 0b1111
                && self.four_on_road > 50
                && self.on_a_ramp > 24
                && self.three_on_ramp > 0,
            "four damped wheels bear load over the ramp",
        );
    }
}

struct NavProof {
    direct: NavPath3d,
    revisions: Vec<(NavTileCoord, u64)>,
    pre_drop_position: Vec3,
    pre_drop_path: Vec<Vec3>,
    pre_drop_lane_error: f32,
    last: Vec3,
    length: f32,
    max_detour: f32,
    barrier_drop: f32,
    min_clearance: f32,
    landed: Option<u64>,
    arrived: Option<u64>,
    replanned: Option<NavDetour>,
}

struct NavDetour {
    frame: u64,
    waypoints: usize,
    waypoint_deviation: f32,
    bypass_clearance: f32,
}

impl NavProof {
    fn new(world: &World) -> DemoResult<Self> {
        let grid = world.resource::<TiledNavMesh3d>();
        let direct = grid
            .find_path(navigation::START, navigation::GOAL, 0.04)
            .ok_or("courtyard initially has no route")?;
        if direct.points().len() != 2
            || grid.raycast(navigation::START, navigation::GOAL) != TiledNavRaycastOutcome::Clear
        {
            return Err("courtyard must begin with a clear multi-tile straight route".into());
        }
        Ok(Self {
            direct,
            revisions: grid
                .tiles()
                .map(|(coord, tile)| (coord, tile.generation()))
                .collect(),
            pre_drop_position: navigation::START,
            pre_drop_path: Vec::new(),
            pre_drop_lane_error: 0.0,
            last: navigation::START,
            length: 0.0,
            max_detour: 0.0,
            barrier_drop: 0.0,
            min_clearance: f32::INFINITY,
            landed: None,
            arrived: None,
            replanned: None,
        })
    }

    fn sample(&mut self, world: &World, court: navigation::Court, frame: u64) -> DemoResult {
        let point = position(world, court.agent);
        let barrier = position(world, court.barrier);
        let agent = world.get::<NavAgent3d>(court.agent).unwrap();
        let path = agent.remaining();
        if !point.is_finite() || !barrier.is_finite() || !path.iter().all(|point| point.is_finite())
        {
            return Err(
                format!("frame {frame}: non-finite navigation position or waypoint").into(),
            );
        }
        let reaches_goal = path
            .last()
            .is_some_and(|goal| goal.distance(navigation::GOAL) < 0.04);
        if frame < DROP {
            let lane_error = std::iter::once(&point)
                .chain(path)
                .fold(0.0_f32, |max, point| {
                    max.max((point.z - navigation::START.z).abs())
                });
            self.pre_drop_lane_error = self.pre_drop_lane_error.max(lane_error);
            if lane_error > 0.04
                || !reaches_goal
                || agent.is_partial()
                || agent.tile_corridor() != self.direct.tile_corridor()
            {
                return Err(format!(
                    "frame {frame}: rover is not following its pre-drop straight corridor"
                )
                .into());
            }
            if frame == DROP - 1 {
                self.pre_drop_position = point;
                self.pre_drop_path = path.to_vec();
            }
        }
        self.length += self.last.distance(point);
        self.last = point;
        self.barrier_drop = self.barrier_drop.max(navigation::BARRIER_UP.y - barrier.y);
        self.max_detour = self.max_detour.max((point.z - navigation::START.z).abs());
        if world.get::<NavObstacle3d>(court.barrier).unwrap().enabled {
            let landed = *self.landed.get_or_insert(frame);
            let border = (point - barrier).abs() - navigation::BARRIER_HALF;
            let border = Vec2::new(border.x, border.z);
            let distance = border.max(Vec2::ZERO).length() + border.max_element().min(0.0);
            self.min_clearance = self.min_clearance.min(distance);
            let grid = world.resource::<TiledNavMesh3d>();
            if self.replanned.is_none()
                && frame > landed
                && path.len() > self.pre_drop_path.len()
                && !agent.is_partial()
                && reaches_goal
                && !agent.tile_corridor().is_empty()
                && agent.tile_corridor().iter().all(|revision| {
                    grid.tile_generation(revision.coord) == Some(revision.generation)
                })
            {
                let waypoint_deviation = path.iter().fold(0.0_f32, |max, waypoint| {
                    max.max((waypoint.z - self.pre_drop_position.z).abs())
                });
                let bypass_clearance = std::iter::once(point)
                    .chain(path.iter().copied())
                    .zip(path.iter().copied())
                    .find(|(from, to)| from.x < barrier.x && barrier.x <= to.x)
                    .map(|(from, to)| {
                        let crossing = from.lerp(to, (barrier.x - from.x) / (to.x - from.x));
                        (crossing.z - barrier.z).abs() - navigation::BARRIER_HALF.z
                    });
                if let Some(bypass_clearance) = bypass_clearance
                    && waypoint_deviation > 1.1
                    && bypass_clearance > 0.28
                {
                    self.replanned = Some(NavDetour {
                        frame,
                        waypoints: path.len(),
                        waypoint_deviation,
                        bypass_clearance,
                    });
                }
            }
        }
        if agent.is_finished() && !agent.is_partial() && point.distance(navigation::GOAL) < 0.04 {
            self.arrived.get_or_insert(frame);
        }
        Ok(())
    }

    fn verify(&self, world: &World, court: navigation::Court, checks: &mut Checks) {
        let grid = world.resource::<TiledNavMesh3d>();
        let stats = world.resource::<TiledNavMeshStats>();
        let changed = self
            .revisions
            .iter()
            .filter(|(c, generation)| grid.tile_generation(*c) != Some(*generation))
            .count();
        let blocked = matches!(
            grid.raycast(navigation::START, navigation::GOAL),
            TiledNavRaycastOutcome::Hit(_)
        );
        let error = position(world, court.agent).distance(navigation::GOAL);
        let initial_walk = self.pre_drop_position.x - navigation::START.x;
        println!(
            "Nav | {} tiles, {changed} revised, {} swaps, {} failed | barrier fell {:.6} m (landed {:?}) | pre-drop walk {initial_walk:.6} m, lane error {:.6} m, {} remaining waypoints",
            grid.tile_count(),
            stats.completed_swaps,
            stats.failed_bakes,
            self.barrier_drop,
            self.landed,
            self.pre_drop_lane_error,
            self.pre_drop_path.len()
        );
        if let Some(detour) = &self.replanned {
            println!(
                "Nav replan | frame {}, {} waypoints | max waypoint deviation {:.6} m | planned clearance at barrier center {:.6} m",
                detour.frame, detour.waypoints, detour.waypoint_deviation, detour.bypass_clearance
            );
        }
        println!(
            "Nav | walk {:.6} m vs direct {:.6} m | lateral detour {:.6} m | wall clearance {:.6} m | goal error {error:.7} m (arrived {:?})",
            self.length,
            navigation::START.distance(navigation::GOAL),
            self.max_detour,
            self.min_clearance,
            self.arrived
        );
        checks.require(
            self.landed.is_some()
                && self.barrier_drop > 2.3
                && initial_walk > 1.0
                && self.pre_drop_position.x < navigation::BARRIER_UP.x - navigation::BARRIER_HALF.x
                && !self.pre_drop_path.is_empty()
                && self.direct.tile_corridor().len() >= 4,
            "moving agent encounters a physics-landed barrier",
        );
        checks.require(
            grid.tile_count() == 12
                && (2..12).contains(&changed)
                && stats.completed_swaps >= changed as u64
                && stats.failed_bakes == 0
                && stats.dirty_queue_len == 0
                && blocked
                && !grid.is_path_current(&self.direct),
            "dirty tiles rebuild and invalidate direct route",
        );
        checks.require(
            self.replanned.is_some()
                && self.arrived.is_some()
                && self.length > navigation::START.distance(navigation::GOAL) + 0.26
                && self.max_detour > 1.1
                && self.min_clearance > 0.28
                && error < 0.04,
            "autonomous agent completes obstacle detour with clearance",
        );
    }
}

#[derive(Clone, Copy, Debug, Default)]
struct AudioSample {
    factor: f32,
    gain: f32,
    cutoff: f32,
    wall_hit: Option<f32>,
}

#[derive(Default)]
struct AudioProof {
    clear: AudioSample,
    attack: AudioSample,
    blocked: AudioSample,
    release: AudioSample,
    recovered: AudioSample,
    previous: Option<AudioSample>,
    non_monotonic: bool,
    non_monotonic_mix: bool,
    changing_attack_frames: u32,
    changing_release_frames: u32,
    wrong_ray: bool,
}

impl AudioProof {
    fn sample(
        &mut self,
        world: &World,
        audio: crate::acoustics::Acoustics,
        frame: u64,
    ) -> DemoResult {
        let factor = world
            .get::<AudioOcclusion3d>(audio.emitter)
            .unwrap()
            .occlusion_factor;
        let voice = world
            .get::<AudioPlayback>(audio.emitter)
            .ok_or("missing procedural audio voice")?;
        let from = position(world, audio.listener);
        let delta = position(world, audio.emitter) - from;
        let ray = world.resource::<PhysicsWorld3d>().cast_ray(
            from,
            delta,
            delta.length(),
            PhysicsQueryFilter3d {
                groups: Some(CollisionGroups3d::new(u32::MAX, BAFFLE)),
                ..Default::default()
            },
        )?;
        let reading = AudioSample {
            factor,
            gain: voice.effective_gain().ok_or("audio voice has no gain")?,
            cutoff: voice
                .occlusion_cutoff_hz()
                .ok_or("audio voice has no filter")?,
            wall_hit: ray
                .filter(|hit| hit.entity == audio.wall)
                .map(|hit| hit.distance),
        };
        let blocked = (DROP..UNBLOCK).contains(&frame);
        self.wrong_ray |= blocked != reading.wall_hit.is_some();
        if ![reading.factor, reading.gain, reading.cutoff]
            .into_iter()
            .all(f32::is_finite)
        {
            return Err(format!("frame {frame}: non-finite audio occlusion sample").into());
        }
        if let Some(previous) = self.previous.replace(reading) {
            let direction = if blocked { 1.0 } else { -1.0 };
            self.non_monotonic |= (factor - previous.factor) * direction < 0.0;
            let gain_step = (previous.gain - reading.gain) * direction;
            let cutoff_step = (previous.cutoff - reading.cutoff) * direction;
            self.non_monotonic_mix |= gain_step < -0.000_001 || cutoff_step < -0.01;
            if gain_step > 0.000_001 && cutoff_step > 0.01 {
                if blocked {
                    self.changing_attack_frames += 1;
                } else {
                    self.changing_release_frames += 1;
                }
            }
        }
        match frame {
            f if f == DROP - 1 => self.clear = reading,
            DROP => self.attack = reading,
            f if f == UNBLOCK - 1 => self.blocked = reading,
            UNBLOCK => self.release = reading,
            FRAMES => self.recovered = reading,
            _ => {}
        }
        Ok(())
    }

    fn verify(&self, checks: &mut Checks) {
        let [c, a, b, r, e] = [
            self.clear,
            self.attack,
            self.blocked,
            self.release,
            self.recovered,
        ];
        println!(
            "Audio | occlusion {:.6} → {:.6} → {:.6} → {:.6} → {:.6} | wall hit at {:.6} m | gain {:.6} → {:.6} → {:.6} | cutoff {:.2} → {:.2} → {:.2} Hz | gain and cutoff changed together on {}/{} attack/release frames",
            c.factor,
            a.factor,
            b.factor,
            r.factor,
            e.factor,
            b.wall_hit.unwrap_or(f32::NAN),
            c.gain,
            b.gain,
            e.gain,
            c.cutoff,
            b.cutoff,
            e.cutoff,
            self.changing_attack_frames,
            self.changing_release_frames
        );
        checks.require(
            !self.wrong_ray
                && !self.non_monotonic
                && c.factor < 0.000_1
                && (0.08..0.5).contains(&a.factor)
                && b.factor > 0.9999
                && (0.5..0.96).contains(&r.factor)
                && e.factor < 0.000_1,
            "3D physics wall ray and smooth occlusion attack and release",
        );
        checks.require(
            !self.non_monotonic_mix
                && self.changing_attack_frames > 1
                && self.changing_release_frames > 1
                && c.gain > 0.99
                && (0.099..0.102).contains(&b.gain)
                && e.gain > 0.99
                && c.cutoff > 19_999.0
                && (848.0..852.0).contains(&b.cutoff)
                && e.cutoff > 19_999.0,
            "spatial voice mixer applies and releases gain and low-pass response",
        );
    }
}

struct Capture {
    name: &'static str,
    pixels: Vec<u8>,
}

impl Capture {
    fn read(
        runner: &mut OffscreenRunner,
        output: &RenderFrameOutput,
        image: RenderImagePacket,
        name: &'static str,
    ) -> DemoResult<Self> {
        let target = RenderFrameTarget::Image(image);
        let passes = output.report.pass_ids(target);
        let draws = output.report.draw_calls(target);
        let instances = output.report.world_instances(target);
        let view = output
            .report
            .presented_packet(target)
            .and_then(|packet| packet.views().first())
            .ok_or("missing showcase camera")?;
        let submission = runner
            .renderer_mut()
            .passes_mut()
            .view_pass_mut::<nara::render3d::Gpu3dPass>(
                nara::render_core::ViewPipelineId::RENDER_3D,
            )
            .and_then(|pass| pass.view_submission_stats(view.target, view.id))
            .ok_or("missing showcase mesh submission stats")?;
        // Native multi-draw submits many mesh batches in one API call.
        let batches = submission.draw_batches;
        let mdi = submission.native_mdi_calls;
        let mesh_calls = submission.direct_draw_calls + submission.indirect_draw_calls + mdi;
        if !["3d.csm", "3d.depth_prepass", "3d.opaque_sky"]
            .iter()
            .all(|name| passes.iter().any(|id| &id.0 == name))
            || batches < 18
            || mesh_calls == 0
            || draws < mesh_calls
            || (mdi == 0 && draws < 18)
            || instances < 50
        {
            return Err(format!(
                "{name}: incomplete PBR frame ({draws} draws, {instances} instances, {submission:?}, {passes:?})"
            )
            .into());
        }
        println!(
            "Capture {name} | {draws} draws | {mdi} multi-draw calls | {batches} mesh batches | {instances} instances"
        );
        let pixels = runner.readback_primary(output)?;
        Ok(Self { name, pixels })
    }
}

fn verify_views(captures: &[Capture], checks: &mut Checks) {
    for (index, capture) in captures.iter().enumerate() {
        let mut non_black = 0;
        let mut opaque = 0;
        let mut saturated = 0;
        let mut luminance = [0usize; 256];
        let mut colors = [false; 4096];
        for &[r, g, b, alpha] in capture.pixels.as_chunks::<4>().0 {
            let hi = r.max(g).max(b);
            let low = r.min(g).min(b);
            non_black += usize::from(hi > 12);
            opaque += usize::from(alpha == 255);
            saturated += usize::from(hi - low >= 28 && hi > 60);
            let luma = (54 * usize::from(r) + 183 * usize::from(g) + 19 * usize::from(b)) >> 8;
            luminance[luma] += 1;
            let bin = (usize::from(r >> 4) << 8) | (usize::from(g >> 4) << 4) | usize::from(b >> 4);
            colors[bin] = true;
        }
        let total = capture.pixels.len() / 4;
        let percentile = |percent| {
            let mut cumulative = 0;
            luminance
                .iter()
                .position(|count| {
                    cumulative += count;
                    cumulative >= total * percent / 100
                })
                .unwrap_or(0)
        };
        let (p10, p90) = (percentile(10), percentile(90));
        let distinct = colors.into_iter().filter(|&present| present).count();
        println!(
            "Image {} | {non_black}/{total} non-black | {opaque} opaque | {saturated} chromatic | {distinct} RGB bins | luminance P10/P90 {p10}/{p90}",
            capture.name
        );
        checks.require(
            non_black > total * 98 / 100
                && opaque > total * 99 / 100
                && saturated > total / 15
                && distinct > 90
                && p90 - p10 > 44,
            capture.name,
        );
        for other in &captures[..index] {
            let difference: u32 = capture
                .pixels
                .as_chunks::<4>()
                .0
                .iter()
                .zip(other.pixels.as_chunks::<4>().0)
                .step_by(37)
                .map(|(a, b)| (0..3).map(|c| u32::from(a[c].abs_diff(b[c]))).sum::<u32>())
                .sum();
            checks.require(
                difference as usize > total.div_ceil(37) * 3 * 12,
                "camera captures are distinct",
            );
        }
    }
}

#[test]
fn planted_feet_track_a_moving_step() -> DemoResult {
    let mut app = App::new();
    app.add_plugins(DefaultPlugins::offscreen().with_baryx_3d())?;
    let arena = setup(&mut app, RenderTarget::PrimaryWindow, true)?;
    let mut proof = PoseProof::default();
    for frame in 1..=8 {
        app.update_with_delta(STEP)?;
        proof.sample(app.world(), arena.pose, frame)?;
    }
    assert!(proof.lift_travel > 0.015 && proof.ankle_error < 0.001);
    Ok(())
}
