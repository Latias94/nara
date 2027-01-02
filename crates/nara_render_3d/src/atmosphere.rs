//! Resolve live PBR baselines into the same pending generation as common grading.
use crate::{Fog3d, FogMode3d, camera::ActiveCameraLenses};
use nara_app::{App, CoreStage, PluginError};
use nara_ecs::{
    CachedQuery, Component, Entity, IntoScheduleConfigs, Local, Query, Res, ResMut, World,
};
use nara_render_core::{ExtractedViews, RenderViewId, ViewOverrides};
use nara_render_data::{
    AtmosphereSet, AtmosphereSettings, Camera, FogVolumeSettings, ViewVolumeWeights,
    VolumeDiagnostics, VolumeObserver,
};
use nara_render_data_3d::{
    DepthOfFieldSettings, ResolvedAtmosphere, ResolvedFog, ResolvedFogMode, VolumetricGodrays3d,
    blend_atmosphere,
};
use nara_scene::{EntityIdentity, EntityOrderKey, spatial::SpatialExtractSet};

/// A managed producer samples its consumer's atmosphere, never its reflected eye.
#[derive(Clone, Copy, Component)]
pub struct PbrViewInheritance {
    pub consumer: RenderViewId,
    pub camera: Entity,
    pub override_fog: bool,
}

pub(crate) fn install(app: &mut App) -> Result<(), PluginError> {
    nara_render_data_3d::install_atmosphere_3d(app)?;
    app.add_systems(
        CoreStage::Extract,
        (
            inherit_weights
                .after(AtmosphereSet::Weights)
                .before(AtmosphereSet::Grading)
                .in_set(SpatialExtractSet::PublishViews),
            compose.in_set(AtmosphereSet::Pbr),
        ),
    )?;
    Ok(())
}

fn inherit_weights(
    views: Option<Res<ExtractedViews>>,
    parents: Query<&PbrViewInheritance>,
    mut weights: ResMut<ViewVolumeWeights>,
) {
    let Some(views) = views else { return };
    for view in views.as_slice() {
        if let Ok(parent) = parents.get(view.camera_entity) {
            weights.insert(
                view.id,
                VolumeObserver::Inherit(parent.consumer),
                Vec::new(),
            );
        }
    }
}

/// Camera fog before volume composition. An explicit reflection override with no
/// component suppresses the scene environment, including for standalone packets.
pub fn fog_for_view(world: &World, camera: Entity) -> Option<Fog3d> {
    let local = world.get::<Fog3d>(camera).copied();
    if world
        .get::<PbrViewInheritance>(camera)
        .is_some_and(|parent| parent.override_fog)
    {
        return local;
    }
    local.or_else(|| {
        world
            .get::<Fog3d>(crate::sky::scene_environment(world)?)
            .copied()
    })
}

fn select_global_godrays<'w>(
    world: &'w World,
    iter: impl Iterator<Item = (Entity, &'w VolumetricGodrays3d)>,
) -> Option<VolumetricGodrays3d> {
    iter.filter(|(e, v)| v.enabled && world.get::<Camera>(*e).is_none())
        .min_by_key(|(e, _)| {
            (
                EntityOrderKey::new(*e, world.get::<EntityIdentity>(*e)),
                e.to_bits(),
            )
        })
        .map(|(_, v)| *v)
}

/// Shared fallback for standalone frame packets and normal Extract publication.
pub fn global_godrays(world: &World) -> Option<VolumetricGodrays3d> {
    let query = world.try_query::<(Entity, &VolumetricGodrays3d)>()?;
    select_global_godrays(world, query.iter_manual(world))
}

