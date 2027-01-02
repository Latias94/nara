//! Only gameplay transports participate in fixed replay. Kira handles, callback
//! positions and realtime players stay out of the checkpoint and digest.
use super::*;
use crate::{AudioAcousticBudget, AudioAcousticMaterial3d, AudioOcclusionProbe3d};
use nara_app::{
    FixedBytes, FixedCheckpoint, FixedComponentRestore, FixedRestorePhase, RealTime,
    RuntimeTimeSettings, VirtualTime,
};
use nara_ecs::{EntityHashMap, bevy_ecs::world::EntityWorldMut};
use nara_scene::spatial::Transform;

impl AudioPlayback {
    fn checkpoint_eq(&self, saved: &Self) -> bool {
        self.clip == saved.clip
            && self.command == saved.command
            && self.seek == saved.seek
            && self.state == saved.state
            && self.fade_in == saved.fade_in
            && self.generation == saved.generation
            && self.finishes == saved.finishes
            && self.failed_while_paused == saved.failed_while_paused
            && match (&self.transport, &saved.transport) {
                (None, None) => true,
                (Some(a), Some(b)) => {
                    a.clip.same_content(&b.clip)
                        && a.duration == b.duration
                        && a.bus == b.bus
                        && a.settings == b.settings
                        && a.position == b.position
                        && a.fraction == b.fraction
                        && a.stop_remaining == b.stop_remaining
                        && a.virtualizes == b.virtualizes
                }
                _ => false,
            }
    }

    fn snapshot(&self) -> Self {
        Self {
            clip: self.clip,
            generation: self.generation,
            finishes: self.finishes.clone(),
            transport: self.transport.clone(),
            command: self.command,
            seek: self.seek,
            fade_in: self.fade_in,
            state: self.state,
            error: self.error.clone(),
            failed_while_paused: self.failed_while_paused,
            ..Default::default()
        }
    }
}

impl FixedCheckpoint for AudioPlayer {
    const KEY: &'static str = "nara.audio.clip";
    fn same_fixed_state(&self, saved: &Self) -> bool {
        self.clip == saved.clip
            && self.bus == saved.bus
            && (self.volume + 0.0).to_bits() == (saved.volume + 0.0).to_bits()
            && (self.pitch + 0.0).to_bits() == (saved.pitch + 0.0).to_bits()
            && self.looping == saved.looping
            && self.virtualization == saved.virtualization
            && self.autoplay == saved.autoplay
            && self.despawn_on_finish == saved.despawn_on_finish
            && self.priority == saved.priority
            && self.clock_mode == saved.clock_mode
    }

    fn fixed_in_world(&self, world: &World, owner: Entity) -> bool {
        self.clock_mode == AudioClockMode::Gameplay
            && self.virtualizes(
                world.get::<SpatialAudio2d>(owner).is_some()
                    || world.get::<SpatialAudio3d>(owner).is_some(),
            )
    }

