use std::f32::consts::PI;

use nara_app::{App, CoreStage, FixedTime, PluginError};
use nara_core::{Mat3, Quat, Vec3};
use nara_ecs::{
    Entity, Has, SystemParam, bevy_ecs,
    prelude::{Commands, IntoScheduleConfigs, Local, Query, Res},
    resource_exists,
};
use nara_physics3d::{
    BodyMassInput3d, BodyMassProperties3d, Collider3d, ColliderMass3d, ColliderOffset3d,
    CompoundCollider3d, LockedAxes3d, MassProperties3d, PhysicsPose3d, PhysicsWorld3d, RigidBody3d,
    StepForce3d, Teleport3d, Velocity3d,
};
use nara_render_data_3d::{BuoyancyModel3d, HydrostaticHull3d, WaterSample3d, WaterSurfaceQuery};
use nara_scene::{
    WorldOriginOffset3d,
    spatial::{GlobalTransform, SpatialFixedSet, Transform},
};

use crate::{HydrologyField3d, WORLD_3D_SIMULATION_PLUGIN_ID, WaterFloater3d};

const MIN_DRAG_AREA: f32 = 1.0e-9;
const MIN_DRAG_WEIGHT: f32 = 1.0e-9;
const MAX_ICE_ACCEL_G_MULT: f32 = 4.0;
const ICE_BLEND_START: f32 = 0.04;
const ICE_BLEND_SPAN: f32 = 0.08; // Centered at WaterSample3d::SOLID_ICE_THICKNESS (0.08).
const WET_EDGE_BISECT_STEPS: usize = 8;

pub(crate) fn install(app: &mut App) -> Result<(), PluginError> {
    app.register_required_components::<WaterFloater3d, Velocity3d>(WORLD_3D_SIMULATION_PLUGIN_ID)?;
    app.register_required_components::<WaterFloater3d, StepForce3d>(WORLD_3D_SIMULATION_PLUGIN_ID)?;
    app.add_systems(
        CoreStage::FixedUpdate,
        apply_water_forces
            .in_set(SpatialFixedSet::ApplyWaterForces)
            .run_if(resource_exists::<PhysicsWorld3d>),
    )?;
    Ok(())
}

#[derive(nara_ecs::bevy_ecs::query::QueryData)]
#[query_data(mutable)]
struct FloaterBody {
    entity: Entity,
    floater: &'static WaterFloater3d,
    local_transform: &'static Transform,
    transform: &'static GlobalTransform,
    body: &'static RigidBody3d,
    velocity: &'static Velocity3d,
    mass: Option<&'static MassProperties3d>,
    collider: Option<&'static Collider3d>,
    compound: Option<&'static CompoundCollider3d>,
    collider_offset: Option<&'static ColliderOffset3d>,
    locked_axes: Option<&'static LockedAxes3d>,
    teleport: Has<Teleport3d>,
    step_force: Option<&'static mut StepForce3d>,
}

#[derive(Clone, Copy)]
struct DragElement {
    arm: Vec3,
    area: f32,
    flow: Vec3,
    ice_factor: f32,
    ice_stiffness: f32,
}

#[derive(Clone, Copy)]
struct HullVertexSample {
    /// Vertex position relative to body rigid origin in `f64` (preserves precision at large coordinates).
    rel_body_f64: [f64; 3],
    /// Vertex position relative to body center of mass in `f32`.
    arm_f32: Vec3,
    /// Signed depth below water surface in `f64` (`surface_y - world_y`).
    depth_f64: f64,
    /// Blended water velocity at this vertex.
    flow: Vec3,
    /// Smooth ice support factor in `[0, 1]`.
    ice_factor: f32,
    has_water: bool,
}

#[derive(Clone, Copy)]
struct SubmergedTri {
    /// Triangle vertices relative to body center of mass.
    a: Vec3,
    b: Vec3,
    c: Vec3,
    d0: f32,
    d1: f32,
    d2: f32,
    flow: Vec3,
    ice_factor: f32,
}

/// Reusable per-tick scratch buffers so buoyancy integration performs zero heap allocations
/// during steady-state simulation.
#[derive(Default)]
struct BuoyancyScratch {
    drag_elements: Vec<DragElement>,
    hull_vertices: Vec<HullVertexSample>,
    hull_tris: Vec<SubmergedTri>,
}

struct BuoyancyContext<'a> {
    coords: crate::coordinates::WorldCoordResolver,
    field: &'a HydrologyField3d,
    rigid_pose: PhysicsPose3d,
    body_pos_f64: [f64; 3],
    com_rel_body_f64: [f64; 3],
    mass_props: BodyMassProperties3d,
    rho: f32,
    gravity: f32,
    lin_drag: f32,
    quad_drag: f32,
    ang_drag: f32,
    dt: f32,
}

impl BuoyancyContext<'_> {
    fn world_from_rel_body(&self, rel: [f64; 3]) -> [f64; 3] {
        [
            self.coords.offset[0] + self.body_pos_f64[0] + rel[0],
            self.coords.offset[1] + self.body_pos_f64[1] + rel[1],
            self.coords.offset[2] + self.body_pos_f64[2] + rel[2],
        ]
    }

    fn arm_from_rel_body(&self, rel: [f64; 3]) -> Vec3 {
        Vec3::new(
            (rel[0] - self.com_rel_body_f64[0]) as f32,
            (rel[1] - self.com_rel_body_f64[1]) as f32,
            (rel[2] - self.com_rel_body_f64[2]) as f32,
        )
    }

    fn make_hull_vertex(&self, rel_body_f64: [f64; 3], sample: WaterSample3d) -> HullVertexSample {
        let world_pos = self.world_from_rel_body(rel_body_f64);
        let ice_factor = ice_support_factor(sample.ice_thickness);
        HullVertexSample {
            rel_body_f64,
            arm_f32: self.arm_from_rel_body(rel_body_f64),
            depth_f64: sample.surface_y - world_pos[1],
            flow: sample.velocity * (1.0 - ice_factor),
            ice_factor,
            has_water: true,
        }
    }
}

