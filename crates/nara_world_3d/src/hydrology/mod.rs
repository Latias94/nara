use nara_app::{App, CoreStage, FixedTime, FixedUpdateSet, PluginError};
use nara_ecs::prelude::{IntoScheduleConfigs, Query, Res, ResMut};
use nara_render_data::HydrologyWaterBody3d;
use nara_scene::{
    EnvironmentHistory3d, WindPhase3d, WorldOriginOffset3d, WorldWind3d,
    spatial::{GlobalTransform3d, propagate_spatial_3d, wind3d::EnvironmentSnapshot3d},
};

use crate::{HydrologyField3d, River3d, Water3d, WaterPhase3d};

#[cfg(feature = "render")]
mod feature;
#[cfg(feature = "render")]
pub use feature::HydrologyFeature3d;

pub(crate) fn install(app: &mut App) -> Result<(), PluginError> {
    app.init_resource::<WaterPhase3d>()?;
    app.init_resource::<HydrologyField3d>()?;
    app.add_systems(
        CoreStage::FixedUpdate,
        (propagate_spatial_3d, update_water)
            .chain()
            .in_set(FixedUpdateSet::Simulate),
    )?;
    Ok(())
}

pub(crate) fn update_water(
    time: Res<FixedTime>,
    (history, wind_phase): (Option<Res<EnvironmentHistory3d>>, Option<Res<WindPhase3d>>),
    (mut phase, mut field): (ResMut<WaterPhase3d>, ResMut<HydrologyField3d>),
    origin: Option<Res<WorldOriginOffset3d>>,
    rivers: Query<&River3d>,
    winds: Query<(nara_ecs::Entity, &WorldWind3d)>,
    waters: Query<(&Water3d, &GlobalTransform3d)>,
) {
    let seconds = time.elapsed().as_secs_f64();
    let environment =
        EnvironmentSnapshot3d::resolve(history.as_deref(), wind_phase.as_deref(), || {
            WorldWind3d::select(winds.iter())
        });
    let frame = environment.current(seconds);
    phase.advance_environment(time.delta().as_secs_f64(), frame);
    let origin_offset = origin
        .as_deref()
        .copied()
        .unwrap_or_default()
        .accumulated_offset;
    field.rebuild(
        rivers.iter(),
        waters.iter().map(|(water, transform)| {
            // These inputs animate the buoyancy surface after the calm column determines ice.
            let (seconds, wind) = water.environment_inputs(environment, seconds);
            HydrologyWaterBody3d {
                water: *water,
                world_from_local: transform.affine(),
                origin_offset,
                seconds,
                wind,
            }
        }),
        frame,
    );
}
