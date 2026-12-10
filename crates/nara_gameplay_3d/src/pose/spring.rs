use std::{
    collections::BTreeSet,
    f32::consts::{FRAC_PI_2, PI, TAU},
};

use nara_app::{SpatialDiscontinuity, VirtualTime};
use nara_core::{Affine3A, Mat3, Quat, Vec2, Vec3};
use nara_ecs::{
    Component, Entity, Local, World,
    bevy_ecs::{entity::EntityHashMap, lifecycle::RemovedComponentReader, query::QueryState},
};
use nara_reflect::Schema;
use nara_render_data::{PoseEntity3d, WorldWind3d, WorldWindState3d};
use nara_scene::spatial::{ChildOf, GlobalTransform3d, Transform3d};

use super::{
    PoseState,
    chain::{BoneLink, cone_direction, perpendicular},
    hierarchy_into, math, set_rotation,
    socket::{self, SocketPoses},
};

/// World-space Verlet secondary motion layered over the post-IK pose.
#[derive(Component, Clone, Debug, PartialEq, Schema)]
#[schema(
    id = "nara.SpringBone3d",
    version = 1,
    group = "Gameplay",
    default,
    authoring_initial
)]
pub struct SpringBone3d {
    /// Ordered joints from root through the endpoint. The endpoint is not rotated.
    pub joints: Vec<PoseEntity3d>,
    /// Collision partners. An empty list uses every active spring collider.
    pub colliders: Vec<PoseEntity3d>,
    /// Return-to-pose stiffness, in inverse seconds squared.
    pub stiffness: f32,
    /// Velocity damping rate, in inverse seconds.
    pub drag: f32,
    pub gravity: Vec3,
    /// Collision radius of each simulated link endpoint, in world units.
    pub radius: f32,
    /// Converts sampled wind speed to world-space acceleration.
    pub wind_sensitivity: f32,
    /// Maximum local swing away from the incoming animation and IK pose, in radians.
    pub max_angle: f32,
    /// Reset the simulation after the animated root or an endpoint jumps this many world units.
    pub teleport_distance: f32,
    pub enabled: bool,
}

impl SpringBone3d {
    #[must_use]
    pub fn new(joints: impl IntoIterator<Item = Entity>) -> Self {
        Self {
            joints: joints.into_iter().map(Into::into).collect(),
            ..Self::default()
        }
    }
}

impl Default for SpringBone3d {
    fn default() -> Self {
        Self {
            joints: Vec::new(),
            colliders: Vec::new(),
            stiffness: 45.0,
            drag: 8.0,
            gravity: Vec3::new(0.0, -9.81, 0.0),
            radius: 0.02,
            wind_sensitivity: 0.0,
            max_angle: FRAC_PI_2,
            teleport_distance: 2.0,
            enabled: true,
        }
    }
}

/// A solid shape in the collider entity's local space. Parent scale and shear expand the
/// radius conservatively. Colliders are sampled from the animated pose before springs run.
#[derive(Component, Clone, Copy, Debug, PartialEq, Schema)]
#[schema(id = "nara.SpringCollider3d", version = 1, group = "Gameplay")]
#[require(Transform3d)]
pub enum SpringCollider3d {
    #[schema(discriminant = 0)]
    Sphere { offset: Vec3, radius: f32 },
    #[schema(discriminant = 1)]
    Capsule { start: Vec3, end: Vec3, radius: f32 },
}

#[derive(Clone, Copy)]
struct Collider {
    origin: Vec3,
    start: Vec3,
    end: Vec3,
    radius: f32,
}

impl Collider {
    fn from_world(shape: SpringCollider3d, global: &GlobalTransform3d) -> Option<Self> {
        let (start, end, radius) = match shape {
            SpringCollider3d::Sphere { offset, radius } => (offset, offset, radius),
            SpringCollider3d::Capsule { start, end, radius } => (start, end, radius),
        };
        let affine = global.affine();
        let origin = global.translation();
        let start = affine.transform_vector3(start);
        let end = affine.transform_vector3(end);
        let radius = (f64::from(radius) * math::maximum_stretch(affine.matrix3.into())) as f32;
        (origin.is_finite()
            && start.is_finite()
            && end.is_finite()
            && radius.is_finite()
            && radius > 0.0)
            .then_some(Self {
                origin,
                start,
                end,
                radius,
            })
    }