/// Smooth C¹ ramp across `WaterSample3d::SOLID_ICE_THICKNESS` (`0.04..0.12 m`) so ice support
/// transitions continuously from liquid hydrostatic pressure without a binary force jump.
fn ice_support_factor(ice_thickness: f32) -> f32 {
    if !ice_thickness.is_finite() || ice_thickness <= ICE_BLEND_START {
        return 0.0;
    }
    let t = ((ice_thickness - ICE_BLEND_START) / ICE_BLEND_SPAN).clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

/// Stability-bounded ice crust normal support force with a dedicated single-step acceleration cap
/// so deep sudden immersion into ice never creates an unphysical impulse spike.
fn bounded_ice_support(
    pen: f32,
    w_ice: f32,
    inv_m_y: f32,
    gravity: f32,
    dt: f32,
    fallback_full_force: f32,
) -> (f32, f32) {
    if pen <= 0.0 || !pen.is_finite() || w_ice <= 0.0 {
        return (0.0, 0.0);
    }
    let k_ice = if inv_m_y > 0.0 {
        0.25 * w_ice / (dt * dt * inv_m_y)
    } else {
        fallback_full_force / 0.035
    };
    let max_force = if inv_m_y > 0.0 {
        (w_ice / inv_m_y) * (MAX_ICE_ACCEL_G_MULT * gravity.max(9.81))
    } else {
        fallback_full_force
    };
    ((k_ice * pen).min(max_force), k_ice)
}

/// Exact 1-step implicit drag gain for `dv/dt = -k * inv_m * v`:
/// `gain = 1 / (1 / raw_rate + dt * inv_m_elem)`.
/// Strictly bounds `|F * dt * inv_m_elem| < |v|` for any stiffness, mass, or timestep.
fn bounded_drag_gain(raw_rate: f32, inv_m_elem: f32, dt: f32) -> f32 {
    if !raw_rate.is_finite() || raw_rate <= 0.0 {
        return 0.0;
    }
    let denom = raw_rate.recip() + dt.max(0.0) * inv_m_elem.max(0.0);
    if denom.is_finite() && denom > 0.0 {
        denom.recip()
    } else {
        0.0
    }
}

fn directional_inv_mass_coupling(mass: &BodyMassProperties3d, arm: Vec3, a: Vec3, b: Vec3) -> f32 {
    let lin = a.dot(mass.effective_inv_mass * b);
    let ra = arm.cross(a);
    let rb = arm.cross(b);
    let ang = ra.dot(mass.effective_world_inv_inertia * rb);
    lin + ang
}

fn point_effective_inv_mass(mass: &BodyMassProperties3d, arm: Vec3, dir: Vec3) -> f32 {
    directional_inv_mass_coupling(mass, arm, dir, dir).max(0.0)
}

fn unit_quat(q: Quat) -> Quat {
    if q.is_finite() && q.length_squared() > 1.0e-12 {
        q.normalize()
    } else {
        Quat::IDENTITY
    }
}

fn resolve_rigid_pose(hull: &FloaterBodyItem<'_, '_>, physics: &PhysicsWorld3d) -> PhysicsPose3d {
    if hull.teleport {
        return PhysicsPose3d::new(
            hull.local_transform.translation,
            unit_quat(hull.local_transform.rotation),
        );
    }
    if let Some(committed) = physics.body_pose(hull.entity) {
        return committed;
    }
    if hull.local_transform.translation.is_finite() && hull.local_transform.rotation.is_finite() {
        PhysicsPose3d::new(
            hull.local_transform.translation,
            unit_quat(hull.local_transform.rotation),
        )
    } else {
        PhysicsPose3d::new(
            hull.transform.translation(),
            unit_quat(hull.transform.rotation()),
        )
    }
}

/// Fallback mass properties used only when a dynamic floater has neither a `Collider3d` nor a
/// `CompoundCollider3d` attached yet (e.g. awaiting async collider hydration).
fn fallback_uncollided_mass_properties(
    hull: &FloaterBodyItem<'_, '_>,
    rigid_pose: PhysicsPose3d,
) -> BodyMassProperties3d {
    let local_com = hull
        .mass
        .and_then(|m| m.center_of_mass)
        .filter(|c| c.is_finite())
        .unwrap_or(Vec3::ZERO);
    let center_of_mass = rigid_pose.translation + rigid_pose.rotation * local_com;
    let mass = match hull.mass.map(|m| m.mass) {
        Some(ColliderMass3d::Mass(m) | ColliderMass3d::Density(m)) if m.is_finite() && m > 0.0 => m,
        _ => 1.0,
    };
    let inv_m = mass.recip();
    let locks = hull.locked_axes.copied().unwrap_or_default();
    let effective_inv_mass = Vec3::new(
        if locks.lock_translation_x { 0.0 } else { inv_m },
        if locks.lock_translation_y { 0.0 } else { inv_m },
        if locks.lock_translation_z { 0.0 } else { inv_m },
    );
    let inv_i = (0.4 * mass).recip();
    let effective_world_inv_inertia = Mat3::from_diagonal(Vec3::new(
        if locks.lock_rotation_x { 0.0 } else { inv_i },
        if locks.lock_rotation_y { 0.0 } else { inv_i },
        if locks.lock_rotation_z { 0.0 } else { inv_i },
    ));
    BodyMassProperties3d {
        mass,
        effective_inv_mass,
        effective_world_inv_inertia,
        center_of_mass,
    }
}

#[derive(SystemParam)]
struct BuoyancyEnv<'w> {
    fixed_time: Res<'w, FixedTime>,
    physics: Res<'w, PhysicsWorld3d>,
    field: Res<'w, HydrologyField3d>,
    origin: Option<Res<'w, WorldOriginOffset3d>>,
}

