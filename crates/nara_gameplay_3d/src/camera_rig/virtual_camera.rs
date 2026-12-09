use nara_app::VirtualTime;
use nara_core::ViewportRect;
use nara_ecs::{Entity, Query, Res};
use nara_render_core::scene3d::Camera3d;
use nara_render_data::camera_effects::CameraCutReader;
pub use nara_render_data::virtual_camera3d::{CameraBrain3d, CameraShot3d, VirtualCamera3d};
use nara_scene::{
    Name, SceneMember,
    spatial::{GlobalTransform3d, InheritedVisibility},
};

type Candidate<'a> = (
    Entity,
    &'a VirtualCamera3d,
    &'a GlobalTransform3d,
    &'a InheritedVisibility,
    Option<&'a Name>,
    Option<&'a SceneMember>,
);
type VirtualCameras3d<'w, 's> = Query<'w, 's, Candidate<'static>>;

fn eligible((_, settings, global, visibility, ..): Candidate<'_>, channel: u32) -> bool {
    if !(settings.enabled && settings.channel == channel && visibility.get()) {
        return false;
    }
    let pose = global.affine();
    let determinant = pose.matrix3.determinant();
    pose.is_finite() && determinant.is_finite() && determinant != 0.0
}

fn priority(&(entity, settings, ..): &Candidate<'_>) -> (std::cmp::Reverse<i32>, u64) {
    (std::cmp::Reverse(settings.priority), entity.to_bits())
}

fn advance_brain(
    brain: &mut CameraBrain3d,
    shots: &VirtualCameras3d<'_, '_>,
    fallback: CameraShot3d,
    delta: f64,
) {
    let channel = brain.channel;
    let default_duration = brain.default_blend_duration;
    let default_easing = brain.default_blend_easing;
    let state = brain.blend_state_mut();
    let live_shot = state.timeline_shot(|entity| {
        let item = shots.get(entity).ok()?;
        eligible(item, channel).then_some(item)
    });
    let (chosen, cut) = live_shot.map_or_else(
        || {
            (
                shots
                    .iter()
                    .filter(|&item| eligible(item, channel))
                    .min_by_key(priority),
                None,
            )
        },
        |(shot, seconds)| (Some(shot), seconds),
    );
    let (entity, shot) = chosen.map_or((None, fallback), |(entity, settings, global, ..)| {
        let unit_viewport = ViewportRect {
            physical_x: 0,
            physical_y: 0,
            physical_width: 1,
            physical_height: 1,
        };
        let projection = settings
            .projection
            .filter(|projection| {
                projection
                    .view_mapping(global.matrix(), unit_viewport)
                    .is_some()
            })
            .unwrap_or(fallback.projection);
        (Some(entity), CameraShot3d::new(global.affine(), projection))
    });
    let (duration, easing) = chosen
        .map(|(_, settings, ..)| settings)
        .filter(|settings| settings.blend_duration.is_finite() && settings.blend_duration > 0.0)
        .map_or((default_duration, default_easing), |settings| {
            (settings.blend_duration, settings.blend_easing)
        });
    let retargeted = state.retarget(
        entity,
        fallback,
        cut.unwrap_or(duration),
        easing,
        cut.is_some(),
    );
    state.advance(
        if retargeted { 0.0 } else { delta },
        shot,
        CameraShot3d::mix,
    );
}

type BrainCameras<'w, 's> = Query<
    'w,
    's,
    (
        &'static Camera3d,
        &'static GlobalTransform3d,
        &'static InheritedVisibility,
        &'static mut CameraBrain3d,
    ),
>;

pub(super) fn advance_brains(
    mut brains: BrainCameras,
    shots: VirtualCameras3d,
    mut cuts: CameraCutReader,
    time: Res<VirtualTime>,
) {
    cuts.for_each(|cut| {
        for (_, _, _, mut brain) in &mut brains {
            if let Some((entity, ..)) = shots
                .iter()
                .filter(|&item @ (entity, _, _, _, name, member)| {
                    eligible(item, brain.channel) && cut.matches(entity, name, member)
                })
                .min_by_key(|(entity, ..)| entity.to_bits())
            {
                brain.blend_state_mut().queue_cut(entity, cut.duration());
            }
        }
    });
    for (camera, global, visibility, mut brain) in &mut brains {
        if camera.enabled && visibility.get() {
            let fallback = CameraShot3d::new(global.affine(), camera.projection);
            advance_brain(&mut brain, &shots, fallback, time.delta.as_secs_f64());
        }
    }
}