    fn encode(&self, world: &World, owner: Entity, out: &mut FixedBytes<'_>) {
        encode_inputs(world, owner, out);
        out.option(
            world
                .get_resource::<nara_asset::AssetServer>()
                .and_then(|server| server.product(self.clip.id())),
            |out, id| out.bytes(&id.to_bytes()),
        );
        out.option(
            world.resource::<Assets<AudioClip>>().get(self.clip),
            |out, clip| out.u64(clip.content_hash_u64()),
        );
        out.text(self.bus.as_str());
        out.floats([self.volume, self.pitch]);
        out.flag(self.looping);
        out.flag(self.autoplay);
        out.flag(self.despawn_on_finish);
        out.tag(self.priority);
        out.option(self.virtualization, |out, p| out.tag(p as u8));
        out.option(world.get::<AudioPlayback>(owner), |out, p| {
            out.flag(p.clip == Some(self.clip));
            // Reserve the high bit for a nonempty playback history. A pristine
            // transport retains its canonical single-byte state tag.
            let history = p.generation != 0 || !p.finishes.is_empty();
            out.tag(p.state as u8 | (u8::from(history) << 7));
            if history {
                out.u64(p.generation);
                out.len_prefix(p.finishes.len());
                for end in &p.finishes {
                    out.u64(end.generation);
                    out.u64(end.content);
                    out.flag(end.despawn);
                    out.flag(end.clip == self.clip);
                    match end.identity {
                        FinishedClipId::Product(id) => {
                            out.tag(1);
                            out.bytes(&id.to_bytes());
                        }
                        FinishedClipId::Anonymous(n) => {
                            out.tag(0);
                            out.u64(n);
                        }
                    }
                }
            }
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
                out.u64(t.clip.content_hash_u64());
                out.u64(t.fraction as u64);
                out.flag(t.virtualizes);
                out.option(t.stop_remaining, FixedBytes::duration);
                out.flag(t.settings.looping);
                out.floats([t.settings.pitch, t.settings.gain, t.settings.pan]);
            });
        });
    }

    fn related(&self, world: &World, _: Entity, entities: &mut Vec<Entity>) {
        entities.extend(listeners(world));
        entities.extend(acoustic_entities(world));
    }

    fn encode_shared(world: &World, out: &mut FixedBytes<'_>) {
        let d = world.resource::<AudioDopplerSettings>();
        out.floats([d.speed_of_sound, d.min_pitch_ratio, d.max_pitch_ratio]);
        let budget = world.resource::<AudioAcousticBudget>();
        for v in [
            budget.gameplay_rays_per_tick,
            budget.max_active_probes,
            budget.max_stale_ticks,
        ] {
            out.u64(u64::from(v));
        }
        let acoustic = acoustic_entities(world);
        out.len_prefix(acoustic.len());
        for e in acoustic {
            out.entity(e);
            out.option(world.get::<AudioAcousticMaterial3d>(e), |out, m| {
                out.floats([m.transmission(), m.high_frequency_transmission()])
            });
            out.flag(fixed_probe(world, e));
            if fixed_probe(world, e) {
                encode_inputs(world, e, out);
            }
        }
        let mut rows = listeners(world);
        rows.sort_unstable_by_key(|&e| EntityOrderKey::new(e, world.get(e)));
        out.len_prefix(rows.len());
        for e in rows {
            out.entity(e);
            out.flag(world.get::<AudioListener2d>(e).is_some());
            out.flag(world.get::<AudioListener3d>(e).is_some());
            encode_pose(world, e, out);
        }
        world
            .resource::<DopplerHistory>()
            .gameplay
            .encode(world, out);
    }

    fn capture_components(world: &World, owners: &[Entity]) -> FixedComponentRestore {
        // Keep host components as potential prior values. Only saved and newly fixed
        // owners are restored, so unrelated realtime players stay on their host clock.
        let ids = [
            world.component_id::<AudioPlayer>(),
            world.component_id::<AudioPlayback>(),
            world.component_id::<AudioListener2d>(),
            world.component_id::<AudioListener3d>(),
            world.component_id::<SpatialAudio2d>(),
            world.component_id::<SpatialAudio3d>(),
            world.component_id::<AudioVelocity3d>(),
            world.component_id::<AudioAttenuation>(),
            world.component_id::<AudioOcclusionProbe3d>(),
            world.component_id::<AudioOcclusion3d>(),
            world.component_id::<AudioCone3d>(),
            world.component_id::<AudioOcclusion>(),
        ];
        let saved: EntityHashMap<_> = world
            .archetypes()
            .iter()
            .filter(|a| ids.iter().flatten().any(|id| a.contains(*id)))
            .flat_map(|a| a.entities())
            .map(|row| (row.id(), Inputs::capture(world, row.id())))
            .collect();
        let mut fixed = owners.to_vec();
        fixed.sort_unstable();
        fixed.dedup();
        // App restores local controls after plugin finalization. Policy and
        // host deltas belong to the current display frame.
        let settings = world.resource::<RuntimeTimeSettings>();
        let local_pause = settings.explicit_paused() || settings.time_scale() == 0.0;
        let budget = *world.resource::<AudioAcousticBudget>();
        let acoustic = acoustic_entities(world);
        let materials: EntityHashMap<_> = acoustic
            .iter()
            .filter_map(|&e| Some((e, *world.get::<AudioAcousticMaterial3d>(e)?)))
            .collect();
        let mut probes: Vec<_> = acoustic
            .iter()
            .copied()
            .filter(|&e| fixed_probe(world, e))
            .collect();
        probes.sort_unstable();
        let active_listeners = listeners(world);
        let history = world.resource::<DopplerHistory>().gameplay.clone();
        let doppler = *world.resource::<AudioDopplerSettings>();
        Box::new(move |world, phase, extra| {
            if phase == FixedRestorePhase::Finalize {
                {
                    let mut b = world.resource_mut::<AudioAcousticBudget>();
                    b.gameplay_rays_per_tick = budget.gameplay_rays_per_tick;
                    b.max_active_probes = budget.max_active_probes;
                    b.max_stale_ticks = budget.max_stale_ticks;
                }
                if world.resource::<DopplerHistory>().gameplay != history {
                    world
                        .resource_mut::<DopplerHistory>()
                        .gameplay
                        .clone_from(&history);
                }
                if *world.resource::<AudioDopplerSettings>() != doppler {
                    world.insert_resource(doppler);
                }
                let extra_sorted = extra.is_sorted();
                let in_extra = |e: Entity| {
                    if extra_sorted {
                        extra.binary_search(&e).is_ok()
                    } else {
                        extra.contains(&e)
                    }
                };
                let keep = |world: &World, e: Entity| {
                    fixed.binary_search(&e).is_err()
                        && !in_extra(e)
                        && probes.binary_search(&e).is_err()
                        && world.get::<SpatialAudio3d>(e).is_some()
                        && world.get::<AudioOcclusion3d>(e).is_some()
                        && world
                            .get::<AudioPlayer>(e)
                            .is_some_and(|p| p.clock_mode == AudioClockMode::Realtime)
                };
                if world
                    .get_resource::<crate::acoustics::AcousticCache>()
                    .is_some_and(|cache| cache.high.keys().any(|&e| !keep(world, e)))
                {
                    world.resource_scope(
                        |world, mut cache: nara_ecs::Mut<crate::acoustics::AcousticCache>| {
                            cache.high.retain(|&e, _| keep(world, e));
                        },
                    );
                }
                let paused = {
                    let settings = world.resource::<RuntimeTimeSettings>();
                    let real_time = world.resource::<RealTime>();
                    let virtual_time = world.resource::<VirtualTime>();
                    local_pause
                        || settings.policy_paused()
                        || (!real_time.delta.is_zero() && virtual_time.delta.is_zero())
                };
                world.resource::<AudioMixer>().pause_gameplay(paused);
                for &e in fixed.iter().chain(extra) {
                    if let Ok(mut row) = world.get_entity_mut(e)
                        && let Some(player) = row.get::<AudioPlayer>()
                    {
                        let gated = paused && player.clock_mode == AudioClockMode::Gameplay;
                        if let Some(mut playback) = row.get_mut::<AudioPlayback>()
                            && playback.clock_paused != gated
                        {
                            playback.clock_paused = gated;
                        }
                    }
                }
                return Ok(());
            }
            let current = acoustic_entities(world);
            for &e in acoustic.iter().chain(&current) {
                if let Ok(mut row) = world.get_entity_mut(e) {
                    restore(&mut row, phase, &materials.get(&e).copied());
                }
            }
            let mut touched = listeners(world);
            touched.extend_from_slice(&probes);
            touched.extend(current.into_iter().filter(|&e| fixed_probe(world, e)));
            touched.extend_from_slice(&active_listeners);
            touched.extend_from_slice(&fixed);
            touched.extend_from_slice(extra);
            touched.sort_unstable();
            touched.dedup();
            let absent = Inputs::default();
            for e in touched {
                if let Ok(mut row) = world.get_entity_mut(e) {
                    let input = saved.get(&e).unwrap_or(&absent);
                    let tracked = fixed.binary_search(&e).is_ok()
                        || if extra.is_sorted() {
                            extra.binary_search(&e).is_ok()
                        } else {
                            extra.contains(&e)
                        };
                    if !tracked
                        && (probes.binary_search(&e).is_ok() || row.contains::<AudioOcclusion3d>())
                    {
                        restore(&mut row, phase, &input.probe);
                        restore(&mut row, phase, &input.occlusion);
                        restore(&mut row, phase, &input.spatial3);
                    }
                    input.restore(&mut row, phase, tracked);
                }
            }
            Ok(())
        })
    }
}