fn apply_water_forces(
    mut commands: Commands,
    env: BuoyancyEnv<'_>,
    mut hulls: Query<FloaterBody>,
    mut roots: nara_scene::SpatialRoots,
    mut scratch: Local<BuoyancyScratch>,
) {
    let dt = env.fixed_time.delta().as_secs_f32();
    if !dt.is_finite() || dt <= 0.0 {
        return;
    }
    let gravity = (-env.physics.gravity().y).max(0.0);
    if !gravity.is_finite() {
        return;
    }
    let origin = env.origin.as_deref().copied().unwrap_or_default();

    for hull in &mut hulls {
        let floater = hull.floater;
        if !floater.enabled || *hull.body != RigidBody3d::Dynamic {
            continue;
        }
        let rho = positive(floater.fluid_density);
        if rho <= 0.0 {
            continue;
        }
        let rigid_pose = resolve_rigid_pose(&hull, &env.physics);
        if !rigid_pose.translation.is_finite() || !rigid_pose.rotation.is_finite() {
            continue;
        }
        // Compute current-step mass properties directly from current ECS inputs (matching both
        // Rapier and Baryx on Tick 0 and on same-step mass/collider/offset/compound/Teleport3d
        // edits before Physics3dSet::Step commits them).
        let mass_props = env
            .physics
            .compute_body_mass_properties(BodyMassInput3d {
                body: *hull.body,
                pose: rigid_pose,
                collider: hull.collider,
                compound: hull.compound,
                collider_offset: hull.collider_offset.copied(),
                mass: hull.mass.copied(),
                locked_axes: hull.locked_axes.copied(),
            })
            .or_else(|| {
                env.physics
                    .body_mass_properties(hull.entity)
                    .filter(|props| props.mass > 0.0 && props.center_of_mass.is_finite())
            })
            .unwrap_or_else(|| fallback_uncollided_mass_properties(&hull, rigid_pose));

        let body_pos_f64 = rigid_pose.translation.as_dvec3().to_array();
        let com_rel_body_f64 = (mass_props.center_of_mass - rigid_pose.translation)
            .as_dvec3()
            .to_array();
        let ctx = BuoyancyContext {
            coords: crate::coordinates::WorldCoordResolver::new(
                origin.accumulated_offset,
                roots.is_exempt(hull.entity),
            ),
            field: &env.field,
            rigid_pose,
            body_pos_f64,
            com_rel_body_f64,
            mass_props,
            rho,
            gravity,
            lin_drag: positive(floater.linear_drag),
            quad_drag: positive(floater.quadratic_drag),
            ang_drag: positive(floater.angular_drag),
            dt,
        };

        let (force, torque) = match &floater.model {
            BuoyancyModel3d::PointProbes(probes) => {
                solve_point_probes(probes, &hull, &ctx, &mut scratch)
            }
            BuoyancyModel3d::SpherePontoons(pontoons) => {
                solve_sphere_pontoons(pontoons, &hull, &ctx, &mut scratch)
            }
            BuoyancyModel3d::HydrostaticHull(mesh) => {
                solve_hydrostatic_hull(mesh, &hull, &ctx, &mut scratch)
            }
        };

        if !force.is_finite()
            || !torque.is_finite()
            || (force == Vec3::ZERO && torque == Vec3::ZERO)
        {
            continue;
        }
        if let Some(mut step_force) = hull.step_force {
            step_force.force += force;
            step_force.torque += torque;
        } else {
            commands
                .entity(hull.entity)
                .insert(StepForce3d { force, torque });
        }
    }
}

fn solve_point_probes(
    probes: &[nara_render_data_3d::BuoyancyProbe3d],
    hull: &FloaterBodyItem<'_, '_>,
    ctx: &BuoyancyContext<'_>,
    scratch: &mut BuoyancyScratch,
) -> (Vec3, Vec3) {
    if probes.is_empty() {
        return (Vec3::ZERO, Vec3::ZERO);
    }
    let body_rot_f64 = ctx.rigid_pose.rotation.as_dquat();
    let inv_m_y = ctx.mass_props.effective_inv_mass.y;
    scratch.drag_elements.clear();

    let mut force = Vec3::ZERO;
    let mut torque = Vec3::ZERO;
    let mut total_area = 0.0_f32;
    let mut inertia_scale = 0.0_f32;
    let mut ice_weight_sum = 0.0_f32;

    for probe in probes {
        if !probe.offset.is_finite()
            || positive(probe.volume) <= 0.0
            || positive(probe.draft) <= 0.0
        {
            continue;
        }
        let rel = (body_rot_f64 * probe.offset.as_dvec3()).to_array();
        let world_point = ctx.world_from_rel_body(rel);
        if let Some(sample) = ctx.field.sample_water(world_point)
            && sample.submersion(world_point[1]) > 0.0
        {
            ice_weight_sum += ice_support_factor(sample.ice_thickness);
        }
    }

    for probe in probes {
        let vol = positive(probe.volume);
        let draft = positive(probe.draft);
        if !probe.offset.is_finite() || vol <= 0.0 || draft <= 0.0 {
            continue;
        }
        let rel = (body_rot_f64 * probe.offset.as_dvec3()).to_array();
        let world_point = ctx.world_from_rel_body(rel);
        let Some(sample) = ctx.field.sample_water(world_point) else {
            continue;
        };
        let sub_f64 = sample.submersion(world_point[1]);
        if sub_f64 <= 0.0 {
            continue;
        }
        let ice_factor = ice_support_factor(sample.ice_thickness);
        let clamped_sub = (sub_f64 as f32).min(draft);
        let fraction = (clamped_sub / draft).clamp(0.0, 1.0);
        let arm = ctx.arm_from_rel_body(rel) + Vec3::Y * (0.5 * clamped_sub);
        let area_base = vol / draft;

        let v_sub = vol * fraction;
        let f_liquid = ctx.rho * ctx.gravity * v_sub;
        let (f_ice, k_ice) = if ice_factor > 0.0 && ice_weight_sum > 0.0 {
            let w_ice = ice_factor / ice_weight_sum;
            bounded_ice_support(
                sub_f64 as f32,
                w_ice,
                inv_m_y,
                ctx.gravity,
                ctx.dt,
                ctx.rho * ctx.gravity * vol,
            )
        } else {
            (0.0, 0.0)
        };
        let f_buoy = Vec3::Y * ((1.0 - ice_factor) * f_liquid + ice_factor * f_ice);
        let ice_frac = ((sub_f64 as f32) / draft.min(0.035)).clamp(0.05, 1.0);
        let area = area_base * ((1.0 - ice_factor) * fraction + ice_factor * ice_frac);
        let flow = sample.velocity * (1.0 - ice_factor);
        let eff_mass = (1.0 - ice_factor) * (ctx.rho * v_sub)
            + ice_factor
                * if ice_weight_sum > 0.0 {
                    ctx.mass_props.mass * (ice_factor / ice_weight_sum)
                } else {
                    0.0
                };
        inertia_scale += eff_mass * (arm.length_squared() + area_base / PI);

        force += f_buoy;
        torque += arm.cross(f_buoy);
        if area > MIN_DRAG_AREA {
            total_area += area;
            scratch.drag_elements.push(DragElement {
                arm,
                area,
                flow,
                ice_factor,
                ice_stiffness: k_ice,
            });
        }
    }

    let (drag_f, drag_t) = apply_element_drag(
        &scratch.drag_elements,
        total_area,
        inertia_scale,
        hull.velocity,
        ctx,
    );
    (force + drag_f, torque + drag_t)
}

