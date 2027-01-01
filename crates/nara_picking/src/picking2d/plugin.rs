use super::{
    PointerPickEvent2d, RayPickHit2d,
    dispatch::{PickWindows2d, capture_window_focus, dispatch_2d_picks, rebase_pointer_routes},
    sources::PickSources,
};
use crate::{
    origin::{self, CaptureRebase},
    pointer::PointerRoutes,
};
use nara_app::{
    App,
    CoreStage::{Extract, First},
    FrameIngress, FrameIntent, Plugin, PluginCategory, PluginDeclaration, PluginError, PluginId,
};
use nara_ecs::{
    IntoScheduleConfigs, Res, ResMut,
    bevy_ecs::system::{ParamBuilder, SystemParamBuilder},
};
use nara_input::{INPUT_PLUGIN_ID, InputSet};
use nara_render_frame::PresentedSpritePicks2d;
use nara_render_frame::view::{AdditionalViews, RenderExtractSet, ViewDimension};
use nara_scene::{
    WorldOriginOffset3d, WorldOriginRebase,
    spatial::{OriginRebaseHandlerSet, SpatialExtractSet},
};

pub const RAY_PICK_2D_PLUGIN_ID: PluginId = PluginId::new("nara.picking-2d");

/// Routes unconsumed pointer edges through presented 2D views and emits [`PointerPickEvent2d`]
/// in [`InputSet::PickWorld`] after UI and cross-dimension topmost-view arbitration.
#[derive(Clone, Copy, Debug, Default)]
pub struct RayPick2dPlugin;

impl Plugin for RayPick2dPlugin {
    fn declaration() -> &'static PluginDeclaration {
        const DECLARATION: PluginDeclaration =
            PluginDeclaration::new(RAY_PICK_2D_PLUGIN_ID, PluginCategory::Input)
                .with_rollback_compatibility(nara_app::RollbackCompatibility::PresentationOnly)
                .requires_plugins(&[INPUT_PLUGIN_ID]);
        &DECLARATION
    }

    fn build(&self, app: &mut App) -> Result<(), PluginError> {
        origin::install(app)?;
        let dispatch = || {
            (
                ParamBuilder,
                ParamBuilder,
                PickSources::builder(),
                ParamBuilder,
                ParamBuilder,
                ParamBuilder,
            )
                .build_system(dispatch_2d_picks)
        };
        app.init_resource::<PickWindows2d>()?
            .init_resource::<PointerRoutes<RayPickHit2d>>()?
            .init_resource::<PresentedSpritePicks2d>()?
            .init_resource::<super::presented::ManualCapture>()?
            .add_message::<PointerPickEvent2d>()?
            .add_systems(
                WorldOriginRebase,
                rebase_pointer_routes
                    .after(CaptureRebase)
                    .in_set(OriginRebaseHandlerSet::Picking)
                    .in_set(crate::PickRebase2d),
            )?
            .configure_sets(
                Extract,
                RenderExtractSet::Views.in_set(SpatialExtractSet::MergeViews),
            )?
            .add_systems(
                Extract,
                publish_pick_origin
                    .after(SpatialExtractSet::FlatViews)
                    .before(SpatialExtractSet::MergeViews)
                    .in_set(RenderExtractSet::AdditionalViews),
            )?
            .add_systems(
                First,
                (
                    capture_window_focus
                        .before(FrameIngress)
                        .before(InputSet::ProjectInput),
                    (super::tilemap::sync_layers, dispatch())
                        .chain()
                        .in_set(InputSet::PickWorld),
                ),
            )?
            .add_systems(
                FrameIntent,
                (
                    capture_window_focus.before(InputSet::ProjectInput),
                    (super::tilemap::sync_layers, dispatch())
                        .chain()
                        .in_set(InputSet::PickWorld),
                ),
            )?;
        Ok(())
    }
}

fn publish_pick_origin(
    views: Option<ResMut<AdditionalViews>>,
    origin: Option<Res<WorldOriginOffset3d>>,
) {
    if let (Some(mut views), Some(origin)) = (views, origin)
        && views
            .views(ViewDimension::TwoD)
            .is_some_and(|views| !views.is_empty())
    {
        views.set_world_origin_offset(origin.accumulated_offset);
    }
}
