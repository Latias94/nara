use std::time::Duration;

use nara_core::Vec3;
use nara_ecs::{Entity, EntityHashMap, Res, ResMut, Resource};
use nara_scene::{WorldOriginRebaseEvent, WorldOriginRebasePoses3d};

use crate::{AudioClockMode, AudioVelocity3d};

#[derive(Default, Resource)]
pub(crate) struct DopplerHistory {
    pub(crate) gameplay: PoseSamples,
    pub(crate) host_gameplay: PoseSamples,
    realtime: PoseSamples,
}

impl DopplerHistory {
    pub(crate) fn for_clock(&mut self, clock: AudioClockMode) -> &mut PoseSamples {
        match clock {
            AudioClockMode::Gameplay => &mut self.gameplay,
            AudioClockMode::Realtime => &mut self.realtime,
        }
    }
}

#[derive(Default, Clone, PartialEq)]
pub(crate) struct PoseSamples {
    previous: EntityHashMap<PoseSample>,
    current: EntityHashMap<PoseSample>,
}

#[derive(Clone, PartialEq)]
struct PoseSample {
    position: Vec3,
    elapsed: Duration,
}

impl PoseSamples {
    pub(crate) fn encode(&self, world: &nara_ecs::World, out: &mut nara_app::FixedBytes<'_>) {
        use nara_app::FixedCheckpoint;
        for samples in [&self.previous, &self.current] {
            let mut ordered: Vec<_> = samples
                .iter()
                .filter(|(e, _)| {
                    world.get::<crate::AudioListener3d>(**e).is_some()
                        || world
                            .get::<crate::AudioPlayer>(**e)
                            .is_some_and(|p| p.fixed_in_world(world, **e))
                })
                .collect();
            ordered.sort_unstable_by_key(|(e, _)| out.order(**e));
            out.len_prefix(ordered.len());
            for (&e, sample) in ordered {
                out.entity(e);
                out.floats(sample.position.to_array());
                out.duration(sample.elapsed);
            }
        }
    }

    pub(crate) fn sample(
        &mut self,
        entity: Entity,
        position: Vec3,
        elapsed: Duration,
    ) -> Option<AudioVelocity3d> {
        if !position.is_finite() {
            return None;
        }
        self.current
            .insert(entity, PoseSample { position, elapsed });
        let previous = self.previous.get(&entity)?;
        let interval = elapsed.checked_sub(previous.elapsed)?;
        if interval.is_zero() {
            return None;
        }
        let velocity = ((position.as_dvec3() - previous.position.as_dvec3())
            / interval.as_secs_f64())
        .as_vec3();
        velocity.is_finite().then_some(AudioVelocity3d(velocity))
    }

    pub(crate) fn commit(&mut self) {
        std::mem::swap(&mut self.previous, &mut self.current);
        self.current.clear();
    }

    pub(crate) fn clear(&mut self) {
        self.previous.clear();
        self.current.clear();
    }
}

pub(crate) fn rebase_doppler(
    event: Res<WorldOriginRebaseEvent>,
    poses: Option<Res<WorldOriginRebasePoses3d>>,
    mut history: ResMut<DopplerHistory>,
) {
    let history = &mut *history;
    for samples in [
        &mut history.gameplay,
        &mut history.host_gameplay,
        &mut history.realtime,
    ] {
        for (&entity, sample) in samples
            .previous
            .iter_mut()
            .chain(samples.current.iter_mut())
        {
            sample.position = poses.as_ref().map_or_else(
                || sample.position - event.delta,
                |poses| poses.translate_position(entity, sample.position, -event.delta),
            );
        }
    }
}