fn solve_sphere_pontoons(
    pontoons: &[nara_render_data_3d::BuoyancyPontoon3d],
    hull: &FloaterBodyItem<'_, '_>,
    ctx: &BuoyancyContext<'_>,
    scratch: &mut BuoyancyScratch,
) -> (Vec3, Vec3) {
    if pontoons.is_empty() {
        return (Vec3::ZERO, Vec3::ZERO);
    }
    let body_rot_f64 = ctx.rigid_pose.rotation.as_dquat();
    let inv_m_y = ctx.mass_props.effective_inv_mass.y;
    scratch.drag_elements.clear();

    let mut force = Vec3::ZERO;
    let mut torque = Vec3::ZERO;
    let mut total_area = 0.0_f32;
    let mut inertia_scale = 0.0_f32;
    let mut ice_weight_sum = 0.0_f32;

    for pontoon in pontoons {
        let r = positive(pontoon.radius);
        if !pontoon.offset.is_finite() || r <= 0.0 {
            continue;
        }
        let rel = (body_rot_f64 * pontoon.offset.as_dvec3()).to_array();
        let world_center = ctx.world_from_rel_body(rel);
        if let Some(sample) = ctx.field.sample_water(world_center)
            && sample.surface_y > world_center[1] - f64::from(r)
        {
            ice_weight_sum += ice_support_factor(sample.ice_thickness);
        }
    }

    for pontoon in pontoons {
        let r = positive(pontoon.radius);
        if !pontoon.offset.is_finite() || r <= 0.0 {
            continue;
        }
        let rel = (body_rot_f64 * pontoon.offset.as_dvec3()).to_array();
        let world_center = ctx.world_from_rel_body(rel);
        let Some(sample) = ctx.field.sample_water(world_center) else {
            continue;
        };
        let bottom_y = world_center[1] - f64::from(r);
        let pen_f64 = sample.surface_y - bottom_y;
        if pen_f64 <= 0.0 {
            continue;
        }
        let ice_factor = ice_support_factor(sample.ice_thickness);
        let h = pen_f64.clamp(0.0, f64::from(2.0 * r)) as f32;
        let a = (h / r).clamp(0.0, 2.0);
        // Exact spherical cap volume fraction: V_cap / V_sphere = 0.25 * a^2 * (3 - a).
        let fraction = 0.25 * a * a * (3.0 - a);
        // Exact spherical cap centroid offset along +Y with algebraic a^2 cancellation:
        // y_bar = -0.75 * r * (2 - a)^2 / (3 - a), finite down to a -> 0+.
        let two_minus_a = 2.0 - a;
        let centroid_offset_y = -0.75 * r * (two_minus_a * two_minus_a) / (3.0 - a);
        let arm = ctx.arm_from_rel_body(rel) + Vec3::Y * centroid_offset_y;
        let v_full = (4.0 / 3.0) * PI * r * r * r;
        let cross_area = PI * r * r;

        let v_sub = v_full * fraction;
        let f_liquid = ctx.rho * ctx.gravity * v_sub;
        let (f_ice, k_ice) = if ice_factor > 0.0 && ice_weight_sum > 0.0 {
            let w_ice = ice_factor / ice_weight_sum;
            bounded_ice_support(
                pen_f64 as f32,
                w_ice,
                inv_m_y,
                ctx.gravity,
                ctx.dt,
                ctx.rho * ctx.gravity * v_full,
            )
        } else {
            (0.0, 0.0)
        };
        let f_buoy = Vec3::Y * ((1.0 - ice_factor) * f_liquid + ice_factor * f_ice);
        let ice_frac = ((pen_f64 as f32) / r.min(0.035)).clamp(0.05, 1.0);
        // Exact horizontal projected cross-sectional area of a spherical cap of depth `h = a * r`
        // is `pi * r^2 * a * (2 - a)` for `a < 1`, saturating at `pi * r^2` once half-submerged.
        let cap_proj = if a < 1.0 { a * (2.0 - a) } else { 1.0 };
        let area = cross_area * ((1.0 - ice_factor) * cap_proj + ice_factor * ice_frac);
        let flow = sample.velocity * (1.0 - ice_factor);
        let eff_mass = (1.0 - ice_factor) * (ctx.rho * v_sub)
            + ice_factor
                * if ice_weight_sum > 0.0 {
                    ctx.mass_props.mass * (ice_factor / ice_weight_sum)
                } else {
                    0.0
                };
        inertia_scale += eff_mass * (arm.length_squared() + 0.4 * r * r);

        force += f_buoy;
        torque += arm.cross(f_buoy);
        if area > MIN_DRAG_AREA {
            total_area += area;
            scratch.drag_elements.push(DragElement {
                arm,
                area,
                flow,
                ice_factor,
                ice_stiffness: k_ice,
            });
        }
    }

    let (drag_f, drag_t) = apply_element_drag(
        &scratch.drag_elements,
        total_area,
        inertia_scale,
        hull.velocity,
        ctx,
    );
    (force + drag_f, torque + drag_t)
}

