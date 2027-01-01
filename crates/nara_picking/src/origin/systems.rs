use super::{
    OriginHistory,
    extract::mark_pending,
    receipts::{Receipts, reconcile},
    types::Capture,
};
#[cfg(feature = "2d")]
use crate::picking2d::presented::TileCapture;
use nara_app::{App, PluginError};
use nara_core::Vec3;
#[cfg(feature = "2d")]
use nara_ecs::bevy_ecs::system::{ParamBuilder, SystemParamBuilder};
use nara_ecs::{
    Entity, IntoScheduleConfigs, Query, Res, ResMut, Resource, bevy_ecs::entity::Entities,
};
use nara_render_frame::{ViewOverrides, view_values::CameraCanvasSet};
use nara_scene::{
    WorldOriginRebase, WorldOriginRebaseEvent, WorldOriginRebasePoses3d,
    spatial::{GlobalTransform, OriginRebaseHandlerSet},
};
use std::sync::Arc;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, nara_ecs::SystemSet)]
pub(crate) struct CaptureRebase;

#[derive(Default, Resource)]
struct Installed;

pub(crate) fn install(app: &mut App) -> Result<(), PluginError> {
    if !app.world().contains_resource::<Installed>() {
        #[cfg(feature = "2d")]
        let reconcile_system =
            || (ParamBuilder, ParamBuilder, TileCapture::builder()).build_system(reconcile);
        #[cfg(not(feature = "2d"))]
        let reconcile_system = || reconcile;
        #[cfg(feature = "2d")]
        let mark_pending = (
            ParamBuilder,
            ParamBuilder,
            ParamBuilder,
            ParamBuilder,
            ParamBuilder,
            ParamBuilder,
            (TileCapture::builder(), ParamBuilder, ParamBuilder),
        )
            .build_system(mark_pending);
        let freeze = mark_pending
            .in_set(CameraCanvasSet::Freeze)
            .after(CameraCanvasSet::Merge)
            .after(nara_scene::spatial::SpatialExtractSet::PublishViews)
            .after(nara_render_data::AtmosphereFreezeSet::Reset)
            .after(nara_render_data::AtmosphereFreezeSet::Capture);
        app.init_resource::<OriginHistory>()?
            .init_resource::<Installed>()?
            .init_resource::<ViewOverrides<Arc<Capture>>>()?
            .add_systems(
                nara_app::CoreStage::First,
                reconcile_system().before(nara_app::FrameIngress),
            )?
            .add_systems(
                nara_app::FrameIntent,
                reconcile_system().before(nara_input::InputSet::ProjectInput),
            )?
            .add_systems(
                nara_app::CoreStage::FixedUpdate,
                remember_origin
                    .in_set(nara_app::FixedUpdateSet::Finalize)
                    .after(nara_scene::spatial::SpatialFixedSet::CameraSolve)
                    .before(nara_scene::spatial::WorldOriginRebaseSet),
            )?
            .add_systems(
                nara_app::CoreStage::PostUpdate,
                remember_origin
                    .after(nara_scene::spatial::SpatialSet::CameraBrain)
                    .before(nara_scene::spatial::WorldOriginRebaseSet),
            )?
            .add_systems(nara_app::CoreStage::Extract, freeze)?
            .add_systems(
                WorldOriginRebase,
                capture_rebase
                    .in_set(CaptureRebase)
                    .in_set(OriginRebaseHandlerSet::Picking),
            )?;
    }
    Ok(())
}

fn capture_rebase(
    entities: Query<Entity, nara_ecs::With<GlobalTransform>>,
    event: Res<WorldOriginRebaseEvent>,
    poses: Res<WorldOriginRebasePoses3d>,
    mut history: ResMut<OriginHistory>,
    live: &Entities,
    receipts: Receipts,
) {
    history.reconcile(&receipts);
    history.advance(
        event.accumulated_offset,
        (-event.delta).as_dvec3().to_array(),
        entities.iter().filter_map(|entity| {
            // Cancel the large nominal shift inside the pose calculation. Only
            // the small hierarchy residual crosses the f32 return boundary.
            let residual = poses.translate_position(entity, event.delta, Vec3::splat(f32::NAN));
            (!residual.is_nan()).then_some((
                entity,
                (residual.as_dvec3() - event.delta.as_dvec3()).to_array(),
            ))
        }),
    );
    // A departure may be a despawn rather than a temporary loss of the pose.
    for sample in &mut history.samples {
        sample
            .changes
            .retain(|entity, _| live.contains_spawned(*entity));
    }
}

fn remember_origin(
    origin: Option<Res<nara_scene::WorldOriginOffset3d>>,
    mut history: ResMut<OriginHistory>,
) {
    if let Some(origin) = origin {
        history.offset = origin.accumulated_offset;
    }
}
