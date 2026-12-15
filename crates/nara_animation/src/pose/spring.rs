use std::{
    collections::BTreeSet,
    f32::consts::{PI, TAU},
};

use crate::{SpringBone3d, SpringCollider3d};
use nara_app::{SpatialDiscontinuity, VirtualTime};
use nara_core::{Affine3A, Mat3, Quat, Vec2, Vec3};
use nara_ecs::{
    Entity, Local, QueryState, World,
    bevy_ecs::{entity::EntityHashMap, lifecycle::RemovedComponentReader},
};
use nara_scene::WorldWind3d;
use nara_scene::spatial::{ChildOf, GlobalTransform3d, Transform3d};

use super::{
    PoseState,
    chain::{BoneLink, cone_direction, perpendicular},
    hierarchy_into, math, set_rotation,
    socket::{self, SocketPoses},
};

#[derive(Clone, Copy)]
struct Collider<Origin = Vec3> {
    origin: Origin,
    start: Vec3,
    end: Vec3,
    radius: f32,
}

impl Collider<[f64; 3]> {
    fn from_world(
        origin: [f64; 3],
        shape: SpringCollider3d,
        global: &GlobalTransform3d,
    ) -> Option<Self> {
        let (start, end, radius) = match shape {
            SpringCollider3d::Sphere { offset, radius } => (offset, offset, radius),
            SpringCollider3d::Capsule { start, end, radius } => (start, end, radius),
        };
        let affine = global.affine();
        let start = affine.transform_vector3(start);
        let end = affine.transform_vector3(end);
        let radius = (f64::from(radius) * math::maximum_stretch(affine.matrix3.into())) as f32;
        (start.is_finite() && end.is_finite() && radius.is_finite() && radius > 0.0).then_some(
            Self {
                origin,
                start,
                end,
                radius,
            },
        )
    }

    fn relative_to(self, anchor: [f64; 3]) -> Collider {
        Collider {
            origin: Vec3::from_array(std::array::from_fn(|axis| {
                (self.origin[axis] - anchor[axis]) as f32
            })),
            start: self.start,
            end: self.end,
            radius: self.radius,
        }
    }
}

impl Collider {
    fn clearance(self, tip: Vec3, radius: f32) -> f32 {
        let tip = tip - self.origin;
        let segment = self.end - self.start;
        let fraction = segment.try_normalize().map_or(0.0, |axis| {
            ((tip - self.start).dot(axis) / segment.length()).clamp(0.0, 1.0)
        });
        tip.distance(self.start + segment * fraction) - (self.radius + radius)
    }
}

// The simulation uses translated f32 frames. Keep bounds in the same precise f64
// world coordinates as socket anchors, even when a world origin shift is pending.
#[derive(Clone, Copy)]
struct Bounds {
    min: [f64; 3],
    max: [f64; 3],
}

impl Bounds {
    fn collider(c: Collider<[f64; 3]>) -> Self {
        // Allow for cancellation between large relative origins and endpoint offsets.
        let pad =
            f64::from(c.radius) + 1e-5 * f64::from(c.start.abs().max(c.end.abs()).max_element());
        Self {
            min: std::array::from_fn(|i| c.origin[i] + (f64::from(c.start[i].min(c.end[i])) - pad)),
            max: std::array::from_fn(|i| c.origin[i] + (f64::from(c.start[i].max(c.end[i])) + pad)),
        }
    }

    fn chain(
        origin: [f64; 3],
        parent: Affine3A,
        links: &[BoneLink],
        particles: &[Particle],
        radius: f32,
    ) -> Self {
        // Every trial direction is normalized before clearance. Bound all possible bends,
        // including a rotation that aligns the next link with a stretched parent axis.
        let mut stretch = math::maximum_stretch(parent.matrix3.into());
        let mut reach = f64::from(radius.max(0.0));
        for link in links {
            reach += stretch * link.base_vector().as_dvec3().length();
            stretch *= link.maximum_stretch() * 1.00001;
        }
        if !reach.is_finite() {
            return Self {
                min: [f64::NEG_INFINITY; 3],
                max: [f64::INFINITY; 3],
            };
        }
        let mut extent = [reach * 1.25 + 0.01; 3];
        for p in particles {
            let tips = p.current.abs().max(p.previous.abs()).max(p.animated.abs());
            for i in 0..3 {
                extent[i] = extent[i].max(f64::from(tips[i]) + reach);
            }
        }
        Self {
            min: std::array::from_fn(|i| origin[i] - extent[i]),
            max: std::array::from_fn(|i| origin[i] + extent[i]),
        }
    }