fn apply_element_drag(
    elements: &[DragElement],
    total_area: f32,
    inertia_scale: f32,
    velocity: &Velocity3d,
    ctx: &BuoyancyContext<'_>,
) -> (Vec3, Vec3) {
    if elements.is_empty() || total_area <= MIN_DRAG_AREA {
        return (Vec3::ZERO, Vec3::ZERO);
    }
    let mut drag_force = Vec3::ZERO;
    let mut linear_drag_torque = Vec3::ZERO;
    let inv_area = total_area.recip();

    for elem in elements {
        // Strict budget invariant: never floor individual weights upward; skip negligible elements
        // so sum(weight) <= 1.0 even with thousands of barely-touching pontoons.
        let weight = elem.area * inv_area;
        if !weight.is_finite() || weight <= MIN_DRAG_WEIGHT {
            continue;
        }
        let v_rel = velocity.linear + velocity.angular.cross(elem.arm) - elem.flow;
        let speed = v_rel.length();
        if !speed.is_finite() || speed <= 1.0e-6 {
            continue;
        }
        let dir = v_rel / speed;
        let liquid_rate = ctx.rho * elem.area * (ctx.lin_drag + 0.5 * ctx.quad_drag * speed);
        let raw_rate = if elem.ice_factor > 0.0 {
            let inv_m_y = ctx.mass_props.effective_inv_mass.y;
            let crit_c = if inv_m_y > 0.0 && elem.ice_stiffness > 0.0 {
                2.0 * (elem.ice_stiffness * weight / inv_m_y).sqrt()
            } else {
                0.0
            };
            let ice_rate = crit_c
                .max(ctx.rho * elem.area * (ctx.lin_drag.max(1.0) + 0.5 * ctx.quad_drag * speed));
            (1.0 - elem.ice_factor) * liquid_rate + elem.ice_factor * ice_rate
        } else {
            liquid_rate
        };
        let point_inv_m = point_effective_inv_mass(&ctx.mass_props, elem.arm, dir);
        let gain = bounded_drag_gain(raw_rate, point_inv_m / weight, ctx.dt);
        let f_drag = -v_rel * gain;
        drag_force += f_drag;
        linear_drag_torque += elem.arm.cross(f_drag);
    }

    let ang_torque = bounded_angular_drag(
        velocity.angular,
        linear_drag_torque,
        &ctx.mass_props,
        ctx.ang_drag * inertia_scale,
        ctx.dt,
    );
    (drag_force, linear_drag_torque + ang_torque)
}

fn bounded_angular_drag(
    omega: Vec3,
    linear_drag_torque: Vec3,
    mass_props: &BodyMassProperties3d,
    raw_ang_rate: f32,
    dt: f32,
) -> Vec3 {
    if raw_ang_rate <= 0.0 || !raw_ang_rate.is_finite() {
        return Vec3::ZERO;
    }
    // Account for angular damping already contributed by off-center linear drag so combined
    // torque cannot overshoot past zero angular velocity.
    let omega_remaining =
        omega + dt * (mass_props.effective_world_inv_inertia * linear_drag_torque);
    let speed = omega_remaining.length();
    if !speed.is_finite() || speed <= 1.0e-6 || omega_remaining.dot(omega) <= 0.0 {
        return Vec3::ZERO;
    }
    let dir = omega_remaining / speed;
    let inv_i = (mass_props.effective_world_inv_inertia * dir)
        .length()
        .max(0.0);
    let gain = bounded_drag_gain(raw_ang_rate, inv_i, dt);
    -omega_remaining * gain
}

fn clip_wet_edge(
    wet: &HullVertexSample,
    dry: &HullVertexSample,
    ctx: &BuoyancyContext<'_>,
) -> HullVertexSample {
    let mut lo = 0.0_f64;
    let mut hi = 1.0_f64;
    let mut best = *wet;
    for _ in 0..WET_EDGE_BISECT_STEPS {
        let mid = 0.5 * (lo + hi);
        let rel = [
            wet.rel_body_f64[0] + (dry.rel_body_f64[0] - wet.rel_body_f64[0]) * mid,
            wet.rel_body_f64[1] + (dry.rel_body_f64[1] - wet.rel_body_f64[1]) * mid,
            wet.rel_body_f64[2] + (dry.rel_body_f64[2] - wet.rel_body_f64[2]) * mid,
        ];
        let world_pos = ctx.world_from_rel_body(rel);
        if let Some(sample) = ctx.field.sample_water(world_pos) {
            lo = mid;
            best = ctx.make_hull_vertex(rel, sample);
        } else {
            hi = mid;
        }
    }
    best
}

