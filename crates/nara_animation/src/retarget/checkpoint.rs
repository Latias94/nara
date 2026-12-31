use nara_app::{
    FixedBytes, FixedCheckpoint, FixedComponentRestore, FixedDigestError, FixedRestorePhase,
};
use nara_asset::Assets;
use nara_ecs::{
    Component, Entity, World,
    bevy_ecs::{entity::EntityHashMap, world::EntityWorldMut},
};
use nara_reflect::Schema;

use crate::SimClock;

use super::{
    AnimationRetarget3d, AnimationRetargetClock, AnimationRetargetMap, AnimationRetargetSource,
    RetargetRootMotion, SkeletalAnimationClip,
    rig::{ModelRigs, Rig},
    runtime::{effective_clock, invalidate_bindings},
};

impl FixedCheckpoint for AnimationRetargetClock {
    const KEY: &'static str = "nara.retarget-clock.v1";
    fn same_fixed_state(&self, saved: &Self) -> bool {
        self == saved
    }

    fn fixed(&self) -> bool {
        self.0 == SimClock::Fixed
    }

    fn encode(&self, _: &World, _: Entity, out: &mut FixedBytes<'_>) {
        out.tag(self.0 as u8);
    }
}

impl FixedCheckpoint for AnimationRetarget3d {
    const KEY: &'static str = "nara.retarget.v1";
    fn same_fixed_state(&self, saved: &Self) -> bool {
        self == saved
    }

    fn fixed_in_world(&self, world: &World, owner: Entity) -> bool {
        effective_clock(world, owner, None) == SimClock::Fixed
    }

    fn related(&self, world: &World, owner: Entity, entities: &mut Vec<Entity>) {
        let mut rigs = ModelRigs::default();
        let mut include = |entity| {
            entities.push(entity);
            rigs.prepare(world, entity);
            if let Some(rig) = Rig::resolve(world, &rigs, entity) {
                entities.extend(rig.model_root);
                entities.extend_from_slice(rig.skin.joints());
            }
        };
        match self.target {
            Some(target) => target
                .resolve(world, owner)
                .into_iter()
                .for_each(&mut include),
            None => include(owner),
        }
        if let AnimationRetargetSource::Live(source) = self.source
            && let Some(entity) = source.resolve(world, owner)
        {
            include(entity);
        }
    }

    fn capture_components(world: &World, owners: &[Entity]) -> FixedComponentRestore {
        // Record host-side values as well. A fixed driver can claim an already existing
        // entity or replace a presentation driver during the abandoned execution.
        let saved = RetargetComponents::capture(world);
        let mut fixed = owners.to_vec();
        fixed.extend(saved.iter().filter_map(|(&entity, components)| {
            (components.driver.is_none()
                && components.clock == Some(AnimationRetargetClock(SimClock::Fixed)))
            .then_some(entity)
        }));
        fixed.sort_unstable();
        Box::new(move |world, phase, extra| {
            let touched = fixed.iter().copied().chain(
                extra
                    .iter()
                    .copied()
                    .filter(|entity| fixed.binary_search(entity).is_err()),
            );
            let absent = RetargetComponents::default();
            match phase {
                FixedRestorePhase::Write | FixedRestorePhase::Prune => {
                    for entity in touched {
                        if let Ok(mut row) = world.get_entity_mut(entity) {
                            let components = saved.get(&entity).unwrap_or(&absent);
                            if phase == FixedRestorePhase::Write {
                                components.write(&mut row);
                            } else {
                                components.prune(&mut row);
                            }
                        }
                    }
                }
                FixedRestorePhase::Finalize => invalidate_bindings(world, touched),
            }
            Ok(())
        })
    }

