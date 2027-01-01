use crate::{
    CameraBrain,
    director::{advance_camera_frame, publish_brain_poses, resample_camera_frame},
};
use nara_app::RealTime;
use nara_ecs::{Entity, Has, Res, ResMut, Resource, World};
use nara_render_data::{Camera, CameraBinding};
use nara_scene::spatial::InheritedVisibility;
use std::collections::HashMap;

#[derive(Default, Resource)]
pub(super) struct PreparedCameraFrame(pub(super) Option<u64>);

// The frame and its directors are reversible presentation state. They have no
// simulation owners or values to contribute to the fixed digest.
impl nara_app::FixedResourceCheckpoint for PreparedCameraFrame {
    const KEY: &'static str = "camera-rig.presentation";

    fn encode(&self, _: &World, _: &mut nara_app::FixedBytes<'_>) {}

    fn capture(
        &self,
        world: &World,
    ) -> Result<nara_app::FixedCapturedResource, nara_app::FixedCheckpointError> {
        type All = nara_ecs::Allow<nara_ecs::Disabled>;
        let frame = self.0;
        let mut saved = HashMap::new();
        if let Some(mut query) = world.try_query_filtered::<(Entity, &CameraBrain), All>() {
            saved.extend(query.iter(world).map(|(e, brain)| (e, brain.checkpoint())));
        }
        Ok(nara_app::FixedCapturedResource {
            preflight: None,
            restore: Box::new(move |world, phase| {
                if phase == nara_app::FixedRestorePhase::Finalize {
                    world.resource_mut::<PreparedCameraFrame>().0 = frame;
                    // Camera lifetimes belong to the host. Clear newly created directors
                    // without resurrecting any cameras removed since the snapshot.
                    for (entity, mut brain, physical, binding, visibility, disabled) in world
                        .query_filtered::<(
                            Entity,
                            &mut CameraBrain,
                            Option<(&Camera, &nara_render_frame::CameraViewIdentity<Camera>)>,
                            Option<&CameraBinding>,
                            Option<&InheritedVisibility>,
                            Has<nara_ecs::Disabled>,
                        ), All>()
                        .iter_mut(world)
                    {
                        if let Some(state) = saved.get(&entity)
                            && let Some((camera, identity)) = physical
                            && CameraBrain::matches_camera(state, camera, identity.incarnation())
                            && camera.is_active(binding, visibility, disabled)
                        {
                            brain.restore_checkpoint(state);
                        } else {
                            brain.unbind_camera();
                        }
                    }
                    // Listeners and descendants must immediately stop observing an
                    // abandoned branch, even before another tick or display frame.
                    world
                        .run_system_cached::<(), _, _>(publish_brain_poses)
                        .map_err(
                            |_| nara_app::FixedCheckpointError::ResourceRestoreMismatch {
                                resource: Self::KEY,
                                reason: "could not republish camera poses",
                            },
                        )?;
                }
                Ok(())
            }),
        })
    }
}

pub(super) fn mark_camera_frame_prepared(
    now: Res<RealTime>,
    mut frame: ResMut<PreparedCameraFrame>,
) {
    frame.0 = Some(now.frame);
}

pub(super) fn advance_unprepared_camera_frame(world: &mut World) -> nara_ecs::SystemResult {
    if world.resource::<PreparedCameraFrame>().0 == Some(world.resource::<RealTime>().frame) {
        resample_camera_frame(world)
    } else {
        advance_camera_frame(world)
    }
}