fn clip_wet_triangle_against_waterline(
    v0: HullVertexSample,
    v1: HullVertexSample,
    v2: HullVertexSample,
    base_depth_f64: f64,
    out: &mut Vec<SubmergedTri>,
    total_area: &mut f32,
    ice_proj_area: &mut f32,
) {
    let s0 = v0.depth_f64 > 0.0;
    let s1 = v1.depth_f64 > 0.0;
    let s2 = v2.depth_f64 > 0.0;
    let sub_count = usize::from(s0) + usize::from(s1) + usize::from(s2);
    if sub_count == 0 {
        return;
    }
    let d0 = (v0.depth_f64 - base_depth_f64) as f32;
    let d1 = (v1.depth_f64 - base_depth_f64) as f32;
    let d2 = (v2.depth_f64 - base_depth_f64) as f32;

    let mut push_tri =
        |a: Vec3, b: Vec3, c: Vec3, da: f32, db: f32, dc: f32, flow: Vec3, ice_factor: f32| {
            let n = 0.5 * (b - a).cross(c - a);
            let area = n.length();
            if area <= 1.0e-12 || !area.is_finite() {
                return;
            }
            if area > MIN_DRAG_AREA {
                *total_area += area;
            }
            if ice_factor > 0.0 && n.y < 0.0 {
                *ice_proj_area += -n.y * ice_factor;
            }
            out.push(SubmergedTri {
                a,
                b,
                c,
                d0: da.max(0.0),
                d1: db.max(0.0),
                d2: dc.max(0.0),
                flow,
                ice_factor,
            });
        };

    match sub_count {
        3 => {
            push_tri(
                v0.arm_f32,
                v1.arm_f32,
                v2.arm_f32,
                d0,
                d1,
                d2,
                (v0.flow + v1.flow + v2.flow) / 3.0,
                (v0.ice_factor + v1.ice_factor + v2.ice_factor) / 3.0,
            );
        }
        1 => {
            // Cyclic rotation preserving outward CCW winding so `a` is submerged.
            let (a, b, c, da, db, dc) = if s0 {
                (v0, v1, v2, d0, d1, d2)
            } else if s1 {
                (v1, v2, v0, d1, d2, d0)
            } else {
                (v2, v0, v1, d2, d0, d1)
            };
            let t_ab = (da / (da - db)).clamp(0.0, 1.0);
            let t_ac = (da / (da - dc)).clamp(0.0, 1.0);
            let p_ab = a.arm_f32.lerp(b.arm_f32, t_ab);
            let p_ac = a.arm_f32.lerp(c.arm_f32, t_ac);
            let flow_ab = a.flow.lerp(b.flow, t_ab);
            let flow_ac = a.flow.lerp(c.flow, t_ac);
            let ice_ab = a.ice_factor + (b.ice_factor - a.ice_factor) * t_ab;
            let ice_ac = a.ice_factor + (c.ice_factor - a.ice_factor) * t_ac;
            push_tri(
                a.arm_f32,
                p_ab,
                p_ac,
                da,
                0.0,
                0.0,
                (a.flow + flow_ab + flow_ac) / 3.0,
                (a.ice_factor + ice_ab + ice_ac) / 3.0,
            );
        }
        2 => {
            // Cyclic rotation preserving outward CCW winding so `a` is above water.
            let (a, b, c, da, db, dc) = if !s0 {
                (v0, v1, v2, d0, d1, d2)
            } else if !s1 {
                (v1, v2, v0, d1, d2, d0)
            } else {
                (v2, v0, v1, d2, d0, d1)
            };
            let u_ab = (-da / (db - da)).clamp(0.0, 1.0);
            let u_ac = (-da / (dc - da)).clamp(0.0, 1.0);
            let p_ab = a.arm_f32.lerp(b.arm_f32, u_ab);
            let p_ac = a.arm_f32.lerp(c.arm_f32, u_ac);
            let flow_ab = a.flow.lerp(b.flow, u_ab);
            let flow_ac = a.flow.lerp(c.flow, u_ac);
            let ice_ab = a.ice_factor + (b.ice_factor - a.ice_factor) * u_ab;
            let ice_ac = a.ice_factor + (c.ice_factor - a.ice_factor) * u_ac;
            // Submerged CCW quad (p_ab, b, c, p_ac) split into two CCW triangles.
            push_tri(
                p_ab,
                b.arm_f32,
                c.arm_f32,
                0.0,
                db,
                dc,
                (flow_ab + b.flow + c.flow) / 3.0,
                (ice_ab + b.ice_factor + c.ice_factor) / 3.0,
            );
            push_tri(
                p_ab,
                c.arm_f32,
                p_ac,
                0.0,
                dc,
                0.0,
                (flow_ab + c.flow + flow_ac) / 3.0,
                (ice_ab + c.ice_factor + ice_ac) / 3.0,
            );
        }
        _ => unreachable!(),
    }
}