fn compose(
    world: &mut World,
    mut godrays_query: Local<CachedQuery<(Entity, &'static VolumetricGodrays3d)>>,
) {
    let Some(generation) = world
        .resource::<ViewOverrides<ResolvedAtmosphere>>()
        .pending_generation()
    else {
        return;
    };
    let Some(views) = world.get_resource::<ExtractedViews>() else {
        return;
    };
    let weights = world.resource::<ViewVolumeWeights>();
    let lenses = world.resource::<ActiveCameraLenses>();
    let fallback = select_global_godrays(world, godrays_query.iter(world));
    let mut diagnostics = VolumeDiagnostics::default();
    let mut results = Vec::new();
    let mut inputs = Vec::new();
    let views = views.as_slice();
    for view in views.iter().filter(|v| v.mapping_3d().is_some()) {
        let camera = view.camera_entity;
        let producer = world.get::<PbrViewInheritance>(camera).is_some();
        let godrays = world.get::<VolumetricGodrays3d>(camera).copied();
        let dof = world.get::<DepthOfFieldSettings>(camera).copied();
        if producer && godrays.is_none() && dof.is_none() {
            continue;
        }
        // Only producer-authored channels are composed locally. Inherited channels
        // already include the consumer's weights, including any fog diagnostics.
        let base = ResolvedAtmosphere {
            fog: if producer {
                None
            } else {
                fog_for_view(world, camera).map(Into::into)
            },
            godrays: if producer {
                godrays
            } else {
                godrays.or(fallback)
            },
            dof,
            tilt_shift: None,
            tilt_shift_weight: 0.0,
        };
        inputs.clear();
        if weights.generation() == generation {
            inputs.extend(
                weights
                    .get(view.id)
                    .iter()
                    .filter_map(|w| Some((w.weight, world.get::<AtmosphereSettings>(w.entity)?))),
            );
        }
        let lens = lenses.0.get(&camera);
        let mut resolved = blend_atmosphere(&base, &inputs, lens.is_some(), &mut diagnostics);
        // A volume can supply a blur radius even when the camera has no authored DoF.
        if let (Some(lens), Some(dof)) = (lens, resolved.dof.as_mut())
            && dof.enabled
        {
            dof.focus_distance = lens.focus_distance;
            dof.aperture_f_stop = lens.aperture_f_stop;
            dof.focal_length_mm = lens.focal_length_mm;
        }
        results.push((view.id, resolved));
    }
    world
        .resource_mut::<VolumeDiagnostics>()
        .fog_mode_mismatches += diagnostics.fog_mode_mismatches;
    world.resource_scope(
        |world, mut table: nara_ecs::Mut<ViewOverrides<ResolvedAtmosphere>>| {
            for (id, value) in results {
                table.insert(id, value);
            }
            // Producers can sort before their consumers. Only a direct, same-frame parent is valid.
            let views = world.resource::<ExtractedViews>().as_slice();
            for view in views {
                let Some(parent) = world.get::<PbrViewInheritance>(view.camera_entity) else {
                    continue;
                };
                if !views
                    .iter()
                    .any(|v| v.id == parent.consumer && v.camera_entity == parent.camera)
                    || world.get::<PbrViewInheritance>(parent.camera).is_some()
                {
                    continue;
                }
                if let Some(mut value) = table.pending(parent.consumer).cloned() {
                    if let Some(local) = table.pending(view.id) {
                        if world
                            .get::<VolumetricGodrays3d>(view.camera_entity)
                            .is_some()
                        {
                            value.godrays = local.godrays;
                        }
                        if world
                            .get::<DepthOfFieldSettings>(view.camera_entity)
                            .is_some()
                        {
                            value.dof = local.dof;
                        }
                    }
                    if parent.override_fog {
                        value.fog = world
                            .get::<Fog3d>(view.camera_entity)
                            .copied()
                            .map(Into::into);
                    }
                    table.insert(view.id, value);
                }
            }
        },
    );
}

impl From<Fog3d> for ResolvedFog {
    fn from(fog: Fog3d) -> Self {
        let (mode, density) = match fog.mode {
            FogMode3d::Linear { start, end } => (ResolvedFogMode::Linear { start, end }, 0.),
            FogMode3d::Exponential { density } => (ResolvedFogMode::Exponential, density),
            FogMode3d::ExponentialSquared { density } => {
                (ResolvedFogMode::ExponentialSquared, density)
            }
        };
        Self {
            mode,
            settings: FogVolumeSettings {
                density,
                color: fog.color,
                base_height: fog.base_height,
                height_falloff: fog.height_falloff,
                sun_scattering: fog.sun_scattering,
            },
        }
    }
}
impl From<ResolvedFog> for Fog3d {
    fn from(fog: ResolvedFog) -> Self {
        let FogVolumeSettings {
            density,
            color,
            base_height,
            height_falloff,
            sun_scattering,
        } = fog.settings;
        let mode = match fog.mode {
            ResolvedFogMode::Linear { start, end } => FogMode3d::Linear { start, end },
            ResolvedFogMode::Exponential => FogMode3d::Exponential { density },
            ResolvedFogMode::ExponentialSquared => FogMode3d::ExponentialSquared { density },
        };
        Self {
            mode,
            color,
            base_height,
            height_falloff,
            sun_scattering,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nara_core::Color;
    use nara_ecs::bevy_ecs::schedule::Schedule;
    use nara_render_core::{
        Extent2d, ExtractedView, RenderViewId, ViewLoadOp, ViewMapping3d, ViewportRect,
    };

    #[test]
    fn compose_caches_global_godrays_query_across_frames() {
        let mut world = World::new();
        world.init_resource::<ViewOverrides<ResolvedAtmosphere>>();
        world.init_resource::<ViewVolumeWeights>();
        world.init_resource::<ActiveCameraLenses>();
        world.init_resource::<VolumeDiagnostics>();
        let camera = world.spawn(Camera::pbr_3d()).id();
        let viewport = ViewportRect::from_extent(Extent2d::new(16, 16).unwrap()).unwrap();
        let view_id = RenderViewId::try_acquire().unwrap();
        let mut extracted = ExtractedViews::default();
        extracted.push(ExtractedView {
            view_layers: Default::default(),
            id: view_id,
            camera_entity: camera,
            target: nara_render_core::RenderTarget::PrimaryWindow,
            viewport,
            mapping: ViewMapping3d::new(nara_core::Mat4::IDENTITY)
                .unwrap()
                .into(),
            order: 0,
            load: ViewLoadOp::Clear(Color::BLACK),
        });
        world.insert_resource(extracted);

        let global = world
            .spawn(VolumetricGodrays3d {
                enabled: true,
                intensity: 0.75,
                ..Default::default()
            })
            .id();

        let mut schedule = Schedule::default();
        schedule.add_systems(compose);

        for (generation, expected) in [Some(0.75), Some(1.25), None].into_iter().enumerate() {
            if let Some(intensity) = expected {
                world
                    .get_mut::<VolumetricGodrays3d>(global)
                    .unwrap()
                    .intensity = intensity;
            } else {
                world.entity_mut(global).remove::<VolumetricGodrays3d>();
            }
            world
                .resource_mut::<ViewOverrides<ResolvedAtmosphere>>()
                .begin(generation as u64 + 1);
            schedule.run(&mut world);
            let resolved = world
                .resource::<ViewOverrides<ResolvedAtmosphere>>()
                .pending(view_id)
                .cloned()
                .unwrap();
            assert_eq!(resolved.godrays.map(|g| g.intensity), expected);
            assert_eq!(global_godrays(&world).map(|g| g.intensity), expected);
        }
    }
}
