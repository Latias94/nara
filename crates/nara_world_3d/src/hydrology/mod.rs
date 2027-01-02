use nara_app::{App, CoreStage, FixedTime, PluginError};
use nara_core::{Affine3A, Vec3};
use nara_ecs::{
    bevy_ecs::{archetype::Archetype, entity_disabling::DefaultQueryFilters},
    prelude::{Entity, IntoScheduleConfigs, Local, Query, Res, ResMut, SystemParam},
};
use nara_render_data_3d::{HydrologyWaterBody3d, WorldBudgetCount3d};
use nara_scene::{
    EnvironmentFrame3d, EnvironmentHistory3d, WindPhase3d, WorldOriginOffset3d, WorldOriginRebase,
    WorldWind3d,
    spatial::{
        GlobalTransform, InheritedVisibility, OriginRebaseHandlerSet, SpatialFixedSet, Visibility,
        propagate_spatial, wind3d::EnvironmentSnapshot3d,
    },
};

use crate::{HullProfile3d, HydrologyField3d, River3d, Water3d, WaterExclusion3d, WaterPhase3d};

#[cfg(feature = "render")]
mod feature;
#[cfg(feature = "render")]
pub use feature::HydrologyFeature3d;
#[cfg(feature = "render")]
pub(crate) use feature::{PublishedHydrologyScope, PublishedHydrologyScopes};

/// Simulation and drawing keep the first 32 valid, visible volumes by entity index.
pub const MAX_WATER_EXCLUSIONS: usize = 32;

/// Canonical shape fingerprint for [`WaterExclusion3d`] covering every geometric parameter
/// (including `Hull`'s `wall_inset`, bow/stern powers, transom ratio, and keel/deck bounds).
/// Shared across hydrology texture caching and shallow-water bed-bake caching (P2-10 / P2-19).
pub(crate) fn hash_exclusion_shape(
    shape: &crate::WaterExclusionShape3d,
    hasher: &mut impl std::hash::Hasher,
) {
    use std::hash::Hash;
    std::mem::discriminant(shape).hash(hasher);
    match *shape {
        crate::WaterExclusionShape3d::Box { half_extents } => {
            half_extents.to_array().map(f32::to_bits).hash(hasher);
        }
        crate::WaterExclusionShape3d::Cylinder {
            radius,
            half_height,
        } => {
            [radius.to_bits(), half_height.to_bits()].hash(hasher);
        }
        crate::WaterExclusionShape3d::Hull {
            half_length,
            half_beam,
            keel_y,
            deck_y,
            bow_power,
            stern_power,
            transom_ratio,
            wall_inset,
        } => {
            [
                half_length,
                half_beam,
                keel_y,
                deck_y,
                bow_power,
                stern_power,
                transom_ratio,
                wall_inset,
            ]
            .map(f32::to_bits)
            .hash(hasher);
        }
    }
}

pub(crate) type ExclusionQuery<'a> = (
    Entity,
    &'a WaterExclusion3d,
    &'a GlobalTransform,
    &'a InheritedVisibility,
    &'a Visibility,
);

pub(crate) type HullExclusionQuery<'a> = (
    Entity,
    &'a HullProfile3d,
    &'a GlobalTransform,
    &'a InheritedVisibility,
    &'a Visibility,
);

#[derive(Default)]
pub(crate) struct Exclusions {
    pub(crate) active: Vec<(Entity, WaterExclusion3d, Affine3A, Affine3A)>,
    pub(crate) stats: WorldBudgetCount3d,
}