    fn encode(&self, world: &World, owner: Entity, out: &mut FixedBytes<'_>) {
        out.option(world.get::<AnimationRetargetClock>(owner), |out, clock| {
            out.tag(clock.0 as u8)
        });
        out.option(self.target, |out, target| {
            out.option(target.resolve(world, owner), |out, entity| {
                out.entity(entity)
            });
        });
        out.option(self.map(world, owner), encode_map);
        let (clip, time) = match self.source {
            AnimationRetargetSource::Live(source) => {
                out.tag(0);
                out.option(source.resolve(world, owner), |out, entity| {
                    out.entity(entity)
                });
                return;
            }
            AnimationRetargetSource::Clip { clip, time } => {
                out.tag(1);
                (clip, time)
            }
            AnimationRetargetSource::PlayingClip { clip, elapsed } => {
                out.tag(2);
                (clip, elapsed)
            }
        };
        out.duration(time);
        crate::checkpoint::asset(world, clip, out);
        out.option(
            world
                .get_resource::<Assets<SkeletalAnimationClip>>()
                .and_then(|assets| assets.get(clip)),
            |out, asset| {
                out.cached_asset_bytes(crate::checkpoint::key(world, clip), |out| {
                    asset.encode_fixed(out)
                });
            },
        );
    }
}

#[derive(Default)]
struct RetargetComponents {
    driver: Option<AnimationRetarget3d>,
    clock: Option<AnimationRetargetClock>,
    map: Option<AnimationRetargetMap>,
}

impl RetargetComponents {
    fn capture(world: &World) -> EntityHashMap<Self> {
        let ids = [
            world.component_id::<AnimationRetarget3d>(),
            world.component_id::<AnimationRetargetClock>(),
            world.component_id::<AnimationRetargetMap>(),
        ];
        world
            .archetypes()
            .iter()
            .filter(|archetype| ids.into_iter().flatten().any(|id| archetype.contains(id)))
            .flat_map(|archetype| archetype.entities())
            .map(|row| {
                let entity = row.id();
                (
                    entity,
                    Self {
                        driver: world.get::<AnimationRetarget3d>(entity).copied(),
                        clock: world.get::<AnimationRetargetClock>(entity).copied(),
                        map: world.get::<AnimationRetargetMap>(entity).cloned(),
                    },
                )
            })
            .collect()
    }

    fn write(&self, row: &mut EntityWorldMut<'_>) {
        write_component(row, self.driver.as_ref());
        write_component(row, self.clock.as_ref());
        write_component(row, self.map.as_ref());
    }

    fn prune(&self, row: &mut EntityWorldMut<'_>) {
        if self.driver.is_none() {
            row.remove::<AnimationRetarget3d>();
        }
        if self.clock.is_none() {
            row.remove::<AnimationRetargetClock>();
        }
        if self.map.is_none() {
            row.remove::<AnimationRetargetMap>();
        }
    }
}

fn write_component<T: Component + Clone + PartialEq>(
    row: &mut EntityWorldMut<'_>,
    saved: Option<&T>,
) {
    if let Some(saved) = saved
        && row.get::<T>() != Some(saved)
    {
        row.insert(saved.clone());
    }
}

fn encode_map(out: &mut FixedBytes<'_>, map: &AnimationRetargetMap) {
    // Postcard coalesces custom serializer errors. Classify nonfinite fields before encoding.
    let rules_finite = map.rules.iter().all(|rule| {
        rule.twist
            .is_none_or(|twist| twist.axis.is_finite() && twist.weight.is_finite())
    });
    let heights_finite = match map.root_motion {
        RetargetRootMotion::Joint {
            source_hip_height,
            target_hip_height,
            ..
        } => source_hip_height
            .into_iter()
            .chain(target_hip_height)
            .all(f32::is_finite),
        RetargetRootMotion::HumanoidHips | RetargetRootMotion::Disabled => true,
    };
    if rules_finite && heights_finite {
        let mut map = map.clone();
        for rule in &mut map.rules {
            if let Some(twist) = &mut rule.twist {
                twist.axis += nara_core::Vec3::ZERO;
                twist.weight += 0.;
            }
        }
        if let RetargetRootMotion::Joint {
            source_hip_height,
            target_hip_height,
            ..
        } = &mut map.root_motion
        {
            for height in source_hip_height.iter_mut().chain(target_hip_height) {
                *height += 0.;
            }
        }
        out.encoded_bytes(map.encode_postcard());
    } else {
        out.fail(FixedDigestError::NonFinite);
    }
}
