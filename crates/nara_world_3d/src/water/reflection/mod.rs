use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, Weak};

use nara_app::{App, CoreStage, PluginError};
use nara_asset::Handle;
use nara_core::{Color, Mat4, Vec3, Vec4, ViewMapping3d, ViewportRect};
use nara_ecs::{
    CachedQuery, Component, Entity, IntoScheduleConfigs, Query, Res, ResMut, Resource, World,
    bevy_ecs::{lifecycle::HookContext, world::DeferredWorld},
};
use nara_render_3d::{
    AtmosphericSky3d, AutoExposure3d, Camera, CameraCut3d, CameraEntityExclusions3d,
    CameraLightingCut3d, EnvironmentMap, EnvironmentSettings3d, Fog3d, ProceduralSky, Skybox,
};
use nara_render_core::RenderFramePacketExt;
use nara_render_core::{
    Extent2d, ExtractedView, ImageTargetState, PostProcessMode, RenderFramePacket,
    RenderFrameSourceGeneration, RenderImage2d, RenderImagePacket, RenderImageTargets,
    RenderTarget, RenderTargetDependency, RenderViewId, ViewDimension,
    gpu::{GpuContext, GpuWorkStatus, WgpuImageOutput, WgpuRenderError},
    view::{AdditionalViews, RenderExtractSet},
};
use nara_render_data::RenderLayers;
use nara_render_data_3d::TemporalJitter3d;
use nara_scene::{
    WorldOriginRebase, WorldOriginRebaseEvent, WorldOriginRebasePoses3d,
    components::EnvironmentMapSource,
    spatial::{GlobalTransform, InheritedVisibility, OriginRebaseHandlerSet, SpatialSet},
};
use thiserror::Error;

use super::{EnvironmentSnapshot3d, Surface, SurfaceFrustum, Water3d, water_visible};

mod cadence;
mod history;
mod projection;
mod rig;
pub use cadence::PlanarReflectionRefreshPolicy;
use cadence::*;
pub use history::WaterPlanarReflections;
pub(super) use history::{CachedReflectionOutput, PlanarReflection, ReflectionHistoryCache};
pub use projection::*;
pub use rig::*;
type ReflectionReceiverQuery = (
    Entity,
    &'static Water3d,
    &'static WaterPlanarReflection,
    Option<&'static GlobalTransform>,
    Option<&'static InheritedVisibility>,
);

#[derive(Default)]
struct ReflectionReceivers {
    surfaces: Vec<Surface<Water3d>>,
    exclusions: Vec<Entity>,
}

