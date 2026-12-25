use nara_app::{App, CoreStage, FixedTime, PluginError};
use nara_ecs::{
    bevy_ecs::{archetype::Archetype, entity_disabling::DefaultQueryFilters},
    prelude::{Entity, IntoScheduleConfigs, Local, Query, Res, ResMut, SystemParam},
};
use nara_render_data_3d::HydrologyWaterBody3d;
use nara_scene::{
    EnvironmentFrame3d, EnvironmentHistory3d, WindPhase3d, WorldOriginOffset3d, WorldOriginRebase,
    WorldWind3d,
    spatial::{
        GlobalTransform, InheritedVisibility, OriginRebaseHandlerSet, SpatialFixedSet, Visibility,
        propagate_spatial, wind3d::EnvironmentSnapshot3d,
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
    &'a GlobalTransform,
    &'a InheritedVisibility,
    &'a Visibility,
);

#[derive(Default)]
pub(crate) struct Exclusions {
    pub(crate) active: Vec<(Entity, WaterExclusion3d, nara_core::Affine3A)>,
}

impl Exclusions {
    pub(crate) fn capture<'a>(
        &mut self,
        volumes: impl Iterator<Item = ExclusionQuery<'a>>,
        presentation: Option<&nara_render_data::CameraPresentationPoses>,
    ) {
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
                let transform = presentation.map_or_else(
                    || transform.affine(),
                    |poses| poses.resolve(entity, transform),
                );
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
        (
            propagate_spatial.in_set(SpatialFixedSet::PropagateTerrain),
            update_water.in_set(SpatialFixedSet::UpdateWater),
        ),
    )?;
    app.add_systems(
        WorldOriginRebase,
        refresh_water.in_set(OriginRebaseHandlerSet::World),
    )?;
    Ok(())
}

fn update_water(
    time: Res<FixedTime>,
    mut phase: ResMut<WaterPhase3d>,
    mut inputs: HydrologyInputs,
) {
    let frame = inputs.publish(time.elapsed().as_secs_f64(), None);
    phase.advance_environment(time.delta().as_secs_f64(), frame);
}

fn refresh_water(
    time: Res<FixedTime>,
    filters: Option<Res<DefaultQueryFilters>>,
    mut inputs: HydrologyInputs,
) {
    inputs.publish(time.elapsed().as_secs_f64(), filters.as_deref());
}

#[derive(SystemParam)]
struct HydrologyInputs<'w, 's> {
    history: Option<Res<'w, EnvironmentHistory3d>>,
    wind_phase: Option<Res<'w, WindPhase3d>>,
    origin: Option<Res<'w, WorldOriginOffset3d>>,
    field: ResMut<'w, HydrologyField3d>,
    rivers: Query<'w, 's, (&'static Archetype, &'static River3d)>,
    waters: Query<
        'w,
        's,
        (
            &'static Archetype,
            &'static Water3d,
            &'static GlobalTransform,
        ),
    >,
    volumes: Query<'w, 's, (&'static Archetype, ExclusionQuery<'static>)>,
    winds: Query<'w, 's, (&'static Archetype, Entity, &'static WorldWind3d)>,
    exclusions: Local<'s, Exclusions>,
}

impl HydrologyInputs<'_, '_> {
    fn publish(
        &mut self,
        seconds: f64,
        filters: Option<&DefaultQueryFilters>,
    ) -> EnvironmentFrame3d {
        let active = |archetype: &Archetype| {
            filters.is_none_or(|filters| !filters.disabling_ids().any(|id| archetype.contains(id)))
        };
        let environment = EnvironmentSnapshot3d::resolve(
            self.history.as_deref(),
            self.wind_phase.as_deref(),
            || {
                WorldWind3d::select(
                    self.winds
                        .iter()
                        .filter(|(archetype, ..)| active(archetype))
                        .map(|(_, entity, wind)| (entity, wind)),
                )
            },
        );
        let frame = environment.current(seconds);
        let origin_offset = self
            .origin
            .as_deref()
            .copied()
            .unwrap_or_default()
            .accumulated_offset;
        self.field.rebuild(
            self.rivers
                .iter()
                .filter(|(archetype, _)| active(archetype))
                .map(|(_, river)| river),
            self.waters
                .iter()
                .filter(|(archetype, ..)| active(archetype))
                .map(|(_, water, transform)| {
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
        self.exclusions.capture(
            self.volumes
                .iter()
                .filter(|(archetype, _)| active(archetype))
                .map(|(_, volume)| volume),
            None,
        );
        self.field.set_exclusions(
            origin_offset,
            self.exclusions
                .active
                .iter()
                .map(|&(_, volume, inverse)| (volume, inverse)),
        );
        frame
    }
}

#[test]
fn exclusion_selection_tracks_visibility_motion_and_capacity() {
    use nara_app::FixedTime;
    use nara_scene::spatial::{SpatialPlugin, Transform};
    let mut app = App::new();
    app.add_plugin(SpatialPlugin).unwrap();
    install(&mut app).unwrap();
    let world = app.world_mut().unwrap();
    world.spawn(Water3d::default().with_infinite_ocean(true));
    let first = world.spawn(WaterExclusion3d::default()).id();
    for x in 1..=MAX_WATER_EXCLUSIONS {
        world.spawn((
            WaterExclusion3d::default(),
            Transform::from_xyz(x as f32 * 4.0, 0.0, 0.0),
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
        .insert((Visibility::Visible, Transform::from_xyz(-4.0, 0.0, 0.0)));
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