    fn overlaps(&self, other: &Self) -> bool {
        (0..3).all(|i| self.min[i] <= other.max[i] && self.max[i] >= other.min[i])
    }
}

type WorldCollider = (Entity, Collider<[f64; 3]>, Bounds);

struct ContactReach {
    anchor: Vec3,
    axes: Mat3,
    rest: Vec3,
    limit: f32,
    radius: f32,
}

impl ContactReach {
    fn clearance(&self, direction: Vec3, colliders: &[Collider]) -> f32 {
        let tip = self.anchor + self.axes * direction;
        colliders
            .iter()
            .map(|collider| collider.clearance(tip, self.radius))
            .fold(f32::INFINITY, f32::min)
    }

    fn resolve(&self, direction: Vec3, colliders: &[Collider]) -> Vec3 {
        let mut best_gap = self.clearance(direction, colliders);
        if best_gap >= 0.0 || self.limit == 0.0 {
            return direction;
        }
        let bend = self.rest.angle_between(direction).min(self.limit);
        let tangent = perpendicular(self.rest, direction)
            .try_normalize()
            .unwrap_or_else(|| self.rest.any_orthonormal_vector());
        let across = self.rest.cross(tangent);
        let direction_at = |angle: f32, azimuth: f32| {
            let (azimuth_sin, azimuth_cos) = azimuth.sin_cos();
            let (sin, cos) = angle.sin_cos();
            (self.rest * cos + (tangent * azimuth_cos + across * azimuth_sin) * sin)
                .normalize_or(self.rest)
        };
        let clearance_at = |angle, azimuth| self.clearance(direction_at(angle, azimuth), colliders);
        let margin = 2e-6
            * self
                .axes
                .x_axis
                .length()
                .max(self.axes.y_axis.length())
                .max(self.axes.z_axis.length());
        let mut best = direction;
        let mut best_alignment = -1.0;
        let mut consider = |angle: f32, azimuth: f32| {
            let candidate = direction_at(angle, azimuth);
            let gap = self.clearance(candidate, colliders);
            if gap < margin {
                if best_gap < margin && gap > best_gap {
                    best = candidate;
                    best_gap = gap;
                }
                return gap;
            }
            // Refine toward the incoming direction along an arc that stays within the cone.
            // Keep the clear endpoint of the bracket even if another collider cuts the arc.
            let (mut low, mut high) = (0.0, 1.0);
            let mut clear = candidate;
            for _ in 0..16 {
                let t = (low + high) * 0.5;
                let candidate = direction_at(bend + (angle - bend) * t, azimuth * t);
                if self.clearance(candidate, colliders) >= margin {
                    high = t;
                    clear = candidate;
                } else {
                    low = t;
                }
            }
            let alignment = direction.dot(clear);
            if best_gap < margin || alignment > best_alignment {
                best = clear;
                best_gap = margin;
                best_alignment = alignment;
            }
            gap
        };
        consider(0.0, 0.0);
        // Include the current bend and the cone boundary so a blocked radial push can slide
        // sideways along either tangent. Also try an interior ring for overlapping obstacles.
        let rings = [bend, self.limit, self.limit * 0.5];
        let azimuth_step = TAU / 8.0;
        for (index, &angle) in rings.iter().enumerate() {
            if angle <= 1e-7 || rings[..index].contains(&angle) {
                continue;
            }
            let (mut azimuth, mut gap) = (0.0, f32::NEG_INFINITY);
            for step in -4..4 {
                let sample = step as f32 * azimuth_step;
                let sample_gap = consider(angle, sample);
                if sample_gap > gap {
                    (azimuth, gap) = (sample, sample_gap);
                }
            }
            if gap < margin {
                // Search around the least-penetrating sample for a local clearance maximum.
                // This can find tangents on clear arcs narrower than the sample spacing.
                let (mut low, mut high) = (azimuth - azimuth_step, azimuth + azimuth_step);
                for _ in 0..16 {
                    let third = (high - low) / 3.0;
                    let (left, right) = (low + third, high - third);
                    if clearance_at(angle, left) < clearance_at(angle, right) {
                        low = left;
                    } else {
                        high = right;
                    }
                }
                let azimuth = ((low + high) * 0.5 + PI).rem_euclid(TAU) - PI;
                consider(angle, azimuth);
            }
        }
        best
    }
}

