use nara_app::VirtualTime;
use nara_core::{Affine3A, Vec3, ViewportRect};
use nara_ecs::{
    Component, DetectChangesMut, Entity, Query, Res,
    bevy_ecs::{lifecycle::Discard, observer::On, world::DeferredWorld},
};
use nara_render_core::scene3d::Camera3d;
use nara_render_data::Projection3d;
use nara_render_data::camera_effects::CameraCutReader;
pub use nara_render_data::virtual_camera3d::{CameraBrain3d, CameraShot3d, VirtualCamera3d};
use nara_scene::{
    Easing, Name, SceneMember, SpatialRoots3d, WorldOriginRebaseEvent,
    spatial::{ChildOf, GlobalTransform3d, InheritedVisibility, Transform3d},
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

/// Tracks transition time and the rig pose underlying the directed camera.
#[derive(Component, Default)]
#[component(clone_behavior = Ignore)]
pub(super) struct CameraBlendTiming3d {
    blend: Option<BlendTiming>,
    pose: Option<PublishedPose>,
}

struct PublishedPose {
    base: Transform3d,
    shot: Transform3d,
}

impl PublishedPose {
    fn restore(self, local: &mut Transform3d) {
        // Keep authored edits made while the brain controlled the camera.
        if local.translation == self.shot.translation {
            local.translation = self.base.translation;
        }
        if local.rotation == self.shot.rotation {
            local.rotation = self.base.rotation;
        }
        if local.scale == self.shot.scale {
            local.scale = self.base.scale;
        }
    }
}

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
    let pose = world
        .get_mut::<CameraBlendTiming3d>(event.entity)
        .and_then(|mut timing| {
            timing.blend = None;
            timing.pose.take()
        });
    if let Some(pose) = pose
        && let Some(mut local) = world.get_mut::<Transform3d>(event.entity)
    {
        let mut restored = *local;
        pose.restore(&mut restored);
        local.set_if_neq(restored);
    }
}

pub(super) fn restore_brain_poses(
    mut cameras: Query<(&mut Transform3d, &mut CameraBlendTiming3d)>,
) {
    for (mut local, mut timing) in &mut cameras {
        if let Some(pose) = timing.pose.take() {
            let mut restored = *local;
            pose.restore(&mut restored);
            local.set_if_neq(restored);
        }
    }
}

pub(super) fn rebase_brain_poses(
    mut cameras: Query<(Entity, &mut CameraBlendTiming3d)>,
    mut roots: SpatialRoots3d,
    event: Res<WorldOriginRebaseEvent>,
) {
    for (entity, mut timing) in &mut cameras {
        if let Some(pose) = timing.pose.as_mut()
            && roots.contains(entity)
        {
            pose.base.translation -= event.delta;
            pose.shot.translation -= event.delta;
        }
    }
}

pub(super) fn rebase_brain(
    brain: &mut CameraBrain3d,
    timing: &mut CameraBlendTiming3d,
    delta: Vec3,
) {
    let tracked = timing.blend.filter(|blend| blend.matches(brain));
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
    timing.blend = if let Some(mut blend) = tracked {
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
    let tracked = timing.blend.filter(|blend| blend.matches(brain));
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
    timing.blend = if retargeted {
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

type DirectedCameras<'w, 's> = Query<
    'w,
    's,
    (
        Option<&'static ChildOf>,
        &'static Camera3d,
        &'static InheritedVisibility,
        &'static CameraBrain3d,
        &'static mut CameraBlendTiming3d,
        &'static mut Transform3d,
    ),
>;

pub(super) fn publish_brain_poses(
    mut cameras: DirectedCameras,
    ancestry: Query<(Option<&ChildOf>, Option<&GlobalTransform3d>)>,
    mut visited: nara_ecs::Local<nara_ecs::bevy_ecs::entity::EntityHashSet>,
) {
    for (parent, camera, visibility, brain, mut timing, mut local) in &mut cameras {
        if !camera.enabled
            || !visibility.get()
            || (brain.active().is_none() && timing.blend.is_none())
        {
            continue;
        }
        let Some(shot) = brain.current_shot() else {
            continue;
        };
        let mut parent = parent.map(ChildOf::parent);
        let mut parent_pose = Affine3A::IDENTITY;
        visited.clear();
        while let Some(entity) = parent {
            let Ok((next, global)) = ancestry.get(entity) else {
                break;
            };
            if !visited.insert(entity) {
                break;
            }
            if let Some(global) = global {
                parent_pose = global.affine();
                break;
            }
            parent = next.map(ChildOf::parent);
        }
        let affine = parent_pose.inverse() * shot.pose;
        if !affine.is_finite() {
            continue;
        }
        // The stored world shot also supports sheared hierarchies. ECS TRS retains its eye
        // position and a rigid approximation of its orientation when shear is present.
        let Some(pose) = Transform3d::try_from_affine(affine).or_else(|| {
            Transform3d::IDENTITY
                .with_looking_at(
                    -Vec3::from(affine.matrix3.z_axis),
                    affine.matrix3.y_axis.into(),
                )
                .map(|pose| pose.with_translation(affine.translation.into()))
        }) else {
            continue;
        };
        timing.pose = Some(PublishedPose {
            base: *local,
            shot: pose,
        });
        local.set_if_neq(pose);
    }
}