/// Squared world-space distance from `reference` to the closest point on `volume` (`0.0` inside).
pub(crate) fn exclusion_distance_sq(
    volume: &WaterExclusion3d,
    inverse: Affine3A,
    world_from_local: Affine3A,
    reference: Vec3,
) -> f64 {
    let Some(half) = volume.half_extents() else {
        return f64::INFINITY;
    };
    if !reference.is_finite() {
        return f64::INFINITY;
    }
    let ref64 = reference.as_dvec3();
    let local = nara_core::Mat4::from(inverse)
        .as_dmat4()
        .transform_point3(ref64);
    if !local.is_finite() {
        return f64::INFINITY;
    }
    let clamped = match volume.shape {
        crate::WaterExclusionShape3d::Box { .. } => {
            let h = half.as_dvec3();
            local.clamp(-h, h)
        }
        crate::WaterExclusionShape3d::Cylinder {
            radius,
            half_height,
        } => {
            let r = f64::from(radius);
            let hh = f64::from(half_height);
            let len = local.x.hypot(local.z);
            let (cx, cz) = if len > r && len > 0.0 {
                let scale = r / len;
                (local.x * scale, local.z * scale)
            } else {
                (local.x, local.z)
            };
            local.with_x(cx).with_y(local.y.clamp(-hh, hh)).with_z(cz)
        }
        crate::WaterExclusionShape3d::Hull {
            half_length,
            half_beam,
            keel_y,
            deck_y,
            ..
        } => local
            .with_x(local.x.clamp(-f64::from(half_beam), f64::from(half_beam)))
            .with_y(local.y.clamp(f64::from(keel_y), f64::from(deck_y)))
            .with_z(
                local
                    .z
                    .clamp(-f64::from(half_length), f64::from(half_length)),
            ),
    };
    let closest_world = nara_core::Mat4::from(world_from_local)
        .as_dmat4()
        .transform_point3(clamped);
    let dist_sq = closest_world.distance_squared(ref64);
    if dist_sq.is_finite() {
        dist_sq
    } else {
        f64::INFINITY
    }
}

fn rebase_exclusion(inverse: &mut Affine3A, origin_offset: [f64; 3]) {
    let mut offset = Vec3::ZERO.as_dvec3();
    for axis in 0..3 {
        offset[axis] = origin_offset[axis];
    }
    inverse.translation = (inverse.matrix3.as_dmat3() * offset + inverse.translation.as_dvec3())
        .as_vec3()
        .into();
}

