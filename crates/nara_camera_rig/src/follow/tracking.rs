use std::sync::Arc;

use nara_app::VirtualTime;
use nara_core::{Affine2, Vec2, Vec3};
use nara_ecs::{
    Commands, Component, DetectChanges, DetectChangesMut, Entity, Query, Ref, Res, SystemParam,
    With, Without, bevy_ecs::change_detection::Tick,
};
use nara_render_frame::{RenderViewId, ViewportRect, view::orthographic_half_extents};
use nara_scene::{
    SceneManager, SceneMember, WorldOriginRebaseEvent, WorldOriginRebasePoses3d,
    spatial::{GlobalTransform, InheritedVisibility, SpatialRoots},
};

use super::flat::FlatFrame;
use crate::{
    Camera, CameraBounds, CameraConfiner, CameraFollow, CameraFraming, CameraShake,
    CameraShakeState, RigIssue,
    blend::{EntityOrigin, ShotOrigin},
    confiner::{Constraints, PreparedBounds, project_flat},
    effects::finite_nonnegative,
};
/// A live follow target for a code-first camera. Overrides the authored scene reference.
#[derive(Debug, Clone, Copy, Component)]
#[require(CameraFollow)]
pub struct CameraFollowTarget(pub Entity);

/// Live targets for group framing. These replace the list of authored target references.
#[derive(Debug, Default, Clone, Component)]
#[require(CameraFraming)]
pub struct CameraTargetGroup(pub Vec<Entity>);

#[derive(Default, PartialEq, Component)]
#[component(clone_behavior = Ignore)]
pub struct CameraTracking(Option<Tracking>);

type NeedsFollow = (With<CameraConfiner>, Without<CameraFollow>);
pub(crate) fn ensure_rig_state(
    mut commands: Commands,
    rigs: Query<Entity, (With<CameraFollow>, Without<CameraTracking>)>,
    old: Query<Entity, (Without<CameraFollow>, With<CameraTracking>)>,
    confined: Query<(Entity, &Camera), NeedsFollow>,
) {
    for entity in &rigs {
        commands
            .entity(entity)
            .try_insert(CameraTracking::default());
    }
    for entity in &old {
        commands.entity(entity).try_remove::<CameraTracking>();
    }
    for (entity, camera) in &confined {
        if camera.flat().is_some() {
            commands.entity(entity).try_insert(CameraFollow::default());
        }
    }
}

pub(crate) fn rebase_tracking(
    mut roots: SpatialRoots,
    mut tracking: Query<(Entity, &mut CameraTracking), nara_ecs::Allow<nara_ecs::Disabled>>,
    event: Res<WorldOriginRebaseEvent>,
    poses: Res<WorldOriginRebasePoses3d>,
) {
    let translate = |entity, point: Vec2| {
        poses
            .translate_position(entity, point.extend(0.0), -event.delta)
            .truncate()
    };
    for (entity, mut state) in &mut tracking {
        if let Some(current) = &mut state.0 {
            if !roots.is_exempt(entity) {
                current.anchor = translate(entity, current.anchor);
            }
            current.center = current
                .center_origin
                .rebase_point(current.center.extend(0.0), &poses, -event.delta)
                .truncate();
            if let Some(target) = &mut current.target {
                target.position = target
                    .origin
                    .translate(target.position.extend(0.0), &poses, -event.delta)
                    .truncate();
            }
        }
    }
}

#[derive(Clone, PartialEq)]
struct Tracking {
    view: RenderViewId,
    rig_added: Tick,
    anchor: Vec2,
    center: Vec2,
    center_origin: ShotOrigin,
    framing_zoom: Option<f32>,
    target: Option<TargetSample>,
}

#[derive(Clone, Copy, PartialEq)]
struct TargetSample {
    origin: EntityOrigin,
    position: Vec2,
    velocity: Vec2,
    leading: [bool; 2],
    sampled_at: std::time::Duration,
}

