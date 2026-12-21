use std::sync::Arc;

use nara_app::{App, PluginError, VirtualTime};
use nara_core::{Affine2, Vec2, Vec3};
use nara_ecs::{
    Allow, Commands, Component, DetectChanges, DetectChangesMut, Disabled, Entity, On, Query, Ref,
    Res, SystemParam, With, Without,
    bevy_ecs::{change_detection::Tick, lifecycle::Remove},
};
use nara_render_frame::{RenderViewId, ViewportRect, view::orthographic_half_extents};
use nara_scene::{
    SceneManager, SceneMember, WorldOriginRebaseEvent, WorldOriginRebasePoses3d,
    spatial::{GlobalTransform, InheritedVisibility, SpatialRoots},
};

use nara_render_2d::camera::{Camera2d, CameraShot2d};

use super::{CAMERA_RIG_2D_PLUGIN_ID, CameraBounds2d, CameraFraming2d, CameraRig2d, CameraShake2d};
use crate::blend::{EntityOrigin, ShotOrigin};
use crate::effects::{CameraShakeNoise, CameraTrauma, finite_nonnegative};

/// A live follow target for a code-first camera. Overrides the authored scene reference.
#[derive(Debug, Clone, Copy, Component)]
#[require(CameraRig2d)]
pub struct CameraTarget2d(pub Entity);

/// Live targets for group framing. These replace the list of authored target references.
#[derive(Debug, Default, Clone, Component)]
#[require(CameraFraming2d)]
pub struct CameraTargetGroup2d(pub Vec<Entity>);

/// Live trauma for a [`CameraShake2d`] rig.
#[derive(Debug, Default, Component)]
#[component(clone_behavior = Ignore)]
pub struct CameraShake2dState(CameraTrauma, Affine2);

impl CameraShake2dState {
    #[must_use]
    pub const fn trauma(&self) -> f32 {
        self.0.get()
    }

    #[must_use]
    pub const fn is_shaking(&self) -> bool {
        self.trauma() > 0.0
    }

    /// Sets the live trauma in `0..=1`. NaN sets it to zero.
    pub fn set_trauma(&mut self, amount: f32) {
        self.0.set(amount);
    }

    pub fn clear(&mut self, settings: &CameraShake2d) {
        self.0.clear(settings.initial_trauma);
    }

    /// Adds a finite positive impulse, saturating at full trauma.
    pub fn add_trauma(&mut self, amount: f32) {
        self.0.add(amount);
    }

    fn advance(&mut self, shake: &CameraShake2d, time: &VirtualTime) -> Affine2 {
        let strength = self.0.advance(
            shake.initial_trauma,
            shake.decay,
            time.delta_seconds(),
            time.frame,
        );
        if strength == 0.0 {
            return Affine2::IDENTITY;
        }
        let elapsed = time.elapsed_seconds() * f64::from(finite_nonnegative(shake.frequency));
        let translation = strength
            * Vec2::new(
                finite_nonnegative(shake.max_translation.x)
                    * CameraShakeNoise(shake.seed).sample_1d(elapsed * 9.0),
                finite_nonnegative(shake.max_translation.y)
                    * CameraShakeNoise(shake.seed ^ 0xa511_e9b3).sample_1d(elapsed * 11.0),
            );
        let rotation = strength
            * finite_nonnegative(shake.max_rotation)
            * CameraShakeNoise(shake.seed ^ 0x63d8_3595).sample_1d(elapsed * 13.0);
        Affine2::from_angle_translation(rotation, translation)
    }
}

#[derive(Default, PartialEq, Component)]
#[component(clone_behavior = Ignore)]
pub struct CameraTracking2d(Option<Tracking>);

pub(super) fn register_rig_requirements(app: &mut App) -> Result<(), PluginError> {
    app.register_required_components::<CameraRig2d, CameraTracking2d>(CAMERA_RIG_2D_PLUGIN_ID)?;
    app.register_required_components::<CameraShake2d, CameraShake2dState>(CAMERA_RIG_2D_PLUGIN_ID)?;
    app.add_observer(reset_removed_shake)?;
    Ok(())
}