impl Exclusions {
    /// Captures all valid, visible exclusions without truncating so per-view renderers can
    /// filter by render layers and prioritize exclusions nearest the camera.
    pub(crate) fn capture_all<'a>(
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
                    .then_some((entity, *volume, inverse, transform))
            },
        ));
        self.stats = WorldBudgetCount3d::new(self.active.len(), self.active.len());
    }

    /// Appends valid, visible [`HullProfile3d`] interior exclusions into the active pool.
    pub(crate) fn extend_hulls<'a>(
        &mut self,
        hulls: impl Iterator<Item = HullExclusionQuery<'a>>,
        presentation: Option<&nara_render_data::CameraPresentationPoses>,
    ) {
        self.active.extend(
            hulls.filter_map(|(entity, hull, transform, inherited, visibility)| {
                if !inherited.get()
                    || *visibility == Visibility::Hidden
                    || hull.render_layers == nara_render_data::RenderLayers::NONE
                {
                    return None;
                }
                let volume = hull.as_exclusion();
                volume.half_extents()?;
                let entity_xform = presentation.map_or_else(
                    || transform.affine(),
                    |poses| poses.resolve(entity, transform),
                );
                let transform = hull.world_transform(entity_xform);
                let det = transform.matrix3.determinant();
                if !transform.is_finite() || !det.is_finite() || det == 0.0 {
                    return None;
                }
                let inverse = transform.inverse();
                let det = inverse.matrix3.determinant();
                (inverse.is_finite() && det.is_finite() && det != 0.0)
                    .then_some((entity, volume, inverse, transform))
            }),
        );
        self.stats = WorldBudgetCount3d::new(self.active.len(), self.active.len());
    }

    pub(crate) fn capture_all_with_hulls<'a>(
        &mut self,
        volumes: impl Iterator<Item = ExclusionQuery<'a>>,
        hulls: impl Iterator<Item = HullExclusionQuery<'a>>,
        presentation: Option<&nara_render_data::CameraPresentationPoses>,
    ) {
        self.capture_all(volumes, presentation);
        self.extend_hulls(hulls, presentation);
    }

    pub(crate) fn capture_with_hulls<'a>(
        &mut self,
        volumes: impl Iterator<Item = ExclusionQuery<'a>>,
        hulls: impl Iterator<Item = HullExclusionQuery<'a>>,
        presentation: Option<&nara_render_data::CameraPresentationPoses>,
    ) {
        self.capture_all_with_hulls(volumes, hulls, presentation);
        let submitted = self.active.len();
        if submitted > MAX_WATER_EXCLUSIONS {
            self.active
                .select_nth_unstable_by_key(MAX_WATER_EXCLUSIONS, |(entity, ..)| entity.index());
            self.active.truncate(MAX_WATER_EXCLUSIONS);
            self.active
                .sort_unstable_by_key(|(entity, ..)| entity.index());
        }
        self.stats = WorldBudgetCount3d::new(submitted, self.active.len());
    }

    #[cfg(test)]
    pub(crate) fn capture_prioritized<'a>(
        &mut self,
        volumes: impl Iterator<Item = ExclusionQuery<'a>>,
        presentation: Option<&nara_render_data::CameraPresentationPoses>,
        reference: Option<Vec3>,
    ) {
        self.capture_all(volumes, presentation);
        let submitted = self.active.len();
        if submitted > MAX_WATER_EXCLUSIONS {
            if let Some(reference) = reference {
                let cmp =
                    |a: &(Entity, WaterExclusion3d, Affine3A, Affine3A),
                     b: &(Entity, WaterExclusion3d, Affine3A, Affine3A)| {
                        exclusion_distance_sq(&a.1, a.2, a.3, reference)
                            .total_cmp(&exclusion_distance_sq(&b.1, b.2, b.3, reference))
                            .then_with(|| a.0.index().cmp(&b.0.index()))
                    };
                self.active
                    .select_nth_unstable_by(MAX_WATER_EXCLUSIONS, cmp);
                self.active.truncate(MAX_WATER_EXCLUSIONS);
                self.active.sort_unstable_by(cmp);
            } else {
                self.active
                    .select_nth_unstable_by_key(MAX_WATER_EXCLUSIONS, |(entity, ..)| {
                        entity.index()
                    });
                self.active.truncate(MAX_WATER_EXCLUSIONS);
                self.active
                    .sort_unstable_by_key(|(entity, ..)| entity.index());
            }
        }
        self.stats = WorldBudgetCount3d::new(submitted, self.active.len());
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
    app.init_resource::<crate::shallow_water::ShallowWaterCpuRegistry>()?;
    app.add_systems(
        CoreStage::FixedUpdate,
        (
            propagate_spatial.in_set(SpatialFixedSet::PropagateTerrain),
            update_water.in_set(SpatialFixedSet::UpdateWater),
            crate::shallow_water::update_cpu_shallow_water_system
                .in_set(SpatialFixedSet::UpdateWater)
                .after(update_water),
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
    roots: nara_scene::SpatialRoots<'w, 's>,
    rivers: Query<
        'w,
        's,
        (
            &'static Archetype,
            &'static River3d,
            Option<&'static InheritedVisibility>,
        ),
    >,
    waters: Query<
        'w,
        's,
        (
            &'static Archetype,
            Entity,
            &'static Water3d,
            Option<&'static InheritedVisibility>,
            &'static GlobalTransform,
        ),
    >,
    volumes: Query<'w, 's, (&'static Archetype, ExclusionQuery<'static>)>,
    hulls: Query<'w, 's, (&'static Archetype, HullExclusionQuery<'static>)>,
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
                .filter(|(archetype, _, v)| active(archetype) && v.is_none_or(|v| v.get()))
                .map(|(_, river, _)| river),
            self.waters
                .iter()
                .filter(|(archetype, _, _, v, _)| active(archetype) && v.is_none_or(|v| v.get()))
                .map(|(_, entity, water, _, transform)| {
                    let origin_offset = crate::coordinates::WorldCoordResolver::new(
                        origin_offset,
                        self.roots.is_exempt(entity),
                    )
                    .origin()
                    .accumulated_offset;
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
        self.exclusions.capture_with_hulls(
            self.volumes
                .iter()
                .filter(|(archetype, _)| active(archetype))
                .map(|(_, volume)| volume),
            self.hulls
                .iter()
                .filter(|(archetype, _)| active(archetype))
                .map(|(_, hull)| hull),
            None,
        );
        self.field.set_exclusions_with_stats(
            origin_offset,
            self.exclusions
                .active
                .iter()
                .map(|&(entity, volume, mut inverse, _)| {
                    // The field accepts one shared rebased basis. Convert absolute
                    // exclusion inverses to that basis before publishing them.
                    if self.roots.is_exempt(entity) {
                        rebase_exclusion(&mut inverse, origin_offset);
                    }
                    (volume, inverse)
                }),
            self.exclusions.stats,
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
    assert_eq!(
        app.world().resource::<HydrologyField3d>().exclusion_stats(),
        WorldBudgetCount3d::new(MAX_WATER_EXCLUSIONS + 1, MAX_WATER_EXCLUSIONS)
    );
    assert_eq!(
        app.world()
            .resource::<HydrologyField3d>()
            .exclusion_stats()
            .dropped(),
        1
    );
    app.world_mut()
        .unwrap()
        .entity_mut(first)
        .insert(Visibility::Hidden);
    app.step_fixed(FixedTime::DEFAULT_TIMESTEP).unwrap();
    assert!(wet(&app, 0.0));
    assert!(!wet(&app, last));
    assert_eq!(
        app.world()
            .resource::<HydrologyField3d>()
            .exclusion_stats()
            .dropped(),
        0
    );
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

#[test]
fn exclusion_prioritization_keeps_nearest_and_camera_enclosing_volumes() {
    use nara_scene::spatial::Transform;

    let mut world = nara_ecs::World::new();
    // Spawn MAX_WATER_EXCLUSIONS far volumes first (lower entity indices).
    for i in 0..MAX_WATER_EXCLUSIONS {
        world.spawn((
            WaterExclusion3d::default(),
            GlobalTransform::from(Transform::from_xyz(100.0 + i as f32 * 4.0, 0.0, 0.0)),
            InheritedVisibility::VISIBLE,
            Visibility::Visible,
        ));
    }
    // Spawn two higher-index volumes near and enclosing the camera at x = 0.
    let enclosing = world
        .spawn((
            WaterExclusion3d {
                shape: crate::WaterExclusionShape3d::Box {
                    half_extents: Vec3::splat(20.0),
                },
                ..Default::default()
            },
            GlobalTransform::from(Transform::from_xyz(15.0, 0.0, 0.0)),
            InheritedVisibility::VISIBLE,
            Visibility::Visible,
        ))
        .id();
    let nearby = world
        .spawn((
            WaterExclusion3d::default(),
            GlobalTransform::from(Transform::from_xyz(5.0, 0.0, 0.0)),
            InheritedVisibility::VISIBLE,
            Visibility::Visible,
        ))
        .id();

    let mut exclusions = Exclusions::default();
    let mut query = world.query::<ExclusionQuery>();
    exclusions.capture_prioritized(query.iter(&world), None, Some(Vec3::ZERO));
    assert_eq!(exclusions.active.len(), MAX_WATER_EXCLUSIONS);
    assert_eq!(
        exclusions.stats,
        WorldBudgetCount3d::new(MAX_WATER_EXCLUSIONS + 2, MAX_WATER_EXCLUSIONS)
    );
    assert_eq!(exclusions.stats.dropped(), 2);
    // Enclosing volume has surface distance 0.0 and wins slot 0 ahead of nearby (distance 4.0).
    assert_eq!(exclusions.active[0].0, enclosing);
    assert_eq!(exclusions.active[1].0, nearby);
}

#[test]
fn exclusion_distance_sq_sanitizes_extreme_overflow_without_nan() {
    let cylinder = WaterExclusion3d {
        shape: crate::WaterExclusionShape3d::Cylinder {
            radius: 1.0,
            half_height: 1.0,
        },
        ..Default::default()
    };
    let world_from_local = Affine3A::from_scale(Vec3::splat(1e-30));
    let inverse = world_from_local.inverse();
    let dist = exclusion_distance_sq(&cylinder, inverse, world_from_local, Vec3::splat(1e30));
    assert!(!dist.is_nan());
    assert!(dist >= 0.0);
    let non_finite = exclusion_distance_sq(&cylinder, inverse, world_from_local, Vec3::NAN);
    assert_eq!(non_finite, f64::INFINITY);
}