fn solve_hydrostatic_hull(
    hull_mesh: &HydrostaticHull3d,
    hull: &FloaterBodyItem<'_, '_>,
    ctx: &BuoyancyContext<'_>,
    scratch: &mut BuoyancyScratch,
) -> (Vec3, Vec3) {
    if hull_mesh.vertices.len() < 4 || hull_mesh.triangles.len() < 4 {
        return (Vec3::ZERO, Vec3::ZERO);
    }
    let body_rot_f64 = ctx.rigid_pose.rotation.as_dquat();
    let inv_m_y = ctx.mass_props.effective_inv_mass.y;

    scratch.hull_vertices.clear();
    scratch.hull_tris.clear();

    // Single-pass welded vertex sampling in f64 body-relative coordinates so thin or rotated
    // hulls retain full precision even at y = -10,000 m and 10,000 km world offsets.
    let mut all_liquid_submerged = true;
    let mut min_depth_f64 = f64::INFINITY;
    for &v_local in &hull_mesh.vertices {
        let rel = (body_rot_f64 * v_local.as_dvec3()).to_array();
        let world_pos = ctx.world_from_rel_body(rel);
        if let Some(sample) = ctx.field.sample_water(world_pos) {
            let vertex = ctx.make_hull_vertex(rel, sample);
            if vertex.depth_f64 <= 0.0 || vertex.ice_factor > 0.0 {
                all_liquid_submerged = false;
            } else if vertex.depth_f64 < min_depth_f64 {
                min_depth_f64 = vertex.depth_f64;
            }
            scratch.hull_vertices.push(vertex);
        } else {
            all_liquid_submerged = false;
            scratch.hull_vertices.push(HullVertexSample {
                rel_body_f64: rel,
                arm_f32: ctx.arm_from_rel_body(rel),
                depth_f64: f64::NEG_INFINITY,
                flow: Vec3::ZERO,
                ice_factor: 0.0,
                has_water: false,
            });
        }
    }

    // For a fully submerged closed hull in liquid water, any constant ambient pressure
    // rho * g * min_depth integrates to identically zero force and torque. Subtracting
    // min_depth in f64 before casting to f32 eliminates catastrophic cancellation.
    let base_depth_f64 = if all_liquid_submerged && min_depth_f64.is_finite() && min_depth_f64 > 0.0
    {
        min_depth_f64
    } else {
        0.0
    };

    let mut total_area = 0.0_f32;
    let mut ice_proj_area = 0.0_f32;
    for tri in &hull_mesh.triangles {
        let (Some(&v0), Some(&v1), Some(&v2)) = (
            scratch.hull_vertices.get(tri.x as usize),
            scratch.hull_vertices.get(tri.y as usize),
            scratch.hull_vertices.get(tri.z as usize),
        ) else {
            continue;
        };
        let wet_count =
            usize::from(v0.has_water) + usize::from(v1.has_water) + usize::from(v2.has_water);
        match wet_count {
            0 => continue,
            3 => {
                clip_wet_triangle_against_waterline(
                    v0,
                    v1,
                    v2,
                    base_depth_f64,
                    &mut scratch.hull_tris,
                    &mut total_area,
                    &mut ice_proj_area,
                );
            }
            1 => {
                // Clip triangle along both wet->dry edges against bank / finite-pond / exclusion boundary.
                let (a, b, c) = if v0.has_water {
                    (v0, v1, v2)
                } else if v1.has_water {
                    (v1, v2, v0)
                } else {
                    (v2, v0, v1)
                };
                let e_ab = clip_wet_edge(&a, &b, ctx);
                let e_ac = clip_wet_edge(&a, &c, ctx);
                clip_wet_triangle_against_waterline(
                    a,
                    e_ab,
                    e_ac,
                    base_depth_f64,
                    &mut scratch.hull_tris,
                    &mut total_area,
                    &mut ice_proj_area,
                );
            }
            2 => {
                // Clip quad along both wet->dry edges into two wet CCW triangles.
                let (a, b, c) = if !v0.has_water {
                    (v0, v1, v2)
                } else if !v1.has_water {
                    (v1, v2, v0)
                } else {
                    (v2, v0, v1)
                };
                let e_ba = clip_wet_edge(&b, &a, ctx);
                let e_ca = clip_wet_edge(&c, &a, ctx);
                clip_wet_triangle_against_waterline(
                    e_ba,
                    b,
                    c,
                    base_depth_f64,
                    &mut scratch.hull_tris,
                    &mut total_area,
                    &mut ice_proj_area,
                );
                clip_wet_triangle_against_waterline(
                    e_ba,
                    c,
                    e_ca,
                    base_depth_f64,
                    &mut scratch.hull_tris,
                    &mut total_area,
                    &mut ice_proj_area,
                );
            }
            _ => unreachable!(),
        }
    }

    if scratch.hull_tris.is_empty() {
        return (Vec3::ZERO, Vec3::ZERO);
    }

    let mut buoyancy_force = Vec3::ZERO;
    let mut buoyancy_torque = Vec3::ZERO;
    let mut drag_force = Vec3::ZERO;
    let mut linear_drag_torque = Vec3::ZERO;
    let mut weighted_arm_sq = 0.0_f32;
    let inv_total_area = if total_area > MIN_DRAG_AREA {
        total_area.recip()
    } else {
        0.0
    };
    let inv_ice_proj = if ice_proj_area > 1.0e-12 {
        ice_proj_area.recip()
    } else {
        0.0
    };

    for tri in &scratch.hull_tris {
        let area_normal = 0.5 * (tri.b - tri.a).cross(tri.c - tri.a);
        let area = area_normal.length();
        if area <= 1.0e-12 || !area.is_finite() {
            continue;
        }
        let unit_n = area_normal / area;
        let d_sum = tri.d0 + tri.d1 + tri.d2;
        let arm_c = (tri.a + tri.b + tri.c) / 3.0;
        let arm_cp = if d_sum > 1.0e-12 {
            ((d_sum + tri.d0) * tri.a + (d_sum + tri.d1) * tri.b + (d_sum + tri.d2) * tri.c)
                / (4.0 * d_sum)
        } else {
            arm_c
        };

        // Smoothly blended liquid hydrostatic pressure + bounded solid-ice support.
        // Partially iced triangles keep their (1 - ice_factor) liquid normal/lateral pressure.
        if d_sum > 0.0 {
            let liquid_weight = 1.0 - tri.ice_factor;
            if liquid_weight > 0.0 {
                let f_liquid =
                    -area_normal * (ctx.rho * ctx.gravity * (d_sum / 3.0) * liquid_weight);
                buoyancy_force += f_liquid;
                buoyancy_torque += arm_cp.cross(f_liquid);
            }
            if tri.ice_factor > 0.0 && area_normal.y < 0.0 && inv_ice_proj > 0.0 {
                let d_mean = d_sum / 3.0;
                let w_ice = (-area_normal.y * tri.ice_factor) * inv_ice_proj;
                let (f_ice_mag, _) = bounded_ice_support(
                    d_mean,
                    w_ice,
                    inv_m_y,
                    ctx.gravity,
                    ctx.dt,
                    ctx.rho * ctx.gravity * (-area_normal.y) * d_mean,
                );
                let f_ice = Vec3::Y * (tri.ice_factor * f_ice_mag);
                buoyancy_force += f_ice;
                buoyancy_torque += arm_cp.cross(f_ice);
            }
        }

        // Strict weight budget (no floor!) so sum(weight) <= 1.0 across all triangles.
        let weight = area * inv_total_area;
        if !weight.is_finite() || weight <= MIN_DRAG_WEIGHT {
            continue;
        }
        weighted_arm_sq += weight * arm_c.length_squared();

        // Coupled 2x2 normal + tangential implicit drag sharing this triangle's single `weight`
        // impulse budget so off-center spin and translation can NEVER reverse in one step.
        let v_rel = hull.velocity.linear + hull.velocity.angular.cross(arm_c) - tri.flow;
        let v_n_mag = v_rel.dot(unit_n);
        let v_t = v_rel - unit_n * v_n_mag;
        let v_t_speed = v_t.length();

        let liquid_n = ctx.rho * area * (ctx.lin_drag + 0.5 * ctx.quad_drag * v_n_mag.abs());
        let raw_n = if tri.ice_factor > 0.0 && inv_m_y > 0.0 {
            let k_total = 0.25 / (ctx.dt * ctx.dt * inv_m_y);
            let crit_c = 2.0 * (k_total / inv_m_y).sqrt() * weight;
            let ice_n = crit_c.max(
                ctx.rho * area * (ctx.lin_drag.max(1.0) + 0.5 * ctx.quad_drag * v_n_mag.abs()),
            );
            (1.0 - tri.ice_factor) * liquid_n + tri.ice_factor * ice_n
        } else {
            liquid_n
        };

        let liquid_t =
            ctx.rho * area * (0.25 * ctx.lin_drag + 0.5 * 0.15 * ctx.quad_drag * v_t_speed);
        let raw_t = if tri.ice_factor > 0.0 {
            let ice_t = ctx.rho * area * (ctx.lin_drag.max(1.0) + 0.5 * ctx.quad_drag * v_t_speed);
            (1.0 - tri.ice_factor) * liquid_t + tri.ice_factor * ice_t
        } else {
            liquid_t
        };

        let inv_w = weight.recip();
        let has_n = v_n_mag.abs() > 1.0e-6 && raw_n > 0.0;
        let has_t = v_t_speed > 1.0e-6 && raw_t > 0.0;

        let f_tri_drag = match (has_n, has_t) {
            (true, true) => {
                let t_dir = v_t / v_t_speed;
                let w_nn = directional_inv_mass_coupling(&ctx.mass_props, arm_c, unit_n, unit_n)
                    .max(0.0)
                    * inv_w;
                let w_tt = directional_inv_mass_coupling(&ctx.mass_props, arm_c, t_dir, t_dir)
                    .max(0.0)
                    * inv_w;
                let w_nt =
                    directional_inv_mass_coupling(&ctx.mass_props, arm_c, unit_n, t_dir) * inv_w;
                // (I + dt * K * W) * f = -K * v, where det >= 1 since W is symmetric PSD.
                let a00 = 1.0 + ctx.dt * raw_n * w_nn;
                let a01 = ctx.dt * raw_n * w_nt;
                let a10 = ctx.dt * raw_t * w_nt;
                let a11 = 1.0 + ctx.dt * raw_t * w_tt;
                let det = a00 * a11 - a01 * a10;
                if det.is_finite() && det > 1.0e-12 {
                    let rhs0 = -raw_n * v_n_mag;
                    let rhs1 = -raw_t * v_t_speed;
                    let fn_mag = (a11 * rhs0 - a01 * rhs1) / det;
                    let ft_mag = (a00 * rhs1 - a10 * rhs0) / det;
                    unit_n * fn_mag + t_dir * ft_mag
                } else {
                    Vec3::ZERO
                }
            }
            (true, false) => {
                let inv_m_n = point_effective_inv_mass(&ctx.mass_props, arm_c, unit_n) * inv_w;
                let gain_n = bounded_drag_gain(raw_n, inv_m_n, ctx.dt);
                -unit_n * (v_n_mag * gain_n)
            }
            (false, true) => {
                let t_dir = v_t / v_t_speed;
                let inv_m_t = point_effective_inv_mass(&ctx.mass_props, arm_c, t_dir) * inv_w;
                let gain_t = bounded_drag_gain(raw_t, inv_m_t, ctx.dt);
                -v_t * gain_t
            }
            (false, false) => Vec3::ZERO,
        };

        drag_force += f_tri_drag;
        linear_drag_torque += arm_c.cross(f_tri_drag);
    }

    let submerged_mass_est = if ctx.gravity > 1.0e-6 {
        (buoyancy_force.y / ctx.gravity).max(0.0)
    } else {
        0.0
    };
    let inertia_scale = submerged_mass_est * weighted_arm_sq.max(0.05);
    let ang_torque = bounded_angular_drag(
        hull.velocity.angular,
        linear_drag_torque,
        &ctx.mass_props,
        ctx.ang_drag * inertia_scale,
        ctx.dt,
    );

    (
        buoyancy_force + drag_force,
        buoyancy_torque + linear_drag_torque + ang_torque,
    )
}

fn positive(value: f32) -> f32 {
    crate::sanitize::finite(value, 0.0).max(0.0)
}

#[cfg(test)]
#[path = "../tests/unit/buoyancy.rs"]
mod tests;