impl TargetSample {
    fn capture(
        origin: EntityOrigin,
        position: Vec2,
        previous: Option<Self>,
        elapsed: std::time::Duration,
        delta: std::time::Duration,
        rig: &CameraFollow,
    ) -> Self {
        let mut sample = Self {
            origin,
            position,
            velocity: Vec2::ZERO,
            leading: [false; 2],
            sampled_at: elapsed,
        };
        if let Some(previous) = previous.filter(|previous| previous.origin == origin)
            && let Some(sample_delta) = elapsed.checked_sub(previous.sampled_at)
        {
            if sample_delta.is_zero() && position == previous.position {
                return previous;
            }
            // On a display boundary, fixed ticks may have elapsed without a display delta.
            if !sample_delta.is_zero() && (delta.is_zero() || sample_delta == delta) {
                let delta_seconds = sample_delta.as_secs_f32();
                let raw = (position - previous.position) / delta_seconds;
                if raw.is_finite() {
                    let smooth_time = finite_nonnegative(rig.look_ahead_smooth_time);
                    let weight = if smooth_time > 0.0 {
                        crate::exp_decay_weight(smooth_time.recip(), delta_seconds)
                    } else {
                        1.0
                    };
                    sample.velocity = previous.velocity.lerp(raw, weight);
                    let threshold = finite_nonnegative(rig.look_ahead_speed_threshold);
                    let leading = |speed: f32, was_leading| {
                        speed.abs()
                            >= if was_leading {
                                threshold * 0.5
                            } else {
                                threshold
                            }
                    };
                    sample.leading = [
                        leading(sample.velocity.x, previous.leading[0]),
                        leading(sample.velocity.y, previous.leading[1]),
                    ];
                }
            }
        }
        sample
    }

    fn predicted(self, look_ahead: Vec2) -> Vec2 {
        let seconds = Vec2::new(
            finite_nonnegative(look_ahead.x),
            finite_nonnegative(look_ahead.y),
        );
        let velocity = Vec2::new(
            if self.leading[0] {
                self.velocity.x
            } else {
                0.0
            },
            if self.leading[1] {
                self.velocity.y
            } else {
                0.0
            },
        );
        let goal = self.position + velocity * seconds;
        if goal.is_finite() {
            goal
        } else {
            self.position
        }
    }
}

type Targets<'w, 's> = Query<
    'w,
    's,
    (
        Option<&'static CameraFollowTarget>,
        Option<&'static CameraTargetGroup>,
        Option<&'static SceneMember>,
    ),
>;

#[derive(SystemParam)]
pub(crate) struct CameraRigExtraction<'w, 's> {
    rigs: Query<'w, 's, (Ref<'static, CameraFollow>, &'static mut CameraTracking)>,
    shakes: Query<'w, 's, (&'static CameraShake, &'static mut CameraShakeState), With<Camera>>,
    members: nara_ecs::Local<'s, Vec<(EntityOrigin, Vec2)>>,
    constraints: Constraints<'w, 's>,
    bounds: Query<'w, 's, nara_ecs::Ref<'static, CameraConfiner>>,
    framing: Query<'w, 's, &'static CameraFraming>,
    targets: Targets<'w, 's>,
    scenes: Option<Res<'w, SceneManager>>,
    globals: Query<
        'w,
        's,
        (
            &'static GlobalTransform,
            Option<&'static InheritedVisibility>,
        ),
    >,
    roots: SpatialRoots<'w, 's>,
}

