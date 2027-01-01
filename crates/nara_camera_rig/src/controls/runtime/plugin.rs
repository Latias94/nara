use super::{checkpoint::*, cursor::CursorGrabLeases, pbr_override::*, step::*};
use crate::{
    CameraBrain, OrbitCamera3d, OrbitCameraState3d, RigDiagnostics, RigIssue, SpringArm3d,
    SpringArmState3d,
    director::{
        advance_camera_frame, commit_camera_history, publish_brain_poses,
        queue_fixed_timeline_cuts, rebase_brains, refresh_presented_lenses, resample_active_brains,
    },
    exact_step, follow,
    optics::{sync_lens_dof, sync_lens_projection},
    shake,
};
use nara_app::{App, CoreStage, Plugin, PluginCategory, PluginDeclaration, PluginError, PluginId};
use nara_ecs::{Entity, IntoScheduleConfigs, Query, Res, ResMut, With, bevy_ecs};
use nara_input::INPUT_PLUGIN_ID;
use nara_render_data::{Camera, CameraBinding, CameraPipelines};
use nara_render_frame::view_values::CameraCanvasSet;
use nara_scene::{
    WorldOriginRebase,
    spatial::{
        InheritedVisibility, OriginRebaseHandlerSet, SpatialExtractSet, SpatialFixedSet, SpatialSet,
    },
};

/// Installs the stock camera controller systems. Add a rig alongside [`Camera`] on a scene
/// root. Combine [`OrbitCamera3d`] with [`SpringArm3d`] to damp and sweep the orbit's desired
/// view. In this configuration the orbit owns angles and distance, the arm adds its pivot
/// offset and collision response, and the orbit's authored target takes precedence.
///
/// Enabled, visible rigs advance once per elapsed frame or exact fixed step. Wheel zoom requires
/// a known logical pointer position.
/// Follow targets should be written before the corresponding scene spatial propagation.
/// Stock fly and orbit controls see only the selected seat's unconsumed input in the target window.
/// Use [`crate::CameraInputTarget::viewport`] when rigs share a window and seat.
/// [`CameraBrain`] directs the presentation pose of cameras and their descendants. The rig
/// supplies its fallback pose. [`crate::CameraShake`] offsets the extracted view.
#[derive(Clone, Copy, Debug, Default)]
pub struct CameraRigPlugin;

/// Stable ID for the unified camera controller plugin.
pub const CAMERA_RIG_PLUGIN_ID: PluginId = PluginId::new("nara.camera-rig");

