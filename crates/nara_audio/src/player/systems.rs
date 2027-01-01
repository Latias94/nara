use super::*;

/// Installs audio resources and the Doppler origin-rebase handler during world setup.
/// An existing clip store is retained.
pub fn setup_audio(world: &mut World, mixer: AudioMixer) {
    world.init_resource::<Assets<AudioClip>>();
    world.init_resource::<crate::AudioClipPcmTracker>();
    world.init_resource::<AudioDopplerSettings>();
    world.init_resource::<PhysicalVoices>();
    world.init_resource::<crate::AudioRollbackReconciler>();
    world.init_resource::<crate::AudioAcousticBudget>();
    world.init_resource::<crate::AudioAcousticQuality>();
    world.init_resource::<crate::acoustics::AcousticCache>();
    world.init_resource::<AudioVoiceBudget>();
    world.init_resource::<AudioVoiceDiagnostics>();
    if !world.contains_resource::<DopplerHistory>() {
        world.init_resource::<DopplerHistory>();
        world.get_resource_or_init::<Schedules>().add_systems(
            WorldOriginRebase,
            rebase_doppler.in_set(OriginRebaseHandlerSet::Audio),
        );
    }
    world
        .get_resource_or_init::<crate::mixer::OutputGenerations>()
        .track(&mixer.pump);
    world.insert_resource(mixer);
}

impl AudioPlayerUpdate<'_, '_> {
    fn gameplay_elapsed(&mut self) -> Option<Duration> {
        let time = self.fixed_time.as_ref()?;
        let paused_frame = self.frame_status.as_ref().filter(|status| {
            status.simulation_paused
                || (!status.real_delta.is_zero() && status.virtual_delta.is_zero())
        });
        let paused = time.delta().is_zero()
            && (self
                .time_settings
                .as_ref()
                .is_some_and(|settings| settings.paused() || settings.time_scale() == 0.0)
                || paused_frame.is_some_and(|status| {
                    self.real_time
                        .as_ref()
                        .is_none_or(|real| status.frame == real.frame)
                }));
        let first_tick_after_pause = paused_frame
            .is_some_and(|status| time.tick().checked_sub(status.fixed_tick) == Some(1));
        if paused || first_tick_after_pause {
            self.position_history.host_gameplay.clear();
            self.position_history
                .for_clock(AudioClockMode::Gameplay)
                .clear();
        }
        (!paused).then_some(time.elapsed())
    }