fn fixed_probe(world: &World, e: Entity) -> bool {
    world.get::<SpatialAudio3d>(e).is_some()
        && world.get::<AudioOcclusion3d>(e).is_some()
        && world
            .get::<AudioPlayer>(e)
            .is_none_or(|p| p.clock_mode == AudioClockMode::Gameplay)
}
// Standalone probes also consume the shared ray budget. Rotation derives from the fixed tick.
fn acoustic_entities(world: &World) -> Vec<Entity> {
    let ids = [
        world.component_id::<AudioAcousticMaterial3d>(),
        world.component_id::<AudioOcclusion3d>(),
    ];
    let mut rows: Vec<_> = world
        .archetypes()
        .iter()
        .filter(|a| ids.iter().flatten().any(|id| a.contains(*id)))
        .flat_map(|a| a.entities())
        .map(|row| row.id())
        .filter(|&e| world.get::<AudioAcousticMaterial3d>(e).is_some() || fixed_probe(world, e))
        .collect();
    rows.sort_unstable_by_key(|&e| EntityOrderKey::new(e, world.get(e)));
    rows
}
fn listeners(world: &World) -> Vec<Entity> {
    let ids = [
        world.component_id::<AudioListener2d>(),
        world.component_id::<AudioListener3d>(),
    ];
    world
        .archetypes()
        .iter()
        .filter(|a| ids.iter().flatten().any(|id| a.contains(*id)))
        .flat_map(|a| a.entities())
        .map(|row| row.id())
        .collect()
}

