use std::{fs, path::Path, sync::mpsc, time::Duration};

use nara::{
    core::Mat4,
    gameplay3d::RagdollBodies3d,
    nav::{TiledNavMeshStats, TiledNavRaycastOutcome},
    prelude::*,
    render_core::RenderFrameTarget,
    render_wgpu::{
        OffscreenRunner, OffscreenRunnerConfig, RenderFrameOutput, poll_gpu, wgpu, write_rgba8_png,
    },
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
const ROW_BYTES: u32 = EXTENT.width * 4;
const READBACK_BYTES: u64 = (ROW_BYTES * EXTENT.height) as u64;
const READBACK_TIMEOUT: Duration = Duration::from_secs(30);
const _: () = assert!(ROW_BYTES.is_multiple_of(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT));
const WARMUP: u64 = 36;
const DROP: u64 = 45;
const RELEASE: u64 = 88;
const UNBLOCK: u64 = 134;
const STEER: u64 = 156;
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
    let gpu = OffscreenRunner::request_gpu(Some(wgpu::Backends::VULKAN), None)?;
    let adapter = gpu.adapter().get_info();
    println!(
        "GPU {} ({:?}) | {}×{} | fixed step {} ns",
        adapter.name,
        adapter.backend,
        EXTENT.width,
        EXTENT.height,
        STEP.as_nanos()
    );
    let staging = gpu.device().create_buffer(&wgpu::BufferDescriptor {
        label: Some("Showcase capture staging"),
        size: READBACK_BYTES,
        usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
        mapped_at_creation: false,
    });
    let mut app = App::new();
    app.add_plugins((DefaultPlugins::headless(), RenderPlugin::default()))?;
    let mut builder = OffscreenRunner::builder(
        gpu,
        app,
        EXTENT,
        OffscreenRunnerConfig {
            warmup_frames: WARMUP,
            assert_zero_steady_allocations: true,
            ..Default::default()
        },
    )?;
    let image = builder.primary_image();
    let arena = setup(builder.app_mut(), RenderTarget::Image(image.image()), true)?;
    let mut runner = builder.start()?;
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
                        *world.get_mut::<Transform3d>(arena.camera).unwrap() = view.transform();
                    }
                    match frame {
                        DROP => {
                            arena.court.toggle_barrier(world);
                            arena.audio.toggle_listener(world);
                            set_drive(world, arena.buggy, 0.79, 0.0, 0.0);
                        }
                        RELEASE => arena.dummy.release(world),
                        UNBLOCK => arena.audio.toggle_listener(world),
                        STEER => set_drive(world, arena.buggy, 0.69, 0.38, 0.0),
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
        pose.sample(world, arena.pose);
        if frame == DROP - 1 {
            nav = Some(NavProof::new(world, arena.court)?);
            vehicle = Some(VehicleProof::new(world, arena.buggy));
        }
        if frame == RELEASE - 1 {
            ragdoll = Some(RagdollProof::new(world, arena.dummy)?);
        }
        if let Some(proof) = &mut nav {
            proof.sample(world, arena.court, frame);
        }
        if let Some(proof) = &mut vehicle {
            proof.sample(world, arena.buggy, frame);
        }
        if let Some(proof) = &mut ragdoll {
            proof.sample(world, arena.dummy, frame);
        }
        if frame >= DROP - 1 {
            audio.sample(world, arena.audio, frame)?;
        }
        if let Some(&(_, _, name)) = shot {
            captures.push(Capture::read(&runner, &output, image, &staging, name)?);
        }
    }
    let world = runner.runtime().world();
    let mut checks = Checks::default();
    pose.verify(&mut checks);
    ragdoll
        .ok_or("missing ragdoll samples")?
        .verify(world, arena.dummy, &mut checks);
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
    world
        .get::<GlobalTransform3d>(entity)
        .unwrap()
        .translation()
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
    first_target: Option<Vec3>,
    target_travel: f32,
    ik_error: f32,
    length_error: f32,
    spring_clearance: Option<f32>,
    cloth_clearance: Option<f32>,
    palette: Vec<Mat4>,
    deformed: Vec<Vec3>,
    free_clearance: Option<f32>,
    contact_deflection: f32,
    wind_deflection: f32,
}

