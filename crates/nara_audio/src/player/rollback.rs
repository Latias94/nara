//! Only gameplay transports participate in fixed replay. Kira handles, callback
//! positions and realtime players stay out of the checkpoint and digest.
use super::*;
use nara_app::{FixedBytes, FixedCheckpoint, FixedRestore};

impl AudioPlayback {
    fn snapshot(&self) -> Self {
        Self {
            clip: self.clip,
            voice: None,
            transport: self.transport.clone(),
            command: self.command,
            seek: self.seek,
            fade_in: self.fade_in,
            state: self.state,
            error: self.error.clone(),
            failed_while_paused: self.failed_while_paused,
        }
    }
}

impl FixedCheckpoint for AudioPlayer {
    const KEY: &'static str = "nara.audio.clip";

    fn fixed_in_world(&self, world: &World, owner: Entity) -> bool {
        self.clock_mode == AudioClockMode::Gameplay
            && self.virtualizes(
                world.get::<SpatialAudio2d>(owner).is_some()
                    || world.get::<SpatialAudio3d>(owner).is_some(),
            )
    }

    fn encode(&self, world: &World, owner: Entity, out: &mut FixedBytes<'_>) {
        out.option(world.get::<AudioOcclusion3d>(owner), |out, value| {
            out.f32(value.occlusion_factor)
        });
        out.option(world.get::<AudioOcclusion>(owner), |out, value| {
            out.floats([value.factor, value.min_gain])
        });
        out.text(self.bus.as_str());
        out.floats([self.volume, self.pitch]);
        out.flag(self.looping);
        out.flag(self.autoplay);
        out.flag(self.despawn_on_finish);
        out.tag(self.priority);
        out.option(self.virtualization, |out, p| out.tag(p as u8));
        out.option(world.get::<AudioPlayback>(owner), |out, p| {
            out.flag(p.clip == Some(self.clip));
            out.tag(p.state as u8);
            out.flag(p.failed_while_paused);
            out.duration(p.fade_in);
            out.option(p.seek, FixedBytes::duration);
            out.option(p.command, |out, c| match c {
                PlaybackCommand::Play(fade) => {
                    out.tag(0);
                    out.duration(fade);
                }
                PlaybackCommand::Stop(fade) => {
                    out.tag(1);
                    out.duration(fade);
                }
                PlaybackCommand::Pause => out.tag(2),
                PlaybackCommand::Resume => out.tag(3),
            });
            out.option(p.transport.as_ref(), |out, t| {
                out.text(t.bus.as_str());
                out.duration(t.duration);
                out.duration(t.position);
                out.tag(t.residency as u8);
                out.flag(t.bus_paused);
                out.flag(t.settings.looping);
                out.floats([t.settings.pitch, t.settings.gain, t.settings.pan]);
            });
        });
    }

    fn encode_shared(world: &World, out: &mut FixedBytes<'_>) {
        let budget = world.resource::<AudioVoiceBudget>();
        out.u64(budget.max_physical_voices as u64);
        out.f32(budget.audibility_threshold);
    }

    fn capture_related(world: &World, owners: &[Entity]) -> FixedRestore {
        let transports: Vec<_> = owners
            .iter()
            .filter_map(|&entity| {
                Some((
                    entity,
                    world.get::<AudioPlayback>(entity)?.snapshot(),
                    world.get::<AudioOcclusion3d>(entity).copied(),
                    world.get::<AudioOcclusion>(entity).copied(),
                ))
            })
            .collect();
        let diagnostics = *world.resource::<AudioVoiceDiagnostics>();
        let budget = *world.resource::<AudioVoiceBudget>();
        let history = world.resource::<DopplerHistory>().gameplay.clone();
        Box::new(move |world| {
            world.insert_resource(budget);
            world.insert_resource(diagnostics);
            world
                .resource_mut::<DopplerHistory>()
                .gameplay
                .clone_from(&history);
            for (entity, saved, spatial_occlusion, manual_occlusion) in &transports {
                if let Ok(mut row) = world.get_entity_mut(*entity) {
                    row.insert(saved.snapshot());
                    if let Some(value) = spatial_occlusion {
                        row.insert(*value);
                    } else {
                        row.remove::<AudioOcclusion3d>();
                    }
                    if let Some(value) = manual_occlusion {
                        row.insert(*value);
                    } else {
                        row.remove::<AudioOcclusion>();
                    }
                }
            }
        })
    }
}
