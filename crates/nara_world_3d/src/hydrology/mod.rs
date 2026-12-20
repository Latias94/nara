use nara_app::{App, CoreStage, FixedTime, FixedUpdateSet, PluginError};
use nara_ecs::prelude::{Entity, IntoScheduleConfigs, Local, Query, Res, ResMut};
use nara_render_data::HydrologyWaterBody3d;
use nara_scene::{
    EnvironmentHistory3d, WindPhase3d, WorldOriginOffset3d, WorldWind3d,
    spatial::{
        GlobalTransform3d, InheritedVisibility, Visibility, propagate_spatial_3d,
        wind3d::EnvironmentSnapshot3d,
    },
};

use crate::{HydrologyField3d, River3d, Water3d, WaterExclusion3d, WaterPhase3d};

#[cfg(feature = "render")]
mod feature;
#[cfg(feature = "render")]
pub use feature::HydrologyFeature3d;

/// Simulation and drawing keep the first 32 valid, visible volumes by entity index.
pub const MAX_WATER_EXCLUSIONS: usize = 32;

pub(crate) type ExclusionQuery<'a> = (
    Entity,
    &'a WaterExclusion3d,
    &'a GlobalTransform3d,
    &'a InheritedVisibility,
    &'a Visibility,
);

#[derive(Default)]
pub(crate) struct Exclusions {
    pub(crate) active: Vec<(Entity, WaterExclusion3d, nara_core::Affine3A)>,
}

impl Exclusions {
    pub(crate) fn capture<'a>(&mut self, volumes: impl Iterator<Item = ExclusionQuery<'a>>) {
        self.active.clear();
        self.active.extend(volumes.filter_map(
            |(entity, volume, transform, inherited, visibility)| {
                if !inherited.get()
                    || *visibility == Visibility::Hidden
                    || volume.render_layers == nara_render_data::RenderLayers::NONE
                {
                    return None;
                }
                volume.half_extents()?;
                let transform = transform.affine();
                let det = transform.matrix3.determinant();
                if !transform.is_finite() || !det.is_finite() || det == 0.0 {
                    return None;
                }
                let inverse = transform.inverse();
                let det = inverse.matrix3.determinant();
                (inverse.is_finite() && det.is_finite() && det != 0.0)
                    .then_some((entity, *volume, inverse))
            },
        ));
        if self.active.len() > MAX_WATER_EXCLUSIONS {
            self.active
                .sort_unstable_by_key(|(entity, ..)| entity.index());
            self.active.truncate(MAX_WATER_EXCLUSIONS);
        }
    }
}

pub(crate) fn install(app: &mut App) -> Result<(), PluginError> {
    nara_scene::register_builtin_scene_component::<WaterExclusion3d>(app).map_err(|error| {
        PluginError::SetupFailed {
            plugin: crate::WORLD_3D_SIMULATION_PLUGIN_ID,
            message: error.to_string(),
        }
    })?;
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
    (rivers, volumes, mut exclusions): (
        Query<&River3d>,
        Query<ExclusionQuery<'static>>,
        Local<Exclusions>,
    ),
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
    exclusions.capture(volumes.iter());
    field.set_exclusions(
        origin_offset,
        exclusions
            .active
            .iter()
            .map(|&(_, volume, inverse)| (volume, inverse)),
    );
}

#[test]
fn exclusion_selection_tracks_visibility_motion_and_capacity() {
    use nara_app::FixedTime;
    use nara_scene::spatial::{Spatial3dPlugin, Transform3d};
    let mut app = App::new();
    app.add_plugin(Spatial3dPlugin).unwrap();
    install(&mut app).unwrap();
    let world = app.world_mut().unwrap();
    world.spawn(Water3d::default().with_infinite_ocean(true));
    let first = world.spawn(WaterExclusion3d::default()).id();
    for x in 1..=MAX_WATER_EXCLUSIONS {
        world.spawn((
            WaterExclusion3d::default(),
            Transform3d::from_xyz(x as f32 * 4.0, 0.0, 0.0),
        ));
    }
    let wet = |app: &App, x| {
        app.world()
            .resource::<HydrologyField3d>()
            .sample([x, -0.5, 0.0])
            .is_some()
    };
    app.step_fixed(FixedTime::DEFAULT_TIMESTEP).unwrap();
    assert!(!wet(&app, 0.0));
    let last = MAX_WATER_EXCLUSIONS as f64 * 4.0;
    assert!(wet(&app, last));
    app.world_mut()
        .unwrap()
        .entity_mut(first)
        .insert(Visibility::Hidden);
    app.step_fixed(FixedTime::DEFAULT_TIMESTEP).unwrap();
    assert!(wet(&app, 0.0));
    assert!(!wet(&app, last));
    app.world_mut()
        .unwrap()
        .entity_mut(first)
        .insert((Visibility::Visible, Transform3d::from_xyz(-4.0, 0.0, 0.0)));
    app.step_fixed(FixedTime::DEFAULT_TIMESTEP).unwrap();
    assert!(!wet(&app, -4.0));
    app.world_mut()
        .unwrap()
        .get_mut::<WaterExclusion3d>(first)
        .unwrap()
        .enabled = false;
    app.step_fixed(FixedTime::DEFAULT_TIMESTEP).unwrap();
    assert!(wet(&app, -4.0));
}
