use super::{PendingStep, TimelinePlaybackError};
use crate::player::{PropertySample, commit_properties, stage_properties};
use crate::timeline::{TimelineAsset, TimelineTrack, sampling::sample_keyframes};
use nara_ecs::{Entity, World};
use std::collections::{BTreeMap, BTreeSet};

fn property_error(error: crate::PropertyAnimationError) -> TimelinePlaybackError {
    TimelinePlaybackError::PropertyWrite(match error {
        crate::PropertyAnimationError::CompetingRotationTracks { .. } => {
            "competing rotation representation families".into()
        }
        other => other.to_string(),
    })
}

#[derive(Default)]
pub(super) struct PoseDriver {
    targets: Vec<Entity>,
    materials: BTreeMap<Entity, BTreeSet<String>>,
}
impl PoseDriver {
    pub(super) fn launch(&mut self, sample: &PendingStep) -> Result<(), TimelinePlaybackError> {
        let asset = &sample.asset;
        self.targets.clear();
        self.materials.clear();
        for property in &*asset.properties {
            let TimelineTrack::Property { target, .. } = &asset.tracks()[property.track] else {
                unreachable!()
            };
            let entity = sample
                .target(target)
                .ok_or_else(|| TimelinePlaybackError::MissingTarget(target.clone()))?;
            self.targets.push(entity);
            if property.component.as_str() == crate::MATERIAL_ANIMATION_COMPONENT_ID {
                self.materials
                    .entry(entity)
                    .or_default()
                    .insert(crate::material::field_key(&property.path));
            }
        }
        Ok(())
    }
    pub(super) fn commit(
        &self,
        world: &mut World,
        owner: Entity,
        asset: &TimelineAsset,
        step: &super::ClockStep,
        is_current: impl Fn(&World) -> bool,
    ) -> Result<(), TimelinePlaybackError> {
        // Check the live registry at commit, since systems can replace a writer
        // between preparation and the exclusive property transaction.
        if world.contains_resource::<super::TimelineOutputs>() {
            let appliers = world.get_resource::<crate::PropertyAppliers>();
            for property in &*asset.properties {
                if !appliers
                    .is_some_and(|a| a.rollback_covered(&property.component, &property.path))
                {
                    return Err(TimelinePlaybackError::UncoveredProperty {
                        track: property.track,
                    });
                }
            }
        }
        let samples = asset
            .properties
            .iter()
            .zip(&self.targets)
            .map(|(property, &target)| {
                let TimelineTrack::Property { keyframes, .. } = &asset.tracks()[property.track]
                else {
                    unreachable!()
                };
                PropertySample {
                    target,
                    component: &property.component,
                    path: &property.path,
                    value: match step.fixed {
                        Some(c) => crate::timeline::sampling::sample_at(
                            keyframes,
                            c.nanos,
                            |t| c.key(t),
                            1e-9,
                        ),
                        None => sample_keyframes(keyframes, step.cursor.time),
                    },
                }
            });
        // A setter may invalidate the owner even for a single write.
        let writes = stage_properties(
            world,
            samples,
            |world, target| Ok(world.get_entity(target).ok().map(|_| target)),
            |_| false,
        )
        .map_err(property_error)?
        .ok_or(TimelinePlaybackError::PoseRejected)?;
        match commit_properties(world, writes, true, |world| is_current(world)) {
            Ok(true) => {
                crate::MaterialAnimationSource::Timeline(owner)
                    .retain_fields(world, &self.materials);
                Ok(())
            }
            Ok(false) => Err(TimelinePlaybackError::PoseRejected),
            Err(error) => Err(property_error(error)),
        }
    }
}