impl CameraRigExtraction<'_, '_> {
    pub(super) fn prune_confiners(&mut self) {
        self.constraints
            .prune(|entity| self.bounds.contains(entity));
    }
    pub(super) fn shake(&mut self, entity: Entity, time: &VirtualTime) -> Affine2 {
        self.shakes
            .get_mut(entity)
            .map_or(Affine2::IDENTITY, |(settings, mut state)| {
                state.advance(settings, time)
            })
    }
    pub(super) fn track(
        &mut self,
        entity: Entity,
        view: RenderViewId,
        mut shot: FlatFrame,
        viewport: ViewportRect,
        time: &VirtualTime,
    ) -> Option<(FlatFrame, ShotOrigin)> {
        let delta = time.delta_seconds();
        let origin = ShotOrigin::new(entity, &mut self.roots);
        let Ok((rig, mut tracking)) = self.rigs.get_mut(entity) else {
            return Some((shot, origin));
        };
        let base = shot.pose;
        let mut current = Tracking {
            view,
            rig_added: rig.added(),
            anchor: base.translation,
            center: base.translation,
            center_origin: origin,
            framing_zoom: None,
            target: None,
        };
        if let Some(previous) = &tracking.0
            && previous.view == view
            && previous.rig_added == current.rig_added
            && previous.anchor == current.anchor
        {
            current = previous.clone();
        }
        let mut local = self.constraints.flat(entity, self.bounds.get(entity).ok());
        let (live, group, member) = self.targets.get(entity).ok()?;
        let entities = member.and_then(|member| self.scenes.as_deref()?.entities(member.0));
        let position = |target| {
            let (global, visibility) = self.globals.get(target).ok()?;
            let point = global.translation().truncate();
            (target != entity && point.is_finite()).then_some((point, visibility))
        };
        let framing = self.framing.get(entity).ok().and_then(|framing| {
            let authored = framing
                .targets
                .iter()
                .filter_map(|id| entities?.get(id).copied());
            let live = group.into_iter().flat_map(|group| group.0.iter().copied());
            let targets = live.chain(authored.filter(|_| group.is_none()));
            self.members.clear();
            self.members.extend(targets.filter_map(|target| {
                let (point, visibility) = position(target)?;
                visibility
                    .is_none_or(|visibility| visibility.get())
                    .then(|| (EntityOrigin::new(target, &mut self.roots), point))
            }));
            let basis = [base.matrix2.x_axis, base.matrix2.y_axis];
            // A static group keeps its shared rebase sample across repeated preparations.
            let origin = match &current.center_origin {
                ShotOrigin::Framing(old) if old.basis == basis && old.members == *self.members => {
                    old.clone()
                }
                _ => Arc::new(FramingOrigin2d {
                    basis,
                    members: self.members.clone(),
                }),
            };
            let frame = frame_group(framing, shot, viewport, local.as_deref_mut(), &origin)?;
            Some((frame, ShotOrigin::Framing(origin)))
        });
        let weight = rig.follow_weight(delta);
        if let Some((frame, _)) = framing.as_ref() {
            let from = current
                .framing_zoom
                .unwrap_or(shot.zoom)
                .clamp(frame.min_zoom, frame.max_zoom);
            let candidate_zoom = from * (1.0 - weight) + frame.zoom * weight;
            let candidate = FlatFrame {
                zoom: candidate_zoom,
                ..shot
            };
            if candidate.half_view(viewport).is_some() {
                shot.zoom = candidate_zoom;
                current.framing_zoom = Some(candidate_zoom);
            }
        } else if let Some(zoom) = current.framing_zoom {
            let next = zoom * (1.0 - weight) + shot.zoom * weight;
            let candidate_zoom = if next != shot.zoom { next } else { shot.zoom };
            let candidate = FlatFrame {
                zoom: candidate_zoom,
                ..shot
            };
            if candidate.half_view(viewport).is_some() {
                current.framing_zoom = (next != shot.zoom).then_some(next);
                shot.zoom = candidate_zoom;
            } else {
                current.framing_zoom = None;
            }
        }

        let half = shot.half_view(viewport)?;
        let mut project = |translation| {
            let pose = Affine2 {
                translation,
                ..base
            };
            project_flat(local.as_deref_mut(), pose, half, Affine2::IDENTITY, None)
                .0
                .translation
        };
        let center = project(current.center);
        let (goal, goal_origin) = if let Some((frame, origin)) = framing {
            current.target = None;
            (frame.center, Some(origin))
        } else {
            let target = live
                .map(|target| target.0)
                .or_else(|| entities?.get(&rig.target?).copied());
            let sample = target.and_then(|target| {
                let (point, _) = position(target)?;
                Some(TargetSample::capture(
                    EntityOrigin::new(target, &mut self.roots),
                    point,
                    current.target,
                    time.elapsed,
                    time.delta,
                    &rig,
                ))
            });
            if let Some(sample) = sample {
                current.target = Some(sample);
                (
                    rig.tracking_goal(base, center, sample.predicted(rig.look_ahead)),
                    Some(ShotOrigin::Entity(sample.origin)),
                )
            } else {
                (center, None)
            }
        };
        let goal = project(goal);
        let smoothed = center.lerp(goal, weight);
        current.center = if smoothed.is_finite() {
            if weight > 0.0
                && let Some(goal_origin) = goal_origin
            {
                current.center_origin = goal_origin;
            }
            project(smoothed)
        } else {
            center
        };
        shot.pose.translation = current.center;
        let origin = current.center_origin.clone();
        tracking.set_if_neq(CameraTracking(Some(current)));
        Some((shot, origin))
    }