    fn clearance(self, tip: Vec3, radius: f32) -> f32 {
        let tip = tip - self.origin;
        let segment = self.end - self.start;
        let fraction = segment.try_normalize().map_or(0.0, |axis| {
            ((tip - self.start).dot(axis) / segment.length()).clamp(0.0, 1.0)
        });
        tip.distance(self.start + segment * fraction) - (self.radius + radius)
    }
}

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
    colliders: Vec<(Entity, Collider)>,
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
    wind: Option<WorldWind3d>,
    colliders: &'a [(Entity, Collider)],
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
    work.colliders.extend(
        colliders.iter(world).filter_map(|(entity, shape, pose)| {
            Some((entity, Collider::from_world(*shape, pose)?))
        }),
    );
    work.colliders.sort_unstable_by_key(|(entity, _)| *entity);
    let time = world
        .get_resource::<VirtualTime>()
        .copied()
        .unwrap_or_default();
    let frame = Frame {
        // Subdivide large render steps and bound catch-up after a hitch for this presentation pass.
        dt: time.delta_seconds().min(1.0 / 15.0),
        time: time.elapsed_seconds() as f32,
        wind: WorldWind3d::select(wind.iter(world)).or_else(|| {
            world
                .get_resource::<WorldWindState3d>()
                .map(|state| state.0)
        }),
        colliders: &work.colliders,
    };

    world.resource_scope(|world, mut state: nara_ecs::Mut<PoseState>| {
        for &(_, owner) in &work.owners {
            let Some(spring) = world.get::<SpringBone3d>(owner) else {
                continue;
            };
            if simulate(
                world,
                owner,
                spring,
                frame,
                &state.socket_poses,
                work.history.entry(owner).or_default(),
                &mut work.chain,
            )
            .is_none()
            {
                work.history.remove(&owner);
                continue;
            }
            for (&link, &rotation) in work.chain.links.iter().zip(&work.chain.rotations) {
                let base = link.local.rotation;
                state.springs_changed |= base != rotation;
                state.remember_rotation(link.entity, base, rotation);
                set_rotation(world, link.entity, rotation);
            }
        }
    });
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
    let root_translation = world.get::<Transform3d>(root)?.translation.as_dvec3();
    let position = parent.transform_point3(root_translation);
    parent.translation = Vec3::ZERO.as_dvec3();
    let parent = parent.as_affine3a();
    if !math::invertible(parent) || !position.is_finite() {
        return None;
    }
    let anchor = Anchor {
        parent: world.get::<ChildOf>(root).map(ChildOf::parent),
        generation: work
            .path
            .iter()
            .filter_map(|&entity| world.get::<SpatialDiscontinuity>(entity))
            .fold(0, |stamp, marker| stamp.wrapping_add(marker.generation())),
        position: position.to_array(),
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
    work.colliders.clear();
    if spring.colliders.is_empty() {
        work.colliders
            .extend(frame.colliders.iter().map(|&(_, collider)| collider));
    } else {
        for reference in &spring.colliders {
            if let Some(entity) = reference.resolve(world, owner)
                && let Ok(index) = frame
                    .colliders
                    .binary_search_by_key(&entity, |&(entity, _)| entity)
            {
                work.colliders.push(frame.colliders[index].1);
            }
        }
    }
    for collider in &mut work.colliders {
        collider.origin = (collider.origin.as_dvec3() - position).as_vec3();
    }

    let threshold = spring.teleport_distance.max(0.0);
    let frame_shift = history.anchor.map_or(Vec3::ZERO, |previous| {
        let [x, y, z] = previous.position;
        Vec3::new(
            (x - position.x) as f32,
            (y - position.y) as f32,
            (z - position.z) as f32,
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
                    let world_anchor = (position + anchor.as_dvec3()).as_vec3();
                    wind.sample_wind(Vec2::new(world_anchor.x, world_anchor.z), time)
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