    pub(super) fn run(&mut self, clock: Option<AudioClockMode>) {
        use AudioClockMode::{Gameplay, Realtime};

        // Plugin ticks receive an explicit fixed interval, even when the display is
        // paused. Only independently scheduled hosts infer pauses from frame status.
        let gameplay_elapsed = if clock.is_none() && self.simulation.is_none() {
            self.gameplay_elapsed()
        } else {
            self.fixed_time.as_ref().map(|time| time.elapsed())
        };
        let simulation = self.simulation.is_some();
        if simulation && clock == Some(Realtime) {
            return;
        }
        let manual = if simulation {
            Duration::ZERO
        } else {
            std::mem::take(&mut self.mixer.manual_delta)
        };
        // A directly scheduled host owns both mock clocks. Plugin schedules advance
        // exactly one clock, even when no physical voices need rendering.
        let (gameplay_delta, realtime_delta) = if clock.is_none() && !manual.is_zero() {
            (manual, manual)
        } else {
            (
                self.fixed_time.as_ref().map_or(manual, |t| t.delta()),
                self.real_time.as_ref().map_or(manual, |t| t.delta),
            )
        };
        self.candidates.clear();
        let realtime_elapsed = self.real_time.as_ref().map(|time| time.elapsed);
        let listener = self
            .listeners
            .iter()
            .filter_map(|(entity, transforms)| {
                ListenerPose2d::from_pose(pose_2d(transforms)).map(|pose| (entity, pose))
            })
            .min_by_key(|(entity, _)| {
                EntityOrderKey::new(*entity, self.identities.get(*entity).ok())
            })
            .map(|(_, pose)| pose);
        let listener_3d = ordered_listener_3d(
            self.listeners_3d
                .iter()
                .map(|(entity, global, _)| (entity, global)),
            |entity| self.identities.get(entity).ok(),
        )
        .and_then(|(entity, global)| {
            let (_, _, velocity) = self.listeners_3d.get(entity).ok()?;
            let global = self
                .listener_poses_3d
                .as_ref()
                .map_or(*global, |poses| poses.resolve(entity, global));
            Some((entity, global, velocity))
        });
        let [gameplay_listener, realtime_listener] =
            [(Gameplay, gameplay_elapsed), (Realtime, realtime_elapsed)].map(|(mode, elapsed)| {
                if (simulation && mode == Realtime) || clock.is_some_and(|clock| clock != mode) {
                    return None;
                }
                let (entity, global, velocity) = listener_3d?;
                let estimated = elapsed.and_then(|elapsed| {
                    self.position_history.for_clock(mode).sample(
                        entity,
                        global.translation(),
                        elapsed,
                    )
                });
                ListenerPose3d::from_global(&global, velocity.or(estimated.as_ref()))
            });
        let zones_active = !simulation && self.mixer.has_reverb_sends();
        let mut zones_resolved = false;
        let mut wet_sends = 0;
        if !simulation {
            self.blends.retain(|id, _| self.players.contains(*id));
        }

        for (
            entity,
            player,
            mut playback,
            spatial,
            transforms,
            spatial_3d,
            global_3d,
            velocity,
            attenuation,
            cone,
            occlusion,
            occlusion_3d,
        ) in &mut self.players
        {
            let virtualizes = player.virtualizes(spatial.is_some() || spatial_3d.is_some());
            if self.simulation.is_some() && (!virtualizes || player.clock_mode == Realtime) {
                // Replay never kills, despawns or retargets a live presentation voice.
                continue;
            }
            if !simulation && !playback.finishes.is_empty() {
                playback.notify_end(entity, player, &mut self.commands);
            }
            if clock.is_some_and(|mode| player.clock_mode != mode) {
                // Share the budget across both clocks without ticking the other transport.
                playback.enqueue(
                    entity,
                    self.identities.get(entity).ok(),
                    &self.mixer,
                    &self.budget,
                    &mut self.candidates,
                );
                continue;
            }
            playback.clock_paused = player.clock_mode == Gameplay
                && gameplay_elapsed.is_none()
                && self.fixed_time.is_some();
            let (listener_3d, elapsed) = match player.clock_mode {
                Gameplay => (gameplay_listener, gameplay_elapsed),
                Realtime => (realtime_listener, realtime_elapsed),
            };
            let estimated = spatial_3d
                .filter(|spatial| spatial.doppler_factor > 0.0)
                .and(global_3d)
                .and_then(|pose| {
                    let history = if !virtualizes && player.clock_mode == Gameplay {
                        &mut self.position_history.host_gameplay
                    } else {
                        self.position_history.for_clock(player.clock_mode)
                    };
                    history.sample(entity, pose.translation(), elapsed?)
                });
            let velocity = velocity.or(estimated.as_ref());
            // Transient voices need the room impulse at onset. Their route changes
            // still pass through the renderer's ten millisecond ramp.
            let has_blend = self.blends.contains_key(&entity);
            let delta = match player.clock_mode {
                Gameplay => gameplay_delta,
                Realtime => realtime_delta,
            };
            let settings = |mixer: &AudioMixer, started: bool| {
                let reset = started || !has_blend;
                let attenuation = attenuation.copied().unwrap_or_default();
                let spatial = if let Some(spatial_3d) = spatial_3d {
                    SpatialMix::spatial_3d(
                        *spatial_3d,
                        attenuation,
                        cone,
                        global_3d,
                        listener_3d,
                        velocity,
                        *self.doppler,
                    )
                } else {
                    spatial.map_or(SpatialMix::CENTER, |spatial| {
                        SpatialMix::spatial_2d(
                            *spatial,
                            attenuation,
                            transforms
                                .map(|transforms| pose_2d(transforms).translation().truncate())
                                .filter(|position| position.is_finite()),
                            listener,
                        )
                    })
                };
                let sends = match (spatial_3d, global_3d, listener_3d) {
                    (Some(_), Some(emitter), Some(listener)) if zones_active => {
                        if !zones_resolved {
                            resolve_reverb_zones(
                                mixer,
                                self.zones.iter(),
                                listener,
                                &mut self.resolved_zones,
                            );
                            zones_resolved = true;
                        }
                        reverb_sends(&self.resolved_zones, emitter.translation())
                    }
                    _ => SpatialSendLevels::default(),
                };
                let mut sends = sends;
                if zones_active && spatial_3d.is_some() {
                    let blend = self.blends.entry(entity).or_default();
                    crate::spatial::blend_zones(
                        blend,
                        &mut sends,
                        if reset { 1. } else { delta.as_secs_f32() },
                        self.acoustic_budget.max_zone_sends_per_voice as usize,
                    );
                    wet_sends += sends.iter().filter(|s| s.level > 0.).count() as u32;
                }
                let mut settings = player.voice_settings(
                    spatial,
                    occlusion.copied().unwrap_or_default(),
                    spatial_3d.and(occlusion_3d),
                    sends,
                )?;
                if !simulation
                    && let Some(o) = spatial_3d.and(occlusion_3d)
                    && let Some(&high) = self.acoustic_cache.high.get(&entity)
                    && high != o.occlusion_factor
                {
                    let (_, filter) = AudioOcclusion3d {
                        occlusion_factor: high,
                        ..*o
                    }
                    .mix();
                    settings.occlusion = Some(
                        occlusion
                            .and_then(|m| m.mix().1)
                            .filter(|m| m.cutoff_hz < filter.cutoff_hz)
                            .unwrap_or(filter),
                    );
                }
                Ok(settings)
            };
            let delta = match player.clock_mode {
                Gameplay => gameplay_delta,
                Realtime => realtime_delta,
            };
            if playback
                .prepare(
                    player,
                    settings,
                    &self.clips,
                    self.states.as_deref(),
                    &self.mixer,
                    budget::Tick {
                        product: self
                            .server
                            .as_ref()
                            .and_then(|s| s.product(player.clip.id())),
                        delta,
                        virtualizes,
                        direct: clock.is_none() && !simulation,
                    },
                )
                .is_some()
                && !simulation
            {
                playback.notify_end(entity, player, &mut self.commands);
            }
            if simulation {
                playback.resync = true;
            } else {
                playback.enqueue(
                    entity,
                    self.identities.get(entity).ok(),
                    &self.mixer,
                    &self.budget,
                    &mut self.candidates,
                );
            }
        }
        if !simulation {
            if zones_resolved || clock != Some(Realtime) {
                self.mixer.acoustics.active_zones = if zones_resolved {
                    self.resolved_zones.len() as u32
                } else {
                    0
                };
                self.mixer.acoustics.wet_sends = wet_sends;
            }
            self.allocate();
        }
        for mode in [Gameplay, Realtime] {
            if clock.is_none_or(|clock| clock == mode) && !(simulation && mode == Realtime) {
                if mode == Gameplay && !simulation {
                    self.position_history.host_gameplay.commit();
                }
                self.position_history.for_clock(mode).commit();
            }
        }
    }
}

