use nara_app::{App, CoreStage, PluginError};
use nara_core::Vec3;
use nara_ecs::{
    Entity, bevy_ecs,
    prelude::{Commands, IntoScheduleConfigs, Query, Res},
    resource_exists,
};
use nara_physics3d::{MassProperties3d, PhysicsWorld3d, RigidBody3d, StepForce3d, Velocity3d};
use nara_render_data_3d::HydrologySample3d;
use nara_scene::{
    WorldOriginOffset3d,
    spatial::{GlobalTransform, SpatialFixedSet},
};

use crate::{HydrologyField3d, WORLD_3D_SIMULATION_PLUGIN_ID, WaterFloater3d};

pub(crate) fn install(app: &mut App) -> Result<(), PluginError> {
    app.register_required_components::<WaterFloater3d, Velocity3d>(WORLD_3D_SIMULATION_PLUGIN_ID)?;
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
    transform: &'static GlobalTransform,
    body: &'static RigidBody3d,
    velocity: &'static Velocity3d,
    mass: Option<&'static MassProperties3d>,
    step_force: Option<&'static mut StepForce3d>,
}

fn apply_water_forces(
    mut commands: Commands,
    field: Res<HydrologyField3d>,
    origin: Option<Res<WorldOriginOffset3d>>,
    mut hulls: Query<FloaterBody>,
    mut roots: nara_scene::SpatialRoots,
) {
    let origin = origin.as_deref().copied().unwrap_or_default();
    for hull in &mut hulls {
        let coords = crate::coordinates::WorldCoordResolver::new(
            origin.accumulated_offset,
            roots.is_exempt(hull.entity),
        );
        let floater = hull.floater;
        let mut force = Vec3::ZERO;
        let mut torque = Vec3::ZERO;

        if floater.enabled
            && !floater.sample_points.is_empty()
            && *hull.body == RigidBody3d::Dynamic
        {
            let density = positive(floater.fluid_density);
            let depth = positive(floater.max_submersion_depth);
            if density > 0.0 && depth > 0.0 {
                let transform = hull.transform.affine();
                let center = hull.mass.and_then(|mass| mass.center_of_mass).map_or_else(
                    || hull.transform.translation(),
                    |center| transform.transform_point3(center),
                );
                let weight = density / floater.sample_points.len() as f32;
                for &local in &floater.sample_points {
                    let point = transform.transform_point3(local);
                    let world_point = coords.absolute(point);
                    let Some((surface, vertical_speed)) =
                        field.sample_with_vertical_speed(world_point)
                    else {
                        continue;
                    };
                    let solid = surface.ice_thickness >= HydrologySample3d::SOLID_ICE_THICKNESS;
                    let submerged = ((surface.surface_y - world_point[1]) as f32).clamp(0.0, depth);
                    if submerged <= 0.0 {
                        continue;
                    }
                    let support_depth = if solid { depth.min(0.035) } else { depth };
                    let immersed = (submerged / support_depth).min(1.0) * weight;
                    // Apply hydrostatic buoyancy at the submerged column midpoint along +Y
                    // (projected onto the probe column) for physically stable righting torque.
                    let buoyancy_point = point + Vec3::Y * (0.5 * submerged);
                    let arm = buoyancy_point - center;
                    let flow = if solid {
                        Vec3::ZERO
                    } else {
                        Vec3::new(
                            surface.flow_velocity.x,
                            vertical_speed,
                            surface.flow_velocity.y,
                        )
                    };
                    let relative = hull.velocity.linear + hull.velocity.angular.cross(arm) - flow;
                    let drag =
                        relative * (positive(floater.linear_drag) * (1.0 + relative.length()));
                    let load = (Vec3::Y * positive(floater.buoyancy_force) - drag) * immersed;
                    force += load;
                    torque += arm.cross(load)
                        - hull.velocity.angular * (positive(floater.angular_drag) * immersed);
                }
            }
        }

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

fn positive(value: f32) -> f32 {
    if value.is_finite() {
        value.max(0.0)
    } else {
        0.0
    }
}

#[cfg(test)]
#[path = "../tests/unit/buoyancy.rs"]
mod tests;