impl PoseProof {
    fn sample(&mut self, world: &World, rig: characters::PoseLab) {
        let joints = rig.arm.map(|e| position(world, e));
        let target = position(world, rig.beacon);
        self.target_travel = self
            .target_travel
            .max(target.distance(*self.first_target.get_or_insert(target)));
        self.ik_error = self.ik_error.max(joints[3].distance(target));
        for (edge, length) in joints.windows(2).zip(characters::ARM_LENGTHS) {
            self.length_error = self
                .length_error
                .max((edge[0].distance(edge[1]) - length).abs());
        }
        let torso = position(world, rig.torso);
        let inflated_radius = characters::SCARF_RADIUS + characters::TORSO_RADIUS;
        let signed = |e| position(world, e).distance(torso) - inflated_radius;
        for &joint in &rig.scarf[1..] {
            let distance = signed(joint);
            self.spring_clearance = Some(
                self.spring_clearance
                    .map_or(distance, |old| old.min(distance)),
            );
        }
        let mesh = &world.get::<Mesh3d>(rig.ribbon).unwrap().0;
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
            self.deformed.push(deformed - torso);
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
        let [free_first, free_tip, still_tip] = rig.controls.unwrap();
        let free = signed(free_first);
        self.free_clearance = Some(self.free_clearance.map_or(free, |old| old.min(free)));
        let tip = position(world, rig.scarf[rig.scarf.len() - 1]);
        self.contact_deflection = self
            .contact_deflection
            .max(tip.distance(position(world, free_tip)));
        self.wind_deflection = self
            .wind_deflection
            .max(tip.distance(position(world, still_tip)));
    }

    fn verify(&self, checks: &mut Checks) {
        let clearance = self.spring_clearance.unwrap_or(f32::NAN);
        let cloth = self.cloth_clearance.unwrap_or(f32::NAN);
        let free = self.free_clearance.unwrap_or(f32::NAN);
        println!(
            "FABRIK | target excursion {:.6} m | max tip error {:.8} m | max link error {:.8} m",
            self.target_travel, self.ik_error, self.length_error
        );
        println!(
            "Spring | max wind deflection {:.6} m | max collider deflection {:.6} m | min padded joint clearance {clearance:+.8} m | skinned surface clearance ≥ {cloth:+.6} m | no-collider joint clearance {free:+.6} m",
            self.wind_deflection, self.contact_deflection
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
                && self.wind_deflection > 0.16,
            "spring wind, collider deflection, and clearance",
        );
    }
}

struct RagdollProof {
    bodies: [Entity; characters::BONE_COUNT],
    start: [Vec3; characters::BONE_COUNT],
    before: Velocity3d,
    after: Velocity3d,
    hip_drop: f32,
    head_drop: f32,
    wrist_drop: f32,
    contacts: u16,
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
    reset_hip_error: f32,
    reset_pose_error: f32,
    reset_consumed: bool,
}

impl RagdollProof {
    fn new(world: &World, rig: characters::Dummy) -> DemoResult<Self> {
        let proxies = world.resource::<RagdollBodies3d>();
        let mut bodies = rig.bones;
        for body in &mut bodies {
            *body = proxies.body(*body).ok_or("missing ragdoll proxy")?;
        }
        Ok(Self {
            bodies,
            start: rig.bones.map(|bone| position(world, bone)),
            before: *world
                .get::<Velocity3d>(bodies[0])
                .ok_or("missing proxy velocity")?,
            after: Velocity3d::default(),
            hip_drop: 0.0,
            head_drop: 0.0,
            wrist_drop: 0.0,
            contacts: 0,
            joints: 0,
            was_dynamic: false,
            was_kinematic: bodies
                .iter()
                .all(|&body| world.get::<RigidBody3d>(body) == Some(&RigidBody3d::Kinematic)),
            rest_start: None,
            rest_drift: 0.0,
            rest_rotation: 0.0,
            rest_speed: 0.0,
            rest_spin: 0.0,
            reset_speed: 0.0,
            reset_spin: 0.0,
            reset_hip_error: f32::INFINITY,
            reset_pose_error: 0.0,
            reset_consumed: false,
        })
    }