impl Plugin for CameraRigPlugin {
    fn declaration() -> &'static PluginDeclaration {
        const DECLARATION: PluginDeclaration =
            PluginDeclaration::new(CAMERA_RIG_PLUGIN_ID, PluginCategory::Render)
                .with_rollback_compatibility(nara_app::RollbackCompatibility::PresentationOnly)
                .requires_plugins(&[
                    INPUT_PLUGIN_ID,
                    nara_scene::spatial::SPATIAL_PLUGIN_ID,
                    // Mixed builds also support PBR-only apps. The installed pipeline mask
                    // rejects Flat activation when no Flat producer has been installed.
                    #[cfg(all(feature = "2d", not(feature = "3d")))]
                    PluginId::new("nara.flat-views"),
                ]);
        &DECLARATION
    }

    fn build(&self, app: &mut App) -> Result<(), PluginError> {
        crate::input::install(app)?;
        nara_render_data::install_camera_preparation(app)?;
        #[cfg(feature = "3d")]
        {
            nara_render_frame::CanvasCandidate::install(app)?;
            nara_render_data_3d::install_pbr_view_extraction(app)?;
            app.init_resource::<crate::ViewOcclusionFades3d>()?
                .init_resource::<crate::occlusion::ManagedCameras>()?;
        }
        // A renderer normally places the shared view merge after the override producers.
        #[cfg(not(any(feature = "2d", feature = "3d")))]
        app.configure_sets(
            CoreStage::Extract,
            nara_render_frame::view::RenderExtractSet::Views.in_set(SpatialExtractSet::MergeViews),
        )?;
        follow::install_follow(app)?;
        app.init_resource::<crate::ResolvedCameraLenses>()?;
        app.init_resource::<RigDiagnostics>()?
            .init_resource::<crate::ViewVolumeObservers>()?;
        app.register_required_components::<OrbitCamera3d, OrbitCameraState3d>(
            CAMERA_RIG_PLUGIN_ID,
        )?;
        app.register_required_components::<SpringArm3d, SpringArmState3d>(CAMERA_RIG_PLUGIN_ID)?;
        app.init_resource::<CursorGrabLeases>()?;
        app.init_resource::<RigPoseWrites>()?;
        app.init_resource::<PreparedCameraFrame>()?
            .register_presentation_resource_checkpoint::<PreparedCameraFrame>()?;
        app.init_resource::<crate::CameraPresentationPoses>()?;
        app.init_resource::<nara_scene::spatial::AudioListenerPoses3d>()?;
        shake::install(app)?;
        #[cfg(feature = "3d")]
        let pbr = nara_render_frame::PbrViewSet::PrepareOverrides;
        #[cfg(not(feature = "3d"))]
        let pbr = SpatialExtractSet::PbrViews;
        // Feature unification can enable 2D in a PBR-only app without FlatViewPlugin.
        let flat = follow::prepare_flat
            .after(advance_unprepared_camera_frame)
            .in_set(SpatialExtractSet::FlatViews);
        #[cfg(feature = "2d")]
        let flat = flat.in_set(nara_render_frame::FlatViewSet::PrepareOverrides);
        app.add_systems(CoreStage::First, clear_diagnostics)?
            .add_systems(
                CoreStage::Extract,
                crate::volumes::publish_weights.in_set(nara_render_data::AtmosphereSet::Weights),
            )?
            .add_systems(CoreStage::Extract, flat)?
            .add_systems(
                CoreStage::Extract,
                (require_pipelines, restore_telephoto_projection)
                    .chain()
                    .after(SpatialSet::ExtractPropagate)
                    .before(CameraCanvasSet::Collect),
            )?
            .add_systems(
                CoreStage::FixedUpdate,
                (
                    require_pipelines,
                    follow::advance_fixed_controls.run_if(exact_step),
                )
                    .chain()
                    .in_set(SpatialFixedSet::CameraControls),
            )?
            .add_systems(
                WorldOriginRebase,
                (
                    require_pipelines,
                    follow::rebase_tracking,
                    rebase_orbit_focus,
                    rebase_rig_state,
                    refresh_rebased_rigs,
                    rebase_brains,
                    refresh_rebased_camera_frame,
                )
                    .chain()
                    .in_set(OriginRebaseHandlerSet::Cameras),
            )?
            .add_systems(
                CoreStage::PostUpdate,
                (
                    (
                        require_pipelines,
                        follow::ensure_rig_state,
                        follow::advance_frame_controls,
                        maintain_rig_state,
                        advance_frame_rigs,
                        propagate_rig_poses,
                    )
                        .chain()
                        .in_set(SpatialSet::CameraRig),
                    (
                        require_pipelines,
                        check_brains,
                        advance_camera_frame,
                        publish_brain_poses,
                        refresh_presented_lenses,
                        mark_camera_frame_prepared,
                    )
                        .chain()
                        .in_set(SpatialSet::CameraBrain),
                ),
            )?
            .add_systems(
                CoreStage::FixedUpdate,
                (
                    require_pipelines,
                    (maintain_rig_state, advance_fixed_rigs, propagate_rig_poses)
                        .chain()
                        .run_if(exact_step)
                        .run_if(has_rigs_or_leases),
                    check_brains,
                    sync_lens_projection,
                    queue_fixed_timeline_cuts,
                    resample_active_brains::<false>.run_if(has_brains),
                    publish_brain_poses,
                    refresh_presented_lenses,
                    #[cfg(feature = "3d")]
                    crate::occlusion::update_fades.run_if(exact_step),
                    mark_camera_frame_prepared.run_if(exact_step),
                )
                    .chain()
                    .in_set(SpatialFixedSet::CameraSolve),
            )?
            .add_systems(
                CoreStage::Extract,
                (
                    check_brains,
                    follow::ensure_rig_state,
                    follow::advance_frame_controls,
                    maintain_rig_state,
                )
                    .chain()
                    .after(CameraCanvasSet::Resolve)
                    .before(SpatialExtractSet::Sky),
            )?
            .add_systems(
                CoreStage::Extract,
                (advance_frame_rigs, propagate_rig_poses)
                    .chain()
                    .after(maintain_rig_state)
                    .after(SpatialSet::ExtractPropagate)
                    .before(SpatialExtractSet::Sky),
            )?
            .add_systems(
                CoreStage::Extract,
                (
                    advance_unprepared_camera_frame,
                    commit_camera_history,
                    publish_brain_poses,
                    refresh_presented_lenses,
                    shake::maintain_shake_state,
                    sync_lens_dof,
                    #[cfg(feature = "3d")]
                    publish_pbr_lenses,
                    prepare_overrides,
                    #[cfg(feature = "3d")]
                    crate::occlusion::update_fades,
                    mark_camera_frame_prepared,
                )
                    .chain()
                    .in_set(pbr),
            )?;
        crate::register(app)
    }

    fn finish(&self, app: &mut App) -> Result<(), PluginError> {
        // All build hooks (including the strict publisher) precede finish, even
        // when the application installs the timeline after the camera plugin.
        if app
            .world()
            .contains_resource::<nara_animation::timeline::TimelineOutputs>()
        {
            app.on_fixed_commit(crate::director::commit_strict_cuts);
        }
        Ok(())
    }
}

fn has_brains(brains: Query<(), With<CameraBrain>>) -> bool {
    !brains.is_empty()
}

// Runtime-only tools can evaluate both pipelines without installing view producers.
fn require_pipelines(
    installed: Option<Res<CameraPipelines>>,
    cameras: Query<(
        &Camera,
        Option<&CameraBinding>,
        Option<&InheritedVisibility>,
    )>,
) -> nara_ecs::SystemResult {
    #[cfg(not(any(feature = "2d", feature = "3d")))]
    if installed.is_none() {
        return Ok(());
    }
    let empty = CameraPipelines::default();
    let pipelines = installed.as_deref().unwrap_or(&empty);
    for (camera, binding, visibility) in &cameras {
        if camera.is_active(binding, visibility, false) {
            pipelines
                .require(camera.kind())
                .map_err(bevy_ecs::error::BevyError::error)?;
        }
    }
    Ok(())
}

fn clear_diagnostics(mut diagnostics: ResMut<RigDiagnostics>) {
    diagnostics.0.clear();
}
type BrainBindings<'w, 's> = Query<
    'w,
    's,
    (
        Entity,
        &'static mut CameraBrain,
        Option<(
            &'static Camera,
            &'static nara_render_frame::CameraViewIdentity<Camera>,
        )>,
    ),
>;

fn check_brains(mut brains: BrainBindings, mut diagnostics: ResMut<RigDiagnostics>) {
    for (e, mut brain, physical) in &mut brains {
        if let Some((camera, identity)) = physical {
            brain.bind_camera(camera, identity.incarnation());
        } else {
            brain.unbind_camera();
            diagnostics.report(e, RigIssue::MissingPhysicalCamera);
        }
    }
}