fn restore<T: Component + Clone + PartialEq>(
    row: &mut EntityWorldMut<'_>,
    phase: FixedRestorePhase,
    saved: &Option<T>,
) {
    restore_with(row, phase, saved, T::eq);
}

fn restore_with<T: Component + Clone>(
    row: &mut EntityWorldMut<'_>,
    phase: FixedRestorePhase,
    saved: &Option<T>,
    equal: impl Fn(&T, &T) -> bool,
) {
    match (phase, saved) {
        (FixedRestorePhase::Write, Some(value))
            if row.get::<T>().is_none_or(|current| !equal(current, value)) =>
        {
            row.insert(value.clone());
        }
        (FixedRestorePhase::Prune, None) if row.contains::<T>() => {
            row.remove::<T>();
        }
        _ => (),
    }
}

fn marker<T: Component + Default>(
    row: &mut EntityWorldMut<'_>,
    phase: FixedRestorePhase,
    saved: bool,
) {
    if saved && !row.contains::<T>() && phase == FixedRestorePhase::Write {
        row.insert(T::default());
    }
    if !saved && row.contains::<T>() && phase == FixedRestorePhase::Prune {
        row.remove::<T>();
    }
}

macro_rules! inputs {
    ($($field:ident: $ty:ty),*) => {
        #[derive(Default)]
        struct Inputs {
            playback: Option<AudioPlayback>, listener2: bool, listener3: bool,
            disabled: bool, identity: Option<EntityIdentity>,
            $( $field: Option<$ty>, )*
        }
        impl Inputs {
            fn capture(world: &World, e: Entity) -> Self {
                Self {
                    playback: world.get::<AudioPlayback>(e).map(AudioPlayback::snapshot),
                    disabled: world.get::<nara_ecs::Disabled>(e).is_some(),
                    identity: world.get::<EntityIdentity>(e).copied(),
                    listener2: world.get::<AudioListener2d>(e).is_some(),
                    listener3: world.get::<AudioListener3d>(e).is_some(),
                    $( $field: world.get::<$ty>(e).cloned(), )*
                }
            }
            fn present(&self) -> bool { self.playback.is_some() || self.listener2 || self.listener3 $( || self.$field.is_some() )* }
        }
    };
}
inputs!(player: AudioPlayer, spatial2: SpatialAudio2d, spatial3: SpatialAudio3d,
    transform: Transform, global: GlobalTransform, exact: SpatialAffineOverride,
    velocity: AudioVelocity3d, cone: AudioCone3d, attenuation: AudioAttenuation, probe: AudioOcclusionProbe3d,
    manual: AudioOcclusion, occlusion: AudioOcclusion3d);

