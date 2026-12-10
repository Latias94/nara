use nara_app::VirtualTime;
use nara_core::{Affine3A, Vec3, ViewportRect};
use nara_ecs::{
    Component, Entity, Query, Res,
    bevy_ecs::{lifecycle::Discard, observer::On, world::DeferredWorld},
};
use nara_render_core::scene3d::Camera3d;
use nara_render_data::Projection3d;
use nara_render_data::camera_effects::CameraCutReader;
pub use nara_render_data::virtual_camera3d::{CameraBrain3d, CameraShot3d, VirtualCamera3d};
use nara_scene::{
    Easing, Name, SceneMember,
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

/// Timing needed to restore an active transition when the scene origin moves.
#[derive(Component, Default)]
#[component(clone_behavior = Ignore)]
pub(super) struct CameraBlendTiming3d(Option<BlendTiming>);

#[derive(Clone, Copy)]
struct BlendTiming {
    active: Option<Entity>,
    current: CameraShot3d,
    duration: f32,
    elapsed: f64,
    easing: Easing,
}

impl BlendTiming {
    fn matches(self, brain: &CameraBrain3d) -> bool {
        self.active == brain.active()
            && (self.elapsed / f64::from(self.duration)) as f32 == brain.blend_progress()
            && brain.current_shot().is_some_and(|shot| {
                shot.pose == self.current.pose && shot.projection == self.current.projection
            })
    }
}

pub(super) fn discard_brain_timing(event: On<Discard<CameraBrain3d>>, mut world: DeferredWorld) {
    if let Some(mut timing) = world.get_mut::<CameraBlendTiming3d>(event.entity) {
        timing.0 = None;
    }
}

pub(super) fn rebase_brain(
    brain: &mut CameraBrain3d,
    timing: &mut CameraBlendTiming3d,
    delta: Vec3,
) {
    let tracked = timing.0.filter(|blend| blend.matches(brain));
    let current = brain.current_shot();
    if current.is_none() && brain.blend_progress() == 1.0 {
        return;
    }
    let state = brain.blend_state_mut();
    let active = state.active();
    let translate = |mut shot: CameraShot3d| {
        shot.pose.translation = (Vec3::from(shot.pose.translation) - delta).into();
        shot
    };
    let keep = |_, shot, _| shot;
    timing.0 = if let Some(mut blend) = tracked {
        // At zero eased weight, advance returns the frozen start without calling the mixer.
        let mut start = blend.current;
        state.advance(0.0, blend.current, |from, shot, _| {
            start = from;
            shot
        });
        let start = translate(start);
        // Seed the translated origin, then restore the exact elapsed time and displayed lens.
        state.advance(f64::from(blend.duration), start, keep);
        state.retarget(active, start, blend.duration, blend.easing, true);
        blend.current = state.advance(blend.elapsed, translate(blend.current), keep);
        Some(blend)
    } else {
        // The public state has no duration or easing accessors. End an untracked transition
        // at its translated current shot. Retarget preserves both active and pending cuts.
        let current = current.map(translate);
        let fallback = current
            .unwrap_or_else(|| CameraShot3d::new(Affine3A::IDENTITY, Projection3d::default()));
        state.retarget(active, fallback, 0.0, Easing::Linear, true);
        if let Some(current) = current {
            state.advance(0.0, current, keep);
        }
        None
    };
}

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
    timing: &mut CameraBlendTiming3d,
    shots: &VirtualCameras3d<'_, '_>,
    fallback: CameraShot3d,
    delta: f64,
) {
    let tracked = timing.0.filter(|blend| blend.matches(brain));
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
    let duration = cut.unwrap_or(duration);
    let retargeted = state.retarget(entity, fallback, duration, easing, cut.is_some());
    let current = state.advance(
        if retargeted { 0.0 } else { delta },
        shot,
        CameraShot3d::mix,
    );
    timing.0 = if retargeted {
        (state.progress() == 0.0).then_some(BlendTiming {
            active: entity,
            current,
            duration,
            elapsed: 0.0,
            easing,
        })
    } else {
        tracked.and_then(|mut blend| {
            blend.elapsed += delta;
            blend.current = current;
            (blend.elapsed < f64::from(blend.duration)).then_some(blend)
        })
    };
}

type BrainCameras<'w, 's> = Query<
    'w,
    's,
    (
        &'static Camera3d,
        &'static GlobalTransform3d,
        &'static InheritedVisibility,
        &'static mut CameraBrain3d,
        &'static mut CameraBlendTiming3d,
    ),
>;

pub(super) fn advance_brains(
    mut brains: BrainCameras,
    shots: VirtualCameras3d,
    mut cuts: CameraCutReader,
    time: Res<VirtualTime>,
) {
    cuts.for_each(|cut| {
        for (_, _, _, mut brain, _) in &mut brains {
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
    for (camera, global, visibility, mut brain, mut timing) in &mut brains {
        if camera.enabled && visibility.get() {
            let fallback = CameraShot3d::new(global.affine(), camera.projection);
            advance_brain(
                &mut brain,
                &mut timing,
                &shots,
                fallback,
                time.delta.as_secs_f64(),
            );
        }
    }
}