fn reset_removed_shake(
    event: On<Remove<CameraShake2d>>,
    mut states: Query<&mut CameraShake2dState, Allow<Disabled>>,
) {
    if let Ok(mut state) = states.get_mut(event.entity) {
        *state = CameraShake2dState::default();
    }
}

pub(super) fn ensure_rig_state(
    mut commands: Commands,
    rigs: Query<Entity, (With<CameraRig2d>, Without<CameraTracking2d>)>,
    shakes: Query<Entity, (With<CameraShake2d>, Without<CameraShake2dState>)>,
    old_rigs: Query<Entity, (Without<CameraRig2d>, With<CameraTracking2d>)>,
    old_shakes: Query<Entity, (Without<CameraShake2d>, With<CameraShake2dState>)>,
) {
    for entity in &rigs {
        commands
            .entity(entity)
            .try_insert(CameraTracking2d::default());
    }
    for entity in &shakes {
        commands
            .entity(entity)
            .try_insert(CameraShake2dState::default());
    }
    for entity in &old_rigs {
        commands.entity(entity).try_remove::<CameraTracking2d>();
    }
    for entity in &old_shakes {
        commands.entity(entity).try_remove::<CameraShake2dState>();
    }
}

pub(super) fn rebase_tracking(
    mut tracking: Query<(Entity, &mut CameraTracking2d)>,
    mut bounds: Query<(Entity, &mut CameraBounds2d)>,
    mut roots: SpatialRoots,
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
            current.anchor = translate(entity, current.anchor);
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
    for (entity, mut bounds) in &mut bounds {
        if !roots.is_exempt(entity) {
            let shift = event.delta.truncate();
            *bounds = CameraBounds2d::new(bounds.min - shift, bounds.max - shift);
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
        rig: &CameraRig2d,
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
                        -(-delta_seconds / smooth_time).exp_m1()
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
        Option<&'static CameraTarget2d>,
        Option<&'static CameraTargetGroup2d>,
        Option<&'static SceneMember>,
    ),
>;

#[derive(SystemParam)]
pub(super) struct CameraRigExtraction<'w, 's> {
    rigs: Query<'w, 's, (Ref<'static, CameraRig2d>, &'static mut CameraTracking2d)>,
    shakes:
        Query<'w, 's, (&'static CameraShake2d, &'static mut CameraShake2dState), With<Camera2d>>,
    bounds: Query<'w, 's, &'static CameraBounds2d>,
    framing: Query<'w, 's, &'static CameraFraming2d>,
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
    pub(super) fn advance_shakes(&mut self, time: &VirtualTime) {
        for (settings, mut state) in &mut self.shakes {
            state.1 = state.advance(settings, time);
        }
    }

    pub(super) fn shake(&self, entity: Entity) -> Affine2 {
        self.shakes
            .get(entity)
            .map_or(Affine2::IDENTITY, |(_, state)| state.1)
    }

    pub(super) fn track(
        &mut self,
        entity: Entity,
        view: RenderViewId,
        mut shot: CameraShot2d,
        viewport: ViewportRect,
        time: &VirtualTime,
    ) -> Option<(CameraShot2d, ShotOrigin)> {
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
        let bounds = self
            .bounds
            .get(entity)
            .ok()
            .copied()
            .filter(|bounds| bounds.is_valid());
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
            let members = targets
                .filter_map(|target| {
                    let (point, visibility) = position(target)?;
                    visibility
                        .is_none_or(|visibility| visibility.get())
                        .then(|| (EntityOrigin::new(target, &mut self.roots), point))
                })
                .collect();
            let basis = [base.matrix2.x_axis, base.matrix2.y_axis];
            let origin = FramingOrigin2d { basis, members };
            let frame = frame_group(framing, shot, viewport, bounds, &origin)?;
            Some((frame, ShotOrigin::Framing(Arc::new(origin))))
        });
        let weight = rig.follow_weight(delta);
        if let Some((frame, _)) = framing.as_ref() {
            let from = current
                .framing_zoom
                .unwrap_or(shot.zoom)
                .clamp(frame.min_zoom, frame.max_zoom);
            let candidate_zoom = from * (1.0 - weight) + frame.zoom * weight;
            let candidate = CameraShot2d {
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
            let candidate = CameraShot2d {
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

        let half_footprint = world_half_footprint(base, shot.half_view(viewport)?);
        let limits = bounds.map(|bounds| bounds.center_limits(half_footprint));
        let center = constrain(current.center, limits, None);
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
        let goal = constrain(goal, limits, None);
        let smoothed = center.lerp(goal, weight);
        current.center = if smoothed.is_finite() {
            if weight > 0.0
                && let Some(goal_origin) = goal_origin
            {
                current.center_origin = goal_origin;
            }
            constrain(smoothed, limits, None)
        } else {
            center
        };
        shot.pose.translation = current.center;
        let origin = current.center_origin.clone();
        tracking.set_if_neq(CameraTracking2d(Some(current)));
        Some((shot, origin))
    }

    pub(super) fn display_pose(
        &self,
        entity: Entity,
        base: Affine2,
        half_view: Vec2,
        shake: Affine2,
    ) -> Affine2 {
        let mut display = Affine2 {
            matrix2: shake.matrix2 * base.matrix2,
            translation: base.translation,
        };
        let bounds = self
            .bounds
            .get(entity)
            .ok()
            .copied()
            .filter(|bounds| bounds.is_valid());
        let limits = bounds.map(|bounds| {
            let shaken = world_half_footprint(display, half_view);
            let half_world = bounds.max * 0.5 - bounds.min * 0.5;
            let unshaken = world_half_footprint(base, half_view);
            if (shaken.cmpgt(half_world) & unshaken.cmple(half_world)).any() {
                // Keep a fitting view inside the world when rotation would make it too large.
                display.matrix2 = base.matrix2;
                bounds.center_limits(unshaken)
            } else {
                bounds.center_limits(shaken)
            }
        });
        let offset = base.translation + shake.translation;
        let center = if offset.is_finite() {
            offset
        } else {
            base.translation
        };
        let pixel_snap = self
            .rigs
            .get(entity)
            .ok()
            .and_then(|(rig, _)| rig.pixel_snap);
        display.translation = constrain(center, limits, pixel_snap);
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
    framing: &CameraFraming2d,
    shot: CameraShot2d,
    viewport: ViewportRect,
    bounds: Option<CameraBounds2d>,
    origin: &FramingOrigin2d,
) -> Option<GroupFrame> {
    let CameraFraming2d {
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
    let min_zoom = bounds.map_or(min_zoom, |bounds| {
        let half_world = (bounds.max.as_dvec2() - bounds.min.as_dvec2()) * 0.5;
        let view = half_view.as_dvec2();
        let footprint = matrix.x_axis.abs() * view.x + matrix.y_axis.abs() * view.y;
        (fit_zoom(footprint.x, half_world.x).max(fit_zoom(footprint.y, half_world.y)) as f32)
            .clamp(min_zoom, max_zoom)
    });
    center.is_finite().then_some(GroupFrame {
        center,
        zoom: (desired as f32).clamp(min_zoom, max_zoom),
        min_zoom,
        max_zoom,
    })
}

fn world_half_footprint(base: Affine2, half_view: Vec2) -> Vec2 {
    base.matrix2.x_axis.abs() * half_view.x + base.matrix2.y_axis.abs() * half_view.y
}

fn constrain(center: Vec2, limits: Option<(Vec2, Vec2)>, pixel_snap: Option<f32>) -> Vec2 {
    let (min, max) = limits.unwrap_or((Vec2::splat(f32::MIN), Vec2::splat(f32::MAX)));
    let Some(ppu) = pixel_snap.filter(|&ppu| ppu.is_finite() && ppu > 0.0) else {
        return center.clamp(min, max);
    };
    let ppu = f64::from(ppu);
    let snap = |value: f32, min: f32, max: f32| {
        let first_pixel = (f64::from(min) * ppu).ceil();
        let last_pixel = (f64::from(max) * ppu).floor();
        if first_pixel > last_pixel {
            return value.clamp(min, max);
        }
        let pixel = (f64::from(value) * ppu)
            .round()
            .clamp(first_pixel, last_pixel);
        (pixel / ppu) as f32
    };
    Vec2::new(snap(center.x, min.x, max.x), snap(center.y, min.y, max.y)).clamp(min, max)
}

#[cfg(test)]
#[path = "../../tests/unit/rig2d/tracking.rs"]
mod tests;