    fn sample(&mut self, world: &World, rig: characters::Dummy, frame: u64) {
        let physics = world.resource::<PhysicsWorld3d>();
        let joints = rig.bones.map(|bone| position(world, bone));
        let velocity = |bone| *world.get::<Velocity3d>(bone).unwrap();
        if frame == RELEASE {
            self.after = velocity(self.bodies[0]);
            self.joints = self
                .bodies
                .iter()
                .filter(|&&bone| physics.contains_joint(bone))
                .count();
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
            let pose = std::array::from_fn(|i| {
                (
                    joints[i],
                    physics.body_pose(self.bodies[i]).unwrap().rotation,
                )
            });
            let start = self.rest_start.get_or_insert(pose);
            for ((&bone, (point, rotation)), &(first, initial_rotation)) in
                self.bodies.iter().zip(pose).zip(start.iter())
            {
                let v = velocity(bone);
                self.rest_drift = self.rest_drift.max(point.distance(first));
                self.rest_rotation = self
                    .rest_rotation
                    .max(rotation.angle_between(initial_rotation));
                self.rest_speed = self.rest_speed.max(v.linear.length());
                self.rest_spin = self.rest_spin.max(v.angular.length());
            }
        }
        if frame == RESET {
            self.reset_consumed = world.get::<Teleport3d>(rig.root).is_none();
            self.reset_hip_error = joints[0].distance(characters::dummy_bind_hip());
            for (&bone, point) in self.bodies.iter().zip(joints) {
                let proxy = physics.body_pose(bone).unwrap();
                let v = velocity(bone);
                self.reset_pose_error =
                    self.reset_pose_error.max(proxy.translation.distance(point));
                self.reset_speed = self.reset_speed.max(v.linear.length());
                self.reset_spin = self.reset_spin.max(v.angular.length());
            }
        }
    }

    fn verify(&self, world: &World, rig: characters::Dummy, checks: &mut Checks) {
        let flat = |v: Vec3| Vec2::new(v.x, v.z);
        let before = flat(self.before.linear);
        let after = flat(self.after.linear);
        let handoff_error = before.distance(after);
        let proxies = world.resource::<RagdollBodies3d>();
        let reused = rig.bones.into_iter().zip(self.bodies).all(|(joint, body)| {
            proxies.body(joint) == Some(body)
                && world.get::<RigidBody3d>(body) == Some(&RigidBody3d::Kinematic)
        });
        println!(
            "Ragdoll | {} bodies, {} joints | hip XZ velocity {:?} → {:?} m/s (error {handoff_error:.6}) | yaw velocity {:+.6} → {:+.6} rad/s",
            self.bodies.len(),
            self.joints,
            before.to_array(),
            after.to_array(),
            self.before.angular.y,
            self.after.angular.y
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
            "Ragdoll reset | hip/proxy pose errors {:.7}/{:.7} m | max speed {:.7} m/s | max spin {:.7} rad/s",
            self.reset_hip_error, self.reset_pose_error, self.reset_speed, self.reset_spin
        );
        checks.require(
            self.was_kinematic && self.was_dynamic && self.joints + 1 == self.bodies.len(),
            "all ragdoll bodies and joints switch to physical",
        );
        checks.require(
            before.length() > 0.24
                && handoff_error < 0.10
                && self.before.angular.y.abs() > 0.04
                && (self.before.angular.y - self.after.angular.y).abs() < 0.10,
            "ragdoll inherits moving pose velocity",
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
                && self.reset_hip_error < 0.001
                && self.reset_pose_error < 0.001
                && self.reset_speed < 0.001
                && self.reset_spin < 0.001,
            "ragdoll teleport clears motion and reuses proxies",
        );
    }
}

struct VehicleProof {
    start: Transform3d,
    forward: f32,
    yaw: f32,
    pitch: f32,
    compression: f32,
    min_compression: f32,
    ackermann_gap: f32,
    ground_mask: u8,
    four_on_road: u32,
    on_a_ramp: u32,
}

impl VehicleProof {
    fn new(world: &World, buggy: vehicle::Buggy) -> Self {
        Self {
            start: *world.get::<Transform3d>(buggy.chassis).unwrap(),
            forward: 0.0,
            yaw: 0.0,
            pitch: 0.0,
            compression: 0.0,
            min_compression: f32::INFINITY,
            ackermann_gap: 0.0,
            ground_mask: 0,
            four_on_road: 0,
            on_a_ramp: 0,
        }
    }