#[derive(Default, Resource)]
struct ManagedPlanarReflections {
    rigs_query: CachedQuery<(Entity, &'static WaterPlanarReflectionRig3d)>,
    owned_cameras_query: CachedQuery<
        (Entity, &'static OwnedPlanarReflectionCamera),
        nara_ecs::Allow<nara_ecs::Disabled>,
    >,
    receivers_query: CachedQuery<ReflectionReceiverQuery>,
    all_rigs: CachedQuery<&'static WaterPlanarReflectionRig3d, nara_ecs::Allow<nara_ecs::Disabled>>,
    active_consumers: HashMap<Handle<RenderImage2d>, RenderTarget>,
    owned_cameras: HashMap<Handle<RenderImage2d>, Entity>,
    cadence: HashMap<Handle<RenderImage2d>, ReflectionCadenceState>,
    rigs_scratch: Vec<(Entity, WaterPlanarReflectionRig3d)>,
    receivers: HashMap<Handle<RenderImage2d>, ReflectionReceivers>,
    seen_images: HashSet<Handle<RenderImage2d>>,
    seen_views: HashSet<RenderViewId>,
    extra_views: Vec<ExtractedView>,
}

pub(crate) fn install_planar_reflection_extraction(app: &mut App) -> Result<(), PluginError> {
    app.init_resource::<ManagedPlanarReflections>()?
        .init_resource::<RenderImageTargets>()?
        // Reflection cameras require both resolved canvas extents and propagated sky lights.
        .configure_sets(
            CoreStage::Extract,
            nara_render_core::CameraCanvasSet::Resolve
                .before(nara_scene::spatial::SpatialExtractSet::Sky),
        )?
        .add_systems(
            WorldOriginRebase,
            rebase_planar_reflection_rigs
                .in_set(OriginRebaseHandlerSet::World)
                .after(crate::interactors::rebase_interactors),
        )?
        .add_systems(
            CoreStage::Extract,
            extract_planar_reflections
                .in_set(RenderExtractSet::AdditionalViews)
                .in_set(SpatialSet::PlanarReflectionViews),
        )?;
    Ok(())
}

fn rebase_planar_reflection_rigs(
    event: Res<WorldOriginRebaseEvent>,
    poses: Res<WorldOriginRebasePoses3d>,
    mut rigs: Query<(Entity, &mut WaterPlanarReflectionRig3d)>,
    mut managed: Option<ResMut<ManagedPlanarReflections>>,
) {
    for (entity, mut rig) in &mut rigs {
        let plane_origin = poses.translate_position(entity, rig.plane_origin, -event.delta);
        if plane_origin != rig.plane_origin {
            rig.plane_origin = plane_origin;
        }
    }
    if let Some(managed) = managed.as_deref_mut() {
        managed.cadence.clear();
    }
}

impl ManagedPlanarReflections {
    fn stale_images(&self) -> Vec<Handle<RenderImage2d>> {
        let mut images: Vec<_> = self
            .active_consumers
            .keys()
            .chain(self.owned_cameras.keys())
            .copied()
            .filter(|image| !self.seen_images.contains(image))
            .collect();
        images.sort_unstable_by_key(|image| {
            (
                self.owned_cameras.get(image).map(|camera| camera.to_bits()),
                *image,
            )
        });
        images.dedup();
        images
    }
}

fn extract_planar_reflections(world: &mut World) {
    let mut managed = world
        .remove_resource::<ManagedPlanarReflections>()
        .unwrap_or_default();
    managed.rigs_scratch.clear();
    managed.rigs_scratch.extend(
        managed
            .rigs_query
            .iter(world)
            .filter(|(_, rig)| {
                valid_producer(world, rig)
                    && world.get::<nara_ecs::Disabled>(rig.camera_entity).is_none()
            })
            .map(|(entity, rig)| (entity, rig.clone())),
    );
    // Also discover owned cameras whose rig was dropped before its first successful extract.
    for (entity, owned) in managed.owned_cameras_query.iter(world) {
        if owned.managed || owned.manual.strong_count() == 0 {
            managed.owned_cameras.entry(owned.image).or_insert(entity);
        }
    }

    if managed.rigs_scratch.is_empty()
        && managed.active_consumers.is_empty()
        && managed.owned_cameras.is_empty()
    {
        world.insert_resource(managed);
        return;
    }

    managed
        .rigs_scratch
        .sort_unstable_by_key(|(entity, _)| *entity);
    managed.seen_images.clear();
    for (_, rig) in &managed.rigs_scratch {
        let image = rig.target.image();
        managed.seen_images.insert(image);
        // An in-place component edit bypasses the insertion hook.
        if let std::collections::hash_map::Entry::Vacant(entry) = managed.owned_cameras.entry(image)
            && let Some(mut producer) =
                world.get_mut::<OwnedPlanarReflectionCamera>(rig.camera_entity)
        {
            producer.managed = true;
            entry.insert(rig.camera_entity);
        }
    }

    let stale_images = managed.stale_images();
    if !stale_images.is_empty() {
        // A disabled rig still owns its producer. Only the default query above may schedule
        // a draw. Look through disabling filters only when an image would be retired.
        managed.seen_images.extend(
            managed
                .all_rigs
                .iter(world)
                .filter(|rig| valid_producer(world, rig))
                .map(|rig| rig.target.image()),
        );
        for image in stale_images {
            let permanent = !managed.seen_images.contains(&image);
            retire_managed_reflection(world, &mut managed, image, permanent);
        }
    }

    if managed.rigs_scratch.is_empty() {
        world.insert_resource(managed);
        return;
    }

    let Some(mut three_d_views) = world
        .get_resource::<AdditionalViews>()
        .and_then(|views| views.views(ViewDimension::ThreeD))
        .map(<[ExtractedView]>::to_vec)
    else {
        for image in managed.seen_images.clone() {
            retire_managed_reflection(world, &mut managed, image, false);
        }
        world.insert_resource(managed);
        return;
    };
    three_d_views.sort_unstable_by_key(|view| (view.order, view.camera_entity, view.id));

    let environment = EnvironmentSnapshot3d::capture(world);
    let wakes = super::wake_count(super::world_interactor_samples(world));
    managed.receivers.retain(|image, group| {
        group.surfaces.clear();
        group.exclusions.clear();
        managed.seen_images.contains(image)
    });
    for (entity, water, binding, pose, visibility) in managed.receivers_query.iter(world) {
        if !managed.seen_images.contains(&binding.0) {
            continue;
        }
        let receivers = managed.receivers.entry(binding.0).or_default();
        receivers.exclusions.push(entity);
        let Some(pose) = pose else {
            continue;
        };
        if visibility.is_some_and(|v| !v.get()) || !water.has_surface() {
            continue;
        }
        let pose = world
            .get_resource::<nara_render_data::CameraPresentationPoses>()
            .map_or_else(|| pose.affine(), |poses| poses.resolve(entity, pose));
        if let Some(surface) = Surface::new(entity, *water, pose) {
            receivers.surfaces.push(surface);
        }
    }

    enum ExtractedRigOutcome {
        Refreshed(
            Box<PlanarReflectionView3d>,
            Option<ReflectionCadenceSnapshot>,
        ),
        Reused(PlanarReflection),
    }

    managed.seen_images.clear();
    managed.seen_views.clear();
    managed.extra_views.clear();
    let views: Vec<_> = three_d_views
        .iter()
        .filter(|v| {
            world
                .get::<PlanarReflectionGuard>(v.camera_entity)
                .is_none()
        })
        .map(|v| {
            (
                v,
                nara_render_3d::ViewVisibility::capture(world, v),
                SurfaceFrustum::new(v),
            )
        })
        .collect();
    let rigs_len = managed.rigs_scratch.len();
    for idx in 0..rigs_len {
        let (owner, rig) = &managed.rigs_scratch[idx];
        let image = rig.target.image();
        if !managed.seen_images.insert(image) || !managed.seen_views.insert(rig.view_id) {
            continue;
        }
        // Remove our previous edge before checking independent same-frame readers.
        let external = if let Some(mut targets) = world.get_resource_mut::<RenderImageTargets>() {
            if let Some(consumer) = managed.active_consumers.remove(&image) {
                targets.remove_dependency(RenderTargetDependency {
                    producer: image,
                    consumer,
                });
            }
            targets.has_dependents(image)
        } else {
            false
        };
        let forced = external || world.get::<AlwaysRenderPlanarReflection>(*owner).is_some();
        let interval = rig.refresh_policy.effective_interval();
        let receivers = managed.receivers.get(&image);
        let mut outcome = None;
        for &(view, ref visibility, ref frustum) in &views {
            if view.camera_entity == rig.camera_entity
                || view.target == RenderTarget::Image(image)
                || view.id == rig.view_id
            {
                continue;
            }
            if !forced
                && !receivers
                    .into_iter()
                    .flat_map(|group| &group.surfaces)
                    .any(|surface| {
                        visibility.sees(surface.entity, surface.component.render_layers)
                            && frustum
                                .as_ref()
                                .is_none_or(|f| water_visible(f, surface, environment, wakes))
                    })
            {
                continue;
            }
            let Ok(plan) = plan_planar_reflection_view(world, view, rig) else {
                continue;
            };
            let exclusions = reflection_exclusions(
                world,
                view,
                receivers
                    .into_iter()
                    .flat_map(|group| group.exclusions.iter().copied()),
            );
            let snapshot = capture_cadence_snapshot(world, view, rig, &exclusions);
            if !external
                && interval > 1
                && let Some(snapshot) = snapshot
                && let Some(previous) = managed.cadence.get(&image)
                && previous.can_skip(snapshot, interval)
                && let Some(reused) =
                    world
                        .get_resource::<WaterPlanarReflections>()
                        .and_then(|reflections| {
                            reflections.live_history(image, rig.target.extent(), view.id)
                        })
            {
                outcome = Some(ExtractedRigOutcome::Reused(reused));
                break;
            }
            if let Ok(plan) =
                rig.prepare_extracted_reflection_view(world, view, plan, exclusions, interval > 1)
            {
                outcome = Some(ExtractedRigOutcome::Refreshed(Box::new(plan), snapshot));
                break;
            }
        }

        match outcome {
            Some(ExtractedRigOutcome::Refreshed(plan, snapshot)) => {
                let mut targets = world.get_resource_or_init::<RenderImageTargets>();
                targets.insert(plan.target);
                targets.set_state(image, ImageTargetState::Active);
                targets.add_dependency(plan.dependency);
                managed
                    .active_consumers
                    .insert(image, plan.dependency.consumer);
                if interval > 1
                    && let Some(snapshot) = snapshot
                {
                    managed.cadence.insert(
                        image,
                        ReflectionCadenceState {
                            snapshot,
                            skipped_frames: 0,
                        },
                    );
                } else {
                    managed.cadence.remove(&image);
                }
                managed.extra_views.push(plan.view);
            }
            Some(ExtractedRigOutcome::Reused(reused)) => {
                if let Some(state) = managed.cadence.get_mut(&image) {
                    state.skipped_frames = state.skipped_frames.saturating_add(1);
                }
                if let Some(mut targets) = world.get_resource_mut::<RenderImageTargets>() {
                    targets.set_state(image, ImageTargetState::Retained);
                }
                world
                    .get_resource_or_init::<WaterPlanarReflections>()
                    .0
                    .insert(image, reused);
            }
            None => {
                retire_managed_reflection(world, &mut managed, image, false);
            }
        }
    }

    if !managed.extra_views.is_empty() {
        world
            .resource_mut::<AdditionalViews>()
            .extend(ViewDimension::ThreeD, managed.extra_views.drain(..));
    }
    world.insert_resource(managed);
}

fn retire_managed_reflection(
    world: &mut World,
    managed: &mut ManagedPlanarReflections,
    image: Handle<RenderImage2d>,
    permanent: bool,
) {
    managed.cadence.remove(&image);
    if let Some(mut targets) = world.get_resource_mut::<RenderImageTargets>() {
        if let Some(prev_consumer) = managed.active_consumers.remove(&image) {
            targets.remove_dependency(RenderTargetDependency {
                producer: image,
                consumer: prev_consumer,
            });
        }
        // A registered external reader still needs a packet even if the rig
        // has no eligible source view. An active target clears without views.
        let state = if permanent {
            ImageTargetState::Removed
        } else if targets.has_dependents(image) {
            ImageTargetState::Active
        } else {
            ImageTargetState::Dormant
        };
        targets.set_state(image, state);
    } else {
        managed.active_consumers.remove(&image);
    }
    if let Some(mut reflections) = world.get_resource_mut::<WaterPlanarReflections>() {
        reflections.remove(image);
    }
    if permanent
        && let Some(camera) = managed.owned_cameras.remove(&image)
        && world
            .get::<OwnedPlanarReflectionCamera>(camera)
            .is_some_and(|owned| owned.image == image)
    {
        let _ = world.despawn(camera);
    }
}

#[cfg(test)]
#[path = "../../../tests/unit/water_reflection.rs"]
mod tests;