#[derive(Clone, Copy)]
struct Particle {
    link: (Entity, Entity),
    animated: Vec3,
    current: Vec3,
    previous: Vec3,
}

impl Particle {
    fn new(link: BoneLink, animated: Vec3) -> Self {
        Self {
            link: (link.entity, link.child),
            animated,
            current: animated,
            previous: animated,
        }
    }
}

#[derive(Clone, Copy)]
struct Anchor {
    parent: Option<Entity>,
    generation: u64,
    position: [f64; 3],
}

#[derive(Default)]
struct History {
    particles: Vec<Particle>,
    anchor: Option<Anchor>,
    step: f32,
}

#[derive(Default)]
pub(super) struct SpringWork {
    owners: Vec<(usize, Entity)>,
    colliders: Vec<WorldCollider>,
    history: EntityHashMap<History>,
    removed: RemovedComponentReader<SpringBone3d>,
    chain: ChainWork,
}

#[derive(Default)]
struct ChainWork {
    joints: Vec<Entity>,
    path: Vec<Entity>,
    links: Vec<BoneLink>,
    targets: Vec<Vec3>,
    colliders: Vec<Collider>,
    rotations: Vec<Quat>,
}

#[derive(Clone, Copy)]
struct Frame<'a> {
    dt: f32,
    time: f32,
    wind: Option<SpringWind>,
    colliders: &'a [WorldCollider],
}

#[derive(Clone, Copy)]
struct SpringWind {
    field: WorldWind3d,
    period: f64,
}

impl SpringWind {
    fn new(field: WorldWind3d) -> Self {
        Self {
            field,
            period: f64::from(field.sanitized().noise_scale),
        }
    }

    fn sample(self, world_xz: [f64; 2], time: f32) -> Vec2 {
        // A full tile does not change the sample, even after the sampler advects it in time.
        let periodic = Vec2::from_array(world_xz.map(|axis| (axis % self.period) as f32));
        self.field.sample_wind(periodic, time)
    }
}