    fn sample(&mut self, world: &World, buggy: vehicle::Buggy, frame: u64) {
        if !(DROP..=BRAKE + 22).contains(&frame) {
            return;
        }
        let pose = *world.get::<Transform3d>(buggy.chassis).unwrap();
        let initial = self.start.orientation() * Vec3::NEG_Z;
        let heading = pose.orientation() * Vec3::NEG_Z;
        self.forward = self
            .forward
            .max((pose.translation - self.start.translation).dot(initial));
        self.yaw = self.yaw.max(
            Vec2::new(initial.x, initial.z)
                .angle_to(Vec2::new(heading.x, heading.z))
                .abs(),
        );
        self.pitch = self.pitch.max(heading.y.abs().asin());
        let wheels = buggy
            .wheels
            .map(|e| *world.get::<VehicleWheelState3d>(e).unwrap());
        let [left, right, _, _] = wheels;
        if left.contact.is_some()
            && right.contact.is_some()
            && left.steering_angle > right.steering_angle
        {
            self.ackermann_gap = self
                .ackermann_gap
                .max(left.steering_angle - right.steering_angle);
        }
        let mut on_road = 0;
        let mut on_a_ramp = false;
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
                on_a_ramp |= contact.normal.x.abs() > 0.09;
            }
        }
        self.four_on_road += u32::from(on_road == 4);
        self.on_a_ramp += u32::from(on_a_ramp);
    }

    fn verify(&self, checks: &mut Checks) {
        println!(
            "Vehicle | forward {:.6} m | yaw {:.5}° | pitch {:.5}° | compression [{:.6}, {:.6}] m | inner/outer steering gap {:.5}° | {} wheels loaded, {} frames with 4 on course, {} frames on ramp",
            self.forward,
            self.yaw.to_degrees(),
            self.pitch.to_degrees(),
            self.min_compression,
            self.compression,
            self.ackermann_gap.to_degrees(),
            self.ground_mask.count_ones(),
            self.four_on_road,
            self.on_a_ramp
        );
        checks.require(
            self.forward > 7.0 && self.yaw > 0.14 && self.ackermann_gap > 0.009,
            "buggy drives and turns with signed Ackermann steering",
        );
        checks.require(
            self.pitch > 0.065
                && self.compression > 0.043
                && self.compression - self.min_compression > 0.025
                && self.ground_mask == 0b1111
                && self.four_on_road > 50
                && self.on_a_ramp > 24,
            "four damped wheels bear load over the ramp",
        );
    }
}

struct NavProof {
    direct: NavPath3d,
    revisions: Vec<(NavTileCoord, u64)>,
    start_movement: f32,
    last: Vec3,
    length: f32,
    max_detour: f32,
    barrier_drop: f32,
    min_clearance: f32,
    landed: Option<u64>,
    arrived: Option<u64>,
    replanned: bool,
}

impl NavProof {
    fn new(world: &World, court: navigation::Court) -> DemoResult<Self> {
        let grid = world.resource::<TiledNavMesh3d>();
        let direct = grid
            .find_path(navigation::START, navigation::GOAL, 0.04)
            .ok_or("courtyard initially has no route")?;
        if direct.points().len() != 2
            || grid.raycast(navigation::START, navigation::GOAL) != TiledNavRaycastOutcome::Clear
        {
            return Err("courtyard must begin with a clear multi-tile straight route".into());
        }
        let at = position(world, court.agent);
        Ok(Self {
            direct,
            revisions: grid
                .tiles()
                .map(|(coord, tile)| (coord, tile.generation()))
                .collect(),
            start_movement: at.distance(navigation::START),
            last: at,
            length: at.distance(navigation::START),
            max_detour: 0.0,
            barrier_drop: 0.0,
            min_clearance: f32::INFINITY,
            landed: None,
            arrived: None,
            replanned: false,
        })
    }