impl Inputs {
    fn restore(&self, row: &mut EntityWorldMut<'_>, phase: FixedRestorePhase, player: bool) {
        marker::<AudioListener2d>(row, phase, self.listener2);
        marker::<AudioListener3d>(row, phase, self.listener3);
        if player {
            restore_with(row, phase, &self.player, AudioPlayer::same_fixed_state);
            restore(row, phase, &self.spatial2);
            restore(row, phase, &self.spatial3);
            restore(row, phase, &self.cone);
            restore(row, phase, &self.attenuation);
            restore(row, phase, &self.probe);
            restore(row, phase, &self.manual);
            restore(row, phase, &self.occlusion);
            match (&self.playback, phase) {
                (Some(saved), FixedRestorePhase::Write)
                    if row
                        .get::<AudioPlayback>()
                        .is_none_or(|p| !p.checkpoint_eq(saved)) =>
                {
                    let mut value = saved.snapshot();
                    value.resync = true;
                    if let Some(mut live) = row.get_mut::<AudioPlayback>() {
                        // A seek cannot change the clip or reroute the existing voice.
                        if let (Some(current), Some(target)) = (&live.transport, &saved.transport)
                            && current.bus == target.bus
                            && current.clip.same_content(&target.clip)
                        {
                            value.voice = live.voice.take();
                            value.residency = live.residency;
                        }
                        value.delivered_through = live.delivered_through;
                        value.sends = live.sends;
                        *live = value;
                    } else {
                        row.insert(value);
                    }
                }
                (None, FixedRestorePhase::Prune) => {
                    row.remove::<AudioPlayback>();
                }
                _ => (),
            }
        }
        restore(row, phase, &self.velocity);
        // Claiming a previously unrelated host entity must not remove its poses.
        if !self.present() {
            return;
        }
        marker::<nara_ecs::Disabled>(row, phase, self.disabled);
        restore(row, phase, &self.identity);
        restore(row, phase, &self.transform);
        restore(row, phase, &self.global);
        restore(row, phase, &self.exact);
    }
}

fn encode_pose(world: &World, e: Entity, out: &mut FixedBytes<'_>) {
    out.flag(world.get::<nara_ecs::Disabled>(e).is_some());
    out.option(world.get::<EntityIdentity>(e), |out, v| {
        out.bytes(v.0.as_uuid().as_bytes())
    });
    out.option(world.get::<Transform>(e), |out, v| {
        out.floats(v.translation.to_array());
        out.quat(v.rotation.to_array());
        out.floats(v.scale.to_array());
    });
    out.option(world.get::<GlobalTransform>(e), |out, v| {
        out.floats(v.affine().to_cols_array())
    });
    out.option(world.get::<SpatialAffineOverride>(e), |out, v| {
        for channel in v.0.to_cols_array() {
            out.f64(channel);
        }
    });
    out.option(world.get::<AudioVelocity3d>(e), |out, v| {
        out.floats(v.0.to_array())
    });
}

fn encode_inputs(world: &World, e: Entity, out: &mut FixedBytes<'_>) {
    use crate::AttenuationModel::*;
    encode_pose(world, e, out);
    out.option(world.get::<SpatialAudio2d>(e), |out, v| {
        out.floats([v.min_distance, v.max_distance])
    });
    out.option(world.get::<SpatialAudio3d>(e), |out, v| {
        out.floats([v.min_distance, v.max_distance, v.doppler_factor])
    });
    out.option(world.get::<AudioCone3d>(e), |out, v| {
        out.floats([v.inner_angle, v.outer_angle, v.outer_gain])
    });
    out.option(world.get::<AudioOcclusion>(e), |out, v| {
        out.floats([v.factor, v.min_gain])
    });
    out.option(world.get::<AudioOcclusion3d>(e), |out, v| {
        out.floats([
            v.occlusion_factor,
            v.occluded_cutoff_hz,
            v.clear_cutoff_hz,
            v.max_gain_attenuation_db,
            v.smoothing_speed,
        ])
    });
    out.option(world.get::<AudioOcclusionProbe3d>(e), |out, v| {
        out.f32(v.spread_radius);
        out.u64(v.collision_mask.0.into());
        out.flag(v.ignore_source_body);
        out.flag(v.ignore_listener_body);
    });
    out.option(world.get::<AudioAttenuation>(e), |out, v| {
        out.option(v.pan_width, FixedBytes::f32);
        match v.model {
            Linear => out.tag(0),
            InverseDistance { rolloff } => {
                out.tag(1);
                out.f32(rolloff);
            }
            Logarithmic { rolloff } => {
                out.tag(2);
                out.f32(rolloff);
            }
            Exponential { exponent } => {
                out.tag(3);
                out.f32(exponent);
            }
        }
    });
}