    pub(super) fn display_pose(
        &mut self,
        entity: Entity,
        base: Affine2,
        half: Vec2,
        shake: Affine2,
        preset: Option<f32>,
    ) -> Affine2 {
        let snap = self
            .rigs
            .get(entity)
            .ok()
            .and_then(|(rig, _)| rig.pixel_snap)
            .or(preset);
        let bounds = self.constraints.flat(entity, self.bounds.get(entity).ok());
        let (display, small) = project_flat(bounds, base, half, shake, snap);
        if small {
            self.constraints
                .diagnostics
                .report(entity, RigIssue::ConfinerTooSmall)
        }
        display
    }
}

struct GroupFrame {
    center: Vec2,
    zoom: f32,
    min_zoom: f32,
    max_zoom: f32,
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct FramingOrigin2d {
    basis: [Vec2; 2],
    members: Vec<(EntityOrigin, Vec2)>,
}

impl FramingOrigin2d {
    fn fit(&self) -> Option<([f64; 2], [f64; 2])> {
        let [x_axis, y_axis] = self.basis;
        let basis = Affine2::from_cols(x_axis, y_axis, Vec2::ZERO)
            .matrix2
            .as_dmat2();
        let inverse = basis.inverse();
        let anchor = self.members.first()?.1.as_dvec2();
        let (min, max) = self.members.iter().fold(
            (Vec2::ZERO.as_dvec2(), Vec2::ZERO.as_dvec2()),
            |(min, max), (_, point)| {
                let point = inverse * (point.as_dvec2() - anchor);
                (min.min(point), max.max(point))
            },
        );
        let center = anchor + basis * ((min + max) * 0.5);
        Some((center.to_array(), ((max - min) * 0.5).to_array()))
    }

    pub(crate) fn rebase(&mut self, poses: &WorldOriginRebasePoses3d, shift: Vec3) -> Vec2 {
        let Some((before, _)) = self.fit() else {
            return Vec2::ZERO;
        };
        for (origin, point) in &mut self.members {
            *point = origin.translate(point.extend(0.0), poses, shift).truncate();
        }
        self.fit().map_or(Vec2::ZERO, |(after, _)| {
            Vec2::new((after[0] - before[0]) as f32, (after[1] - before[1]) as f32)
        })
    }
}

fn frame_group(
    framing: &CameraFraming,
    shot: FlatFrame,
    viewport: ViewportRect,
    bounds: Option<&mut PreparedBounds>,
    origin: &FramingOrigin2d,
) -> Option<GroupFrame> {
    let CameraFraming {
        margin,
        min_zoom,
        max_zoom,
        ..
    } = *framing;
    if !margin.is_finite()
        || margin.min_element() < 0.0
        || !(0.0 < min_zoom && min_zoom <= max_zoom && max_zoom.is_finite())
    {
        return None;
    }
    let matrix = shot.pose.matrix2.as_dmat2();
    let (center, half_group) = origin.fit()?;
    let center = Vec2::from_array(center.map(|axis| axis as f32));
    let margin = margin.to_array().map(f64::from);
    let [half_x, half_y] = std::array::from_fn(|axis| half_group[axis] + margin[axis]);
    let half_view = orthographic_half_extents(shot.viewport_height, viewport)?;
    let fit_zoom = |available: f64, needed: f64| {
        if needed > 0.0 {
            available / needed
        } else {
            f64::INFINITY
        }
    };
    let desired =
        fit_zoom(f64::from(half_view.x), half_x).min(fit_zoom(f64::from(half_view.y), half_y));
    // A world that can contain the view sets a lower zoom limit. The authored maximum takes
    // precedence when the view cannot fit even at the tightest allowed zoom.
    let min_zoom = match bounds.as_ref().map(|b| &b.bounds) {
        Some(CameraBounds::Rect { min, max }) => {
            let half_world = (max.as_dvec2() - min.as_dvec2()) * 0.5;
            let view = half_view.as_dvec2();
            let footprint = matrix.x_axis.abs() * view.x + matrix.y_axis.abs() * view.y;
            (fit_zoom(footprint.x, half_world.x).max(fit_zoom(footprint.y, half_world.y)) as f32)
                .clamp(min_zoom, max_zoom)
        }
        Some(CameraBounds::Convex { .. }) => bounds
            .unwrap()
            .minimum_zoom(shot.pose, half_view, min_zoom, max_zoom),
        _ => min_zoom,
    };
    center.is_finite().then_some(GroupFrame {
        center,
        zoom: (desired as f32).clamp(min_zoom, max_zoom),
        min_zoom,
        max_zoom,
    })
}

#[cfg(test)]
#[path = "../../tests/unit/tracking.rs"]
mod tests;
