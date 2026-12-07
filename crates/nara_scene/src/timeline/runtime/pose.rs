use std::{borrow::Cow, collections::BTreeMap, time::Duration};

use bevy_ecs::{
    change_detection::{DetectChanges, Tick},
    prelude::{Entity, World},
};
use nara_asset::{Assets, Handle, allocate_anonymous_handle};
use nara_core::{Color, EntityUuid, Quat, Vec2, Vec3, Vec4};
use uuid::Uuid;

use crate::{
    animation::{
        AnimationClock, AnimationPlayer, AnimationTargetEntities, Easing, KeyframeValue,
        PropertyAnimationClip, PropertyKeyframe, PropertyPlaybackMode, PropertyTangents,
        PropertyTrack,
    },
    timeline::{TimelineAsset, TimelineInterpolation, TimelineKeyframe, TimelineTrack},
};

use super::{TimelinePlaybackError, resolve_target};

const POSE_CLIP_DURATION: Duration = Duration::from_secs(1);

pub(super) struct PoseDriver {
    entity: Entity,
    handle: Handle<PropertyAnimationClip>,
}

impl PoseDriver {
    pub(super) fn new(world: &mut World) -> Result<Self, TimelinePlaybackError> {
        let handle = allocate_anonymous_handle()?;
        Ok(Self {
            entity: world.spawn_empty().id(),
            handle,
        })
    }

    pub(super) fn launch(
        &mut self,
        world: &mut World,
        owner: Entity,
        asset: &TimelineAsset,
        time: f64,
        clock: AnimationClock,
    ) -> Result<Tick, TimelinePlaybackError> {
        let mut bindings = BTreeMap::new();
        let mut tracks = Vec::with_capacity(asset.properties.len());
        for property in &*asset.properties {
            let TimelineTrack::Property {
                target, keyframes, ..
            } = &asset.tracks()[property.track]
            else {
                continue;
            };
            let entity = resolve_target(world, owner, target)
                .ok_or_else(|| TimelinePlaybackError::MissingTarget(target.clone()))?;
            // Reuse the same UUID when two authored bindings resolve to one entity.
            let key = EntityUuid::try_from_uuid(Uuid::from_u128(u128::from(entity.to_bits()) + 1))
                .map_err(|_| TimelinePlaybackError::PoseRejected)?;
            bindings.insert(key, entity);
            let keyframe = PropertyKeyframe::new(
                Duration::ZERO,
                sample_keyframes(keyframes, time).into_owned(),
                Easing::Step,
            );
            tracks.push(PropertyTrack::new(
                Some(key),
                property.component.clone(),
                property.path.clone(),
                vec![keyframe],
            )?);
        }
        let clip = PropertyAnimationClip::new(
            POSE_CLIP_DURATION,
            PropertyPlaybackMode::Loop,
            tracks,
            Vec::new(),
        )?;
        world
            .resource_mut::<Assets<PropertyAnimationClip>>()
            .insert(self.handle, clip);
        let mut player = AnimationPlayer::new(self.handle);
        player.clock = clock;
        player
            .set_speed(0.0)
            .map_err(|_| TimelinePlaybackError::PoseRejected)?;
        let mut entity = world
            .get_entity_mut(self.entity)
            .map_err(|_| TimelinePlaybackError::PoseRejected)?;
        entity.insert((player, AnimationTargetEntities::new(bindings)));
        entity
            .get_ref::<AnimationPlayer>()
            .map(|player| player.last_changed())
            .ok_or(TimelinePlaybackError::PoseRejected)
    }

    pub(super) fn accept(
        &self,
        world: &mut World,
        launched: Tick,
    ) -> Result<(), TimelinePlaybackError> {
        let result = world
            .get_entity(self.entity)
            .ok()
            .and_then(|entity| entity.get_ref::<AnimationPlayer>())
            .filter(|player| player.clip() == self.handle)
            .map_or(Err(TimelinePlaybackError::PoseRejected), |player| {
                if let Some(error) = player.error() {
                    Err(TimelinePlaybackError::PropertyWrite(error.to_string()))
                } else if player.last_changed() == launched {
                    Err(TimelinePlaybackError::PoseRejected)
                } else {
                    Ok(())
                }
            });
        // A looping, zero-speed one-frame clip commits once without exposing animation markers.
        // The animation system marks its player changed only when a write commits or errors.
        if let Some(mut player) = world.get_mut::<AnimationPlayer>(self.entity) {
            player.pause();
        }
        result
    }

    pub(super) fn remove(self, world: &mut World) {
        world.despawn(self.entity);
        world
            .resource_mut::<Assets<PropertyAnimationClip>>()
            .remove(self.handle);
    }
}