/// Realizes the latest logical checkpoint without ticking either clock. Hosts that
/// drive simulation-only batches can call this once after the final replay tick.
pub fn reconcile_audio_voices(mut update: AudioPlayerUpdate) {
    if update.simulation.is_some() {
        return;
    }
    update.candidates.clear();
    for (entity, player, mut playback, ..) in &mut update.players {
        if !playback.finishes.is_empty() {
            playback.notify_end(entity, player, &mut update.commands);
        }
        playback.enqueue(
            entity,
            update.identities.get(entity).ok(),
            &update.mixer,
            &update.budget,
            &mut update.candidates,
        );
    }
    update.allocate();
    if update.mixer.output() == crate::AudioOutput::Mock {
        update.mixer.advance_mock(std::time::Duration::ZERO);
    }
}

/// Submits commands and observes natural completion for all players when scheduled directly.
/// Run after scene propagation and any host-owned mock audio clock advance. When present,
/// [`FixedTime`] and [`RealTime`] supply the Doppler sample times for gameplay and realtime
/// players, respectively. These deltas also advance directly scheduled logical transports
/// when no mock advance was supplied. Hosts without clocks can submit a delta using
/// [`AudioMixer::advance_logical`].
pub fn update_audio_players(mut players: AudioPlayerUpdate) {
    players.run(None);
}