    fn sample(&mut self, world: &World, court: navigation::Court, frame: u64) {
        let point = position(world, court.agent);
        let barrier = position(world, court.barrier);
        self.length += self.last.distance(point);
        self.last = point;
        self.barrier_drop = self.barrier_drop.max(navigation::BARRIER_UP.y - barrier.y);
        self.max_detour = self.max_detour.max((point.z - navigation::START.z).abs());
        let agent = world.get::<NavAgent3d>(court.agent).unwrap();
        if world.get::<NavObstacle3d>(court.barrier).unwrap().enabled {
            self.landed.get_or_insert(frame);
            let border = (point - barrier).abs() - navigation::BARRIER_HALF;
            let border = Vec2::new(border.x, border.z);
            let distance = border.max(Vec2::ZERO).length() + border.max_element().min(0.0);
            self.min_clearance = self.min_clearance.min(distance);
            let grid = world.resource::<TiledNavMesh3d>();
            self.replanned |= agent.remaining().len() > 1
                && !agent.is_partial()
                && !grid.is_path_current(&self.direct);
        }
        if agent.is_finished() && !agent.is_partial() && point.distance(navigation::GOAL) < 0.04 {
            self.arrived.get_or_insert(frame);
        }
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
        println!(
            "Nav | {} tiles, {changed} revised, {} swaps, {} failed | barrier fell {:.6} m (landed {:?}) | initial walk {:.6} m",
            grid.tile_count(),
            stats.completed_swaps,
            stats.failed_bakes,
            self.barrier_drop,
            self.landed,
            self.start_movement
        );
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
                && self.start_movement > 1.0
                && self.direct.tile_corridor().len() >= 4,
            "moving agent encounters a Rapier-landed barrier",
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
            self.replanned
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
    previous: f32,
    non_monotonic: bool,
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
        self.non_monotonic |= if blocked {
            factor < self.previous
        } else {
            factor > self.previous
        };
        self.previous = factor;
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
            "Audio | occlusion {:.6} → {:.6} → {:.6} → {:.6} → {:.6} | wall hit at {:.6} m | gain {:.6} → {:.6} → {:.6} | cutoff {:.2} → {:.2} → {:.2} Hz",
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
            e.cutoff
        );
        checks.require(
            !self.wrong_ray
                && !self.non_monotonic
                && c.factor < 0.000_1
                && (0.08..0.5).contains(&a.factor)
                && b.factor > 0.9999
                && (0.5..0.96).contains(&r.factor)
                && e.factor < 0.000_1,
            "Rapier wall ray and smooth occlusion attack and release",
        );
        checks.require(
            c.gain > 0.99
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
        runner: &OffscreenRunner,
        output: &RenderFrameOutput,
        image: RenderImagePacket,
        staging: &wgpu::Buffer,
        name: &'static str,
    ) -> DemoResult<Self> {
        let target = RenderFrameTarget::Image(image);
        let passes = output.report.pass_ids(target);
        let draws = output.report.draw_calls(target);
        let instances = output.report.world_instances(target);
        if !["3d.csm", "3d.depth_prepass", "3d.opaque_sky"]
            .iter()
            .all(|name| passes.iter().any(|id| &id.0 == name))
            || draws < 18
            || instances < 50
        {
            return Err(format!(
                "{name}: incomplete PBR frame ({draws} draws, {instances} instances, {passes:?})"
            )
            .into());
        }
        println!("Capture {name} | {draws} draws | {instances} instances");
        let (_, source) = output
            .images
            .iter()
            .find(|(packet, _)| packet.image() == image.image())
            .ok_or("missing showcase image target")?;
        let texture = source
            .native_texture()
            .ok_or("showcase image was retired")?;
        let gpu = runner.renderer().context();
        let mut encoder = gpu.device().create_command_encoder(&Default::default());
        encoder.copy_texture_to_buffer(
            texture.as_image_copy(),
            wgpu::TexelCopyBufferInfo {
                buffer: staging,
                layout: wgpu::TexelCopyBufferLayout {
                    bytes_per_row: Some(ROW_BYTES),
                    ..Default::default()
                },
            },
            texture.size(),
        );
        gpu.submit([encoder.finish()], std::slice::from_ref(source))?;
        let (send, receive) = mpsc::channel();
        let slice = staging.slice(..);
        slice.map_async(wgpu::MapMode::Read, move |result| {
            let _ = send.send(result);
        });
        poll_gpu(gpu, None, READBACK_TIMEOUT)?;
        receive.recv_timeout(READBACK_TIMEOUT)??;
        let pixels = slice.get_mapped_range()?.to_vec();
        staging.unmap();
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
