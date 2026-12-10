use bevy_ecs::{
    entity::EntityHashMap,
    prelude::{Entity, Res, ResMut, Resource},
};
use nara_core::Vec3;
use nara_scene::WorldOriginRebaseEvent;

use crate::{AudioClockMode, AudioVelocity3d};

#[derive(Default, Resource)]
pub(crate) struct DopplerHistory {
    gameplay: PoseSamples,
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

#[derive(Default)]
pub(crate) struct PoseSamples {
    previous: EntityHashMap<Vec3>,
    current: EntityHashMap<Vec3>,
}

impl PoseSamples {
    pub(crate) fn sample(
        &mut self,
        entity: Entity,
        current: Vec3,
        seconds: f32,
    ) -> Option<AudioVelocity3d> {
        if seconds <= 0.0 || !current.is_finite() {
            return None;
        }
        self.current.insert(entity, current);
        let previous = self.previous.get(&entity)?;
        let velocity = (current - *previous) / seconds;
        velocity.is_finite().then_some(AudioVelocity3d(velocity))
    }

    pub(crate) fn commit(&mut self) {
        std::mem::swap(&mut self.previous, &mut self.current);
        self.current.clear();
    }
}

pub(crate) fn rebase_doppler(
    event: Res<WorldOriginRebaseEvent>,
    mut history: ResMut<DopplerHistory>,
) {
    let history = &mut *history;
    for samples in [&mut history.gameplay, &mut history.realtime] {
        for position in samples.previous.values_mut() {
            *position -= event.delta;
        }
    }
}
