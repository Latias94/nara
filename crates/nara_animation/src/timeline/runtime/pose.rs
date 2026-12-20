use std::{collections::BTreeMap, time::Duration};

use nara_asset::{Assets, Handle, allocate_anonymous_handle};
use nara_core::EntityUuid;
use nara_ecs::{Entity, World};
use uuid::Uuid;

use crate::timeline::{TimelineAsset, TimelineTrack, sampling::sample_keyframes};
use crate::{
    AnimationTargetEntities, Easing, PropertyAnimationClip, PropertyKeyframe, PropertyPlaybackMode,
    PropertyTrack,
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