fn sample_keyframes(keys: &[TimelineKeyframe], time: f64) -> Cow<'_, KeyframeValue> {
    let upper = keys.partition_point(|key| f64::from(key.time_secs) <= time);
    let start = &keys[upper.saturating_sub(1)];
    let Some(end) = keys.get(upper) else {
        return Cow::Borrowed(&start.value);
    };
    let start_time = f64::from(start.time_secs);
    if time <= start_time
        || matches!(
            start.value,
            KeyframeValue::Bool(_) | KeyframeValue::I64(_) | KeyframeValue::String(_)
        )
    {
        return Cow::Borrowed(&start.value);
    }
    let seconds = f64::from(end.time_secs) - start_time;
    let progress = (time - start_time) / seconds;
    match &start.interpolation {
        TimelineInterpolation::Step => Cow::Borrowed(&start.value),
        TimelineInterpolation::Linear => start.value.interpolate(&end.value, progress as f32),
        TimelineInterpolation::CubicBezier { x1, y1, x2, y2 } => start.value.interpolate_unclamped(
            &end.value,
            bezier(
                progress,
                f64::from(*x1),
                f64::from(*y1),
                f64::from(*x2),
                f64::from(*y2),
            ) as f32,
        ),
        TimelineInterpolation::Hermite(tangents) => {
            hermite(start, end, tangents, progress, seconds).map_or_else(
                || start.value.interpolate(&end.value, progress as f32),
                Cow::Owned,
            )
        }
    }
}

fn bezier(progress: f64, x1: f64, y1: f64, x2: f64, y2: f64) -> f64 {
    let at = |t: f64, a, b| t * (3.0 * (1.0 - t) * ((1.0 - t) * a + t * b) + t * t);
    let (mut low, mut high) = (0.0, 1.0);
    for _ in 0..32 {
        let mid = f64::midpoint(low, high);
        if at(mid, x1, x2) < progress {
            low = mid;
        } else {
            high = mid;
        }
    }
    at(f64::midpoint(low, high), y1, y2)
}

fn hermite(
    start: &TimelineKeyframe,
    end: &TimelineKeyframe,
    tangents: &PropertyTangents,
    t: f64,
    seconds: f64,
) -> Option<KeyframeValue> {
    use KeyframeValue as Value;
    let t2 = t * t;
    let t3 = t2 * t;
    let (incoming, incoming_basis) = match &end.interpolation {
        TimelineInterpolation::Hermite(next) => (&next.incoming, (t3 - t2) * seconds),
        // Reuse the derivative's variant. Its contribution is zero with no incoming tangent.
        _ => (&tangents.outgoing, 0.0),
    };
    let blend = |a, b, out, incoming| {
        (2.0 * t3 - 3.0 * t2 + 1.0) * f64::from(a)
            + (-2.0 * t3 + 3.0 * t2) * f64::from(b)
            + (t3 - 2.0 * t2 + t) * seconds * f64::from(out)
            + incoming_basis * f64::from(incoming)
    };
    let channel = |a, b, out, incoming| {
        blend(a, b, out, incoming).clamp(f64::from(f32::MIN), f64::from(f32::MAX)) as f32
    };
    let rgba = |value: &Color| [value.r, value.g, value.b, value.a];
    Some(
        match (&start.value, &end.value, &tangents.outgoing, incoming) {
            (Value::F32(a), Value::F32(b), Value::F32(out), Value::F32(incoming)) => {
                Value::F32(channel(*a, *b, *out, *incoming))
            }
            (Value::Vec2(a), Value::Vec2(b), Value::Vec2(out), Value::Vec2(incoming)) => {
                Value::Vec2(Vec2::from_array(channels(
                    a.to_array(),
                    b.to_array(),
                    out.to_array(),
                    incoming.to_array(),
                    channel,
                )))
            }
            (Value::Vec3(a), Value::Vec3(b), Value::Vec3(out), Value::Vec3(incoming)) => {
                Value::Vec3(Vec3::from_array(channels(
                    a.to_array(),
                    b.to_array(),
                    out.to_array(),
                    incoming.to_array(),
                    channel,
                )))
            }
            (Value::Vec4(a), Value::Vec4(b), Value::Vec4(out), Value::Vec4(incoming)) => {
                Value::Vec4(Vec4::from_array(channels(
                    a.to_array(),
                    b.to_array(),
                    out.to_array(),
                    incoming.to_array(),
                    channel,
                )))
            }
            (Value::Color(a), Value::Color(b), Value::Color(out), Value::Color(incoming)) => {
                let [r, g, b, a] = channels(rgba(a), rgba(b), rgba(out), rgba(incoming), channel);
                Value::Color(Color::rgba(r, g, b, a))
            }
            (Value::Quat(a), Value::Quat(b), Value::Vec4(out), Value::Vec4(incoming)) => {
                let raw = channels(
                    a.to_array(),
                    b.to_array(),
                    out.to_array(),
                    incoming.to_array(),
                    blend,
                );
                let norm = raw.iter().map(|value| value * value).sum::<f64>().sqrt();
                if norm == 0.0 {
                    return None;
                }
                Value::Quat(Quat::from_array(raw.map(|value| (value / norm) as f32)))
            }
            _ => return None,
        },
    )
}

fn channels<T, const N: usize>(
    a: [f32; N],
    b: [f32; N],
    outgoing: [f32; N],
    incoming: [f32; N],
    blend: impl Fn(f32, f32, f32, f32) -> T,
) -> [T; N] {
    std::array::from_fn(|i| blend(a[i], b[i], outgoing[i], incoming[i]))
}