type SpringOwners = QueryState<(Entity, &'static SpringBone3d)>;
type SpringColliders = QueryState<(
    Entity,
    &'static SpringCollider3d,
    &'static GlobalTransform3d,
)>;
type SceneWind = QueryState<(Entity, &'static WorldWind3d)>;

pub(super) fn collect_socket_dependencies(world: &mut World, sockets: &mut BTreeSet<Entity>) {
    let mut owners = world.query::<(Entity, &SpringBone3d)>();
    let mut colliders = world.query_filtered::<Entity, nara_ecs::With<SpringCollider3d>>();
    let mut path = Vec::new();
    let mut add_ancestors = |entity| {
        if hierarchy_into(world, entity, &mut path) {
            sockets.extend(
                path.iter()
                    .copied()
                    .filter(|&entity| socket::owns_pose(world, entity)),
            );
        }
    };
    let mut all_colliders = false;
    for (owner, spring) in owners.iter(world) {
        if !spring.enabled || spring.joints.len() < 2 {
            continue;
        }
        let Some(root) = spring.joints[0].resolve(world, owner) else {
            continue;
        };
        add_ancestors(root);
        all_colliders |= spring.colliders.is_empty();
        if !all_colliders {
            for reference in &spring.colliders {
                if let Some(entity) = reference.resolve(world, owner)
                    && world.get::<SpringCollider3d>(entity).is_some()
                {
                    add_ancestors(entity);
                }
            }
        }
    }
    if all_colliders {
        for entity in colliders.iter(world) {
            add_ancestors(entity);
        }
    }
}

pub(super) fn solve(
    world: &mut World,
    owners: &mut SpringOwners,
    colliders: &mut SpringColliders,
    wind: &mut SceneWind,
    mut work: Local<SpringWork>,
) {
    let work = &mut *work;
    if let Some(component) = world.component_id::<SpringBone3d>()
        && let Some(removed) = world.removed_components().get(component)
    {
        if work.removed.missed_messages(removed) != 0 {
            work.history.clear();
        }
        for removal in work.removed.read(removed).cloned() {
            work.history.remove(&Entity::from(removal));
        }
    }
    work.history.retain(|owner, _| {
        owners
            .get(world, *owner)
            .is_ok_and(|(_, spring)| spring.enabled)
    });
    work.owners.clear();
    for (owner, spring) in owners.iter(world) {
        if spring.enabled
            && spring.joints.len() >= 2
            && let Some(root) = spring.joints[0].resolve(world, owner)
            && hierarchy_into(world, root, &mut work.chain.path)
        {
            work.owners.push((work.chain.path.len(), owner));
        } else {
            work.history.remove(&owner);
        }
    }
    if work.owners.is_empty() {
        return;
    }
    work.owners.sort_unstable();
    work.colliders.clear();
    let sockets = &world.resource::<PoseState>().socket_poses;
    work.colliders
        .extend(colliders.iter(world).filter_map(|(entity, shape, pose)| {
            let origin = sockets.precise_point(world, entity, Vec3::ZERO, &mut work.chain.path)?;
            let collider = Collider::from_world(origin, *shape, pose)?;
            Some((entity, collider, Bounds::collider(collider)))
        }));
    work.colliders.sort_unstable_by_key(|(entity, ..)| *entity);
    let time = world
        .get_resource::<VirtualTime>()
        .copied()
        .unwrap_or_default();
    let frame = Frame {
        // Subdivide large render steps and bound catch-up after a hitch for this presentation pass.
        dt: time.delta_seconds().min(1.0 / 15.0),
        time: time.elapsed_seconds() as f32,
        wind: WorldWind3d::select(wind.iter(world)).map(SpringWind::new),
        colliders: &work.colliders,
    };

    for &(_, owner) in &work.owners {
        let Some(spring) = world.get::<SpringBone3d>(owner) else {
            continue;
        };
        if simulate(
            world,
            owner,
            spring,
            frame,
            &world.resource::<PoseState>().socket_poses,
            work.history.entry(owner).or_default(),
            &mut work.chain,
        )
        .is_none()
        {
            work.history.remove(&owner);
            continue;
        }
        let rotations = || work.chain.links.iter().zip(&work.chain.rotations);
        {
            let mut state = world.resource_mut::<PoseState>();
            for (link, &rotation) in rotations() {
                let base = link.local.rotation;
                state.springs_changed |= base != rotation;
                state.remember_rotation(link.entity, base, rotation);
            }
        }
        for (link, &rotation) in rotations() {
            set_rotation(world, link.entity, rotation);
        }
    }
}

fn simulate(
    world: &World,
    owner: Entity,
    spring: &SpringBone3d,
    frame: Frame<'_>,
    sockets: &SocketPoses,
    history: &mut History,
    work: &mut ChainWork,
) -> Option<()> {
    if !spring.gravity.is_finite()
        || ![
            spring.stiffness,
            spring.drag,
            spring.radius,
            spring.wind_sensitivity,
            spring.max_angle,
            spring.teleport_distance,
        ]
        .into_iter()
        .all(f32::is_finite)
    {
        return None;
    }
    work.joints.clear();
    for joint in &spring.joints {
        work.joints.push(joint.resolve(world, owner)?);
    }
    let root = work.joints[0];
    if !hierarchy_into(world, root, &mut work.path) {
        return None;
    }
    // Read earlier spring writes from the live locals. The shared pose pass publishes globals
    // after every chain has finished. Resolved socket branches keep their exact post-IK basis.
    let mut parent = Affine3A::IDENTITY.as_daffine3();
    for &ancestor in work.path.iter().skip(1).rev() {
        if let Some(path) = sockets.override_path(ancestor) {
            parent = path
                .iter()
                .fold(Affine3A::IDENTITY.as_daffine3(), |parent, local| {
                    parent * local.affine().as_daffine3()
                });
        } else if let Some(local) = world.get::<Transform3d>(ancestor) {
            parent *= local.affine().as_daffine3();
        }
    }
    let position = sockets.precise_point_in_path(world, &work.path, Vec3::ZERO)?;
    let origin_offset = world
        .get_resource::<nara_scene::WorldOriginOffset3d>()
        .copied()
        .unwrap_or_default()
        .accumulated_offset;
    let absolute_position = [
        position[0] + origin_offset[0],
        position[1] + origin_offset[1],
        position[2] + origin_offset[2],
    ];
    parent.translation = Vec3::ZERO.as_dvec3();
    let parent = parent.as_affine3a();
    if !math::invertible(parent) {
        return None;
    }
    let anchor = Anchor {
        parent: world.get::<ChildOf>(root).map(ChildOf::parent),
        generation: work
            .path
            .iter()
            .filter_map(|&entity| world.get::<SpatialDiscontinuity>(entity))
            .fold(0, |stamp, marker| stamp.wrapping_add(marker.generation())),
        position: absolute_position,
    };
    work.links.clear();
    work.targets.clear();
    let mut animated_parent = parent;
    for pair in work.joints.windows(2) {
        let mut link = BoneLink::between(world, pair[0], pair[1])?;
        if pair[0] == root {
            link.local.translation = Vec3::ZERO;
        }
        let (next, position) = link.advance(animated_parent, link.local.rotation);
        if !position.is_finite() {
            return None;
        }
        animated_parent = next;
        work.links.push(link);
        work.targets.push(position);
    }
    let threshold = spring.teleport_distance.max(0.0);
    let frame_shift = history.anchor.map_or(Vec3::ZERO, |previous| {
        let [x, y, z] = previous.position;
        Vec3::new(
            (x - absolute_position[0]) as f32,
            (y - absolute_position[1]) as f32,
            (z - absolute_position[2]) as f32,
        )
    });
    let reset = history.anchor.is_some_and(|previous| {
        previous.parent != anchor.parent
            || previous.generation != anchor.generation
            || frame_shift.length() > threshold
            || history.particles.len() != work.links.len()
            || history
                .particles
                .iter()
                .zip(work.links.iter().zip(&work.targets))
                .any(|(particle, (link, &target))| {
                    particle.link != (link.entity, link.child)
                        || (particle.animated + frame_shift).distance(target) > threshold
                })
    });
    if reset || history.anchor.is_none() {
        history.particles.clear();
        history.particles.extend(
            work.links
                .iter()
                .copied()
                .zip(&work.targets)
                .map(|(link, &target)| Particle::new(link, target)),
        );
        history.step = 0.0;
    } else {
        // Particle history lives in the translated anchor frame. Preserve world inertia when
        // the anchor moves, while keeping substep displacements independent of world magnitude.
        for particle in &mut history.particles {
            particle.current += frame_shift;
            particle.previous += frame_shift;
        }
    }
    history.anchor = Some(anchor);
    for (particle, &target) in history.particles.iter_mut().zip(&work.targets) {
        particle.animated = target;
    }

    work.colliders.clear();
    if spring.colliders.is_empty() && !frame.colliders.is_empty() {
        let reach = Bounds::chain(
            position,
            parent,
            &work.links,
            &history.particles,
            spring.radius,
        );
        work.colliders.extend(
            frame
                .colliders
                .iter()
                .filter(|(_, _, bounds)| reach.overlaps(bounds))
                .map(|&(_, collider, _)| collider.relative_to(position)),
        );
    } else {
        for reference in &spring.colliders {
            if let Some(entity) = reference.resolve(world, owner)
                && let Ok(index) = frame
                    .colliders
                    .binary_search_by_key(&entity, |&(entity, ..)| entity)
            {
                work.colliders
                    .push(frame.colliders[index].1.relative_to(position));
            }
        }
    }

    let count = (frame.dt * 120.0).ceil().max(1.0) as u32;
    let dt = if reset { 0.0 } else { frame.dt / count as f32 };
    let mut integrator = Integrator {
        dt,
        inertia: (-spring.drag.max(0.0) * dt).exp(),
        collider_radius: spring.radius.max(0.0),
        limit: spring.max_angle.clamp(0.0, PI),
    };
    if history.step > 0.0 {
        integrator.inertia *= dt / history.step;
    }
    work.rotations.resize(work.links.len(), Quat::IDENTITY);
    for tick in 0..count {
        let mut parent = parent;
        let time = frame.time - dt * (count - 1 - tick) as f32;
        for ((&link, particle), rotation) in work
            .links
            .iter()
            .zip(&mut history.particles)
            .zip(&mut work.rotations)
        {
            let anchor = parent.transform_point3(link.local.translation);
            let (_, target) = link.advance(parent, link.local.rotation);
            let wind = frame
                .wind
                .filter(|_| spring.wind_sensitivity != 0.0)
                .map_or(Vec2::ZERO, |wind| {
                    let world_x = absolute_position[0] + f64::from(anchor.x);
                    let world_z = absolute_position[2] + f64::from(anchor.z);
                    wind.sample([world_x, world_z], time)
                });
            let acceleration = spring.gravity
                + Vec3::new(wind.x, 0.0, wind.y) * spring.wind_sensitivity
                + (target - particle.current) * spring.stiffness.max(0.0);
            let (next_parent, tip, output) =
                integrator.advance(parent, link, particle, acceleration, &work.colliders)?;
            *rotation = output;
            if dt > 0.0 || reset {
                particle.previous = if reset { tip } else { particle.current };
            }
            particle.current = tip;
            parent = next_parent;
        }
        integrator.inertia = (-spring.drag.max(0.0) * dt).exp();
    }
    if dt > 0.0 {
        history.step = dt;
    }
    Some(())
}

struct Integrator {
    dt: f32,
    inertia: f32,
    collider_radius: f32,
    limit: f32,
}

impl Integrator {
    fn advance(
        &self,
        parent: Affine3A,
        link: BoneLink,
        particle: &Particle,
        acceleration: Vec3,
        colliders: &[Collider],
    ) -> Option<(Affine3A, Vec3, Quat)> {
        if !math::invertible(parent) {
            return None;
        }
        let rest = link.base_vector();
        let length = rest.length();
        let mut rotation = link.local.rotation;
        if let Some(rest) = rest.try_normalize() {
            let inverse = parent.as_daffine3().matrix3.inverse();
            let anchor = parent.transform_point3(link.local.translation);
            let candidate = if self.dt > 0.0 {
                particle.current
                    + (particle.current - particle.previous) * self.inertia
                    + acceleration * (self.dt * self.dt)
            } else {
                particle.current
            };
            let direction = (inverse * (candidate - anchor).as_dvec3())
                .as_vec3()
                .normalize_or(rest);
            let direction = cone_direction(rest, direction, self.limit);
            let reach = ContactReach {
                anchor,
                axes: Mat3::from(parent.matrix3) * length,
                rest,
                limit: self.limit,
                radius: self.collider_radius,
            };
            let direction = reach.resolve(direction, colliders);
            rotation = link.aim(direction, self.limit);
        }
        let (next, tip) = link.advance(parent, rotation);
        tip.is_finite().then_some((next, tip, rotation))
    }
}

#[cfg(test)]
#[path = "../../tests/unit/pose/spring_allocations.rs"]
mod tests;
