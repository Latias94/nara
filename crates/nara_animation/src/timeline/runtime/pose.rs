use std::{borrow::Cow, collections::BTreeMap, time::Duration};

use nara_asset::{Assets, Handle, allocate_anonymous_handle};
use nara_core::EntityUuid;
use nara_ecs::{Entity, World};
use uuid::Uuid;

use crate::timeline::{TimelineAsset, TimelineInterpolation, TimelineKeyframe, TimelineTrack};
use crate::{
    AnimationTargetEntities, Easing, KeyframeValue, PropertyAnimationClip, PropertyKeyframe,
    PropertyPlaybackMode, PropertyTrack, clip::cubic_sample,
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
    ) -> Result<(), TimelinePlaybackError> {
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
        world
            .get_entity_mut(self.entity)
            .map_err(|_| TimelinePlaybackError::PoseRejected)?
            .insert(AnimationTargetEntities::new(bindings));
        Ok(())
    }

    pub(super) fn commit(
        &self,
        world: &mut World,
        is_current: impl Fn(&World) -> bool,
    ) -> Result<(), TimelinePlaybackError> {
        let clip = world
            .resource::<Assets<PropertyAnimationClip>>()
            .get(self.handle)
            .cloned()
            .ok_or(TimelinePlaybackError::PoseRejected)?;
        match clip.commit_pose(world, self.entity, is_current) {
            Ok(true) => Ok(()),
            Ok(false) => Err(TimelinePlaybackError::PoseRejected),
            Err(error) => Err(TimelinePlaybackError::PropertyWrite(error.to_string())),
        }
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
            let incoming = match &end.interpolation {
                TimelineInterpolation::Hermite(next) => Some(&next.incoming),
                _ => None,
            };
            cubic_sample(
                &start.value,
                &end.value,
                &tangents.outgoing,
                incoming,
                progress,
                seconds,
            )
            .map_or_else(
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
