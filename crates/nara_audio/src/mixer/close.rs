//! Only control destroys the detached renderer. A late renderer keeps its return
//! ring alive even if its original app or device epoch has already gone away.
use super::{AudioMixer, RenderControl, admission::SharedPool};
use nara_app::{
    RuntimeCloseContext, RuntimeCloseParticipant, RuntimeCloseParticipantError,
    RuntimeCloseProgress,
};
use std::sync::{
    Mutex, TryLockError,
    atomic::{AtomicBool, Ordering},
};
#[cfg(not(target_family = "wasm"))]
use std::time::{Duration, Instant};

pub(super) struct ExitGuard(pub(super) RenderControl, bool);
impl ExitGuard {
    pub(super) fn new(control: RenderControl) -> Self {
        Self(control, true)
    }
}

// Shutdown never resumes a poisoned producer. Only observe the independent exit
// endpoint, then destroy the entire quarantined epoch outside the lock.
fn returned(control: &RenderControl) -> bool {
    match control.render.try_lock() {
        Ok(render) => render.returned(),
        Err(TryLockError::Poisoned(error)) => error.get_ref().returned(),
        Err(TryLockError::WouldBlock) => false,
    }
}
impl Drop for ExitGuard {
    fn drop(&mut self) {
        retry_late_reclaim(true);
        if !self.1 || returned(&self.0) {
            return;
        }
        #[cfg(not(target_family = "wasm"))]
        {
            let until = Instant::now() + Duration::from_millis(20);
            while Instant::now() < until {
                std::thread::sleep(Duration::from_millis(1));
                if returned(&self.0) {
                    return;
                }
            }
        }
        sustain(self.0.clone());
    }
}

// The registry remains the owner even if the OS refuses to create a worker.
// WebAudio normally returns synchronously and can also reap on the next close.
static LATE: Mutex<Vec<RenderControl>> = Mutex::new(Vec::new());
static NEEDS_DRAIN: AtomicBool = AtomicBool::new(false);
fn reap_late() -> bool {
    let mut controls = std::mem::take(
        &mut *LATE
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner),
    );
    controls.retain(|control| !returned(control));
    let mut pending = LATE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    pending.extend(controls);
    pending.is_empty()
}
#[cfg(not(target_family = "wasm"))]
fn start_late_worker() -> bool {
    static WORKER: Mutex<Option<std::thread::Thread>> = Mutex::new(None);
    let mut worker = WORKER
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(thread) = worker.as_ref() {
        thread.unpark();
        return true;
    }
    let Ok(handle) = std::thread::Builder::new()
        .name("nara-audio-output-reaper".into())
        .spawn(|| {
            loop {
                if reap_late() {
                    std::thread::park();
                } else {
                    std::thread::park_timeout(Duration::from_millis(10));
                }
            }
        })
    else {
        return false;
    };
    *worker = Some(handle.thread().clone());
    true
}

// Control only. Claim one pass before destroying anything, so a destructor
// can reenter maintenance or enqueue a different output without losing its wake.
pub(super) fn retry_late_reclaim(force: bool) {
    if !NEEDS_DRAIN.load(Ordering::Acquire) {
        return;
    }
    #[cfg(not(target_family = "wasm"))]
    {
        static LAST_RETRY: Mutex<Option<Instant>> = Mutex::new(None);
        let mut last = LAST_RETRY
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !force && last.is_some_and(|time| time.elapsed() < Duration::from_millis(10)) {
            return;
        }
        *last = Some(Instant::now());
    }
    #[cfg(target_family = "wasm")]
    let _ = force;
    if NEEDS_DRAIN.swap(false, Ordering::AcqRel) && !reap_late() {
        #[cfg(not(target_family = "wasm"))]
        if start_late_worker() {
            return;
        }
        NEEDS_DRAIN.store(true, Ordering::Release);
    }
}
fn sustain(control: RenderControl) {
    #[cfg(not(target_family = "wasm"))]
    enqueue_late(control, start_late_worker);
    #[cfg(target_family = "wasm")]
    enqueue_late(control, reap_late);
}
fn enqueue_late(control: RenderControl, service: impl FnOnce() -> bool) {
    LATE.lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .push(control);
    if !service() {
        NEEDS_DRAIN.store(true, Ordering::Release);
    }
}

/// Owned by the World, independently of replaceable mixer resources.
#[derive(Default, nara_ecs::Resource)]
pub(crate) struct OutputGenerations(Vec<crate::stream::PcmPump>);
impl OutputGenerations {
    pub(crate) fn track(&mut self, current: &crate::stream::PcmPump) {
        self.0
            .retain(|p| p.same_output(current) || p.workers_pending());
        if !self.0.iter().any(|p| p.same_output(current)) {
            self.0.push(current.clone());
        }
    }
}
#[derive(Default)]
pub(crate) struct AudioClose {
    output: Option<RenderControl>,
    pool: Option<SharedPool>,
    generations: OutputGenerations,
}
impl Drop for AudioClose {
    fn drop(&mut self) {
        retry_late_reclaim(true);
        if let Some(control) = self.output.take()
            && !returned(&control)
        {
            sustain(control);
        }
    }
}
impl RuntimeCloseParticipant for AudioClose {
    fn begin_close(
        &mut self,
        ctx: &mut RuntimeCloseContext<'_>,
    ) -> Result<RuntimeCloseProgress, RuntimeCloseParticipantError> {
        retry_late_reclaim(true);
        self.generations = ctx
            .with_world_mut(|world| world.remove_resource::<OutputGenerations>())
            .unwrap_or_default();
        let mixer = ctx.with_world_mut(|world| world.remove_resource::<AudioMixer>());
        if let Some(current) = &mixer {
            self.generations.track(&current.pump);
        }
        for pump in &self.generations.0 {
            pump.begin_close();
        }
        ctx.with_world_mut(|world| {
            use nara_ecs::bevy_ecs::query::Allow;
            world.remove_resource::<crate::MusicDirector>();
            let mut query = world
                .query_filtered::<&mut crate::AudioStreamPlayback, Allow<nara_ecs::Disabled>>();
            for mut playback in query.iter_mut(world) {
                playback.cancel_open();
            }
        });
        if let Some(mut mixer) = mixer {
            self.output = Some(mixer.render.0.clone());
            self.pool = Some(mixer.pool.clone());
            mixer.render.1 = false;
            drop(mixer);
        }
        self.poll_close(ctx)
    }
    fn poll_close(
        &mut self,
        _: &mut RuntimeCloseContext<'_>,
    ) -> Result<RuntimeCloseProgress, RuntimeCloseParticipantError> {
        use RuntimeCloseProgress::*;
        retry_late_reclaim(false);
        if self
            .output
            .as_ref()
            .is_some_and(|control| !returned(control))
        {
            return Ok(Pending);
        }
        // Dropping the final control endpoint releases queued and active sounds,
        // signalling native decoder workers before polling their weak leases.
        self.output = None;
        self.generations
            .0
            .retain(crate::stream::PcmPump::workers_pending);
        if !self.generations.0.is_empty() {
            return Ok(Pending);
        }
        if let Some(pool) = &self.pool {
            match pool.try_lock() {
                Ok(p) if p.decoders_pending() => return Ok(Pending),
                Err(TryLockError::WouldBlock) => return Ok(Pending),
                Err(TryLockError::Poisoned(_)) => {
                    return Ok(CompleteWithError {
                        code: "audio-pool-poisoned",
                    });
                }
                _ => {}
            }
        }
        self.pool = None;
        Ok(Complete)
    }
}

#[cfg(all(test, not(target_family = "wasm")))]
mod tests {
    use super::*;
    use crate::{AudioPlugin, backend::OutputBackend};
    use nara_app::{App, RuntimeCandidateRetirementState, RuntimeClosePolicy, RuntimeInstance};
    use std::sync::Arc;
    fn detach(mixer: &mut AudioMixer) -> OutputBackend {
        std::mem::replace(
            &mut mixer.backend,
            OutputBackend::mock(kira::track::MainTrackBuilder::new(), 0),
        )
    }
    #[test]
    fn runtime_close_waits_for_renderer_and_accepts_late_receipt() {
        for delayed in [false, true] {
            let mut app = App::new();
            app.add_plugin(AudioPlugin::mock()).unwrap();
            let mut mixer = app.world_mut().unwrap().resource_mut::<AudioMixer>();
            let backend = delayed.then(|| detach(&mut mixer));
            let owner = Arc::downgrade(&mixer.render.0);
            let runtime = RuntimeInstance::start_with_close_policy(
                app,
                RuntimeClosePolicy::new(Duration::ZERO),
            )
            .unwrap();
            let result = runtime.finish();
            if delayed {
                let mut close = result.unwrap_err();
                assert!(owner.upgrade().is_some());
                assert_eq!(
                    close.drive_retirement(),
                    RuntimeCandidateRetirementState::RetirementIncomplete
                );
                drop(backend);
                for _ in 0..2 {
                    assert_eq!(
                        close.drive_retirement(),
                        RuntimeCandidateRetirementState::Retired
                    );
                }
            } else {
                assert!(result.is_ok());
            }
            assert!(owner.upgrade().is_none());
        }
    }
    #[test]
    fn preopen_lease_blocks_close_and_seals_output() {
        let mut app = App::new();
        app.add_plugin(AudioPlugin::mock()).unwrap();
        let pump = app.world().resource::<AudioMixer>().pump.clone();
        let lease = pump.task_lease().unwrap();
        let runtime =
            RuntimeInstance::start_with_close_policy(app, RuntimeClosePolicy::new(Duration::ZERO))
                .unwrap();
        let mut close = runtime.finish().unwrap_err();
        assert!(pump.task_lease().is_err());
        assert_eq!(
            close.drive_retirement(),
            RuntimeCandidateRetirementState::RetirementIncomplete
        );
        drop(lease);
        assert_eq!(
            close.drive_retirement(),
            RuntimeCandidateRetirementState::Retired
        );
    }
    #[test]
    fn close_waits_for_decoder_lease_after_renderer_exit() {
        let mut app = App::new();
        app.add_plugin(AudioPlugin::mock()).unwrap();
        let mut mixer = app.world_mut().unwrap().resource_mut::<AudioMixer>();
        let clip = crate::AudioClip::from_mono_f32(48000, &[0.1; 128]).unwrap();
        let voice = mixer
            .sound_bus(&crate::AudioBusId::BGM)
            .unwrap()
            .play_ecs_stream(clip.0, crate::AudioClockMode::Gameplay, 0, 1., None)
            .unwrap();
        let decoder = Arc::new(());
        voice.track_decoder(Arc::downgrade(&decoder));
        let runtime =
            RuntimeInstance::start_with_close_policy(app, RuntimeClosePolicy::new(Duration::ZERO))
                .unwrap();
        let mut close = runtime.finish().unwrap_err();
        assert_eq!(
            close.drive_retirement(),
            RuntimeCandidateRetirementState::RetirementIncomplete
        );
        drop(decoder);
        assert_eq!(
            close.drive_retirement(),
            RuntimeCandidateRetirementState::Retired
        );
    }
    #[test]
    fn late_reclaim_after_spawn_failure_runs_on_maintenance_and_shutdown() {
        for shutdown in [false, true] {
            let mut maintenance = AudioMixer::mock().unwrap();
            let mut original = AudioMixer::mock().unwrap();
            let backend = detach(&mut original);
            let owner = Arc::downgrade(&original.render.0);
            let control = original.render.0.clone();
            original.render.1 = false;
            drop(original);
            // Retain the control endpoint exactly as a timed-out close would.
            enqueue_late(control, || false);
            drop(backend);
            assert!(owner.upgrade().is_some());
            if shutdown {
                drop(maintenance);
            } else {
                let deadline = Instant::now() + Duration::from_secs(2);
                while owner.upgrade().is_some() {
                    assert!(Instant::now() < deadline);
                    maintenance.sync_dsp().unwrap();
                    std::thread::yield_now();
                }
            }
            assert!(owner.upgrade().is_none());
        }
    }
    #[test]
    fn standalone_timeout_retains_receiver_until_late_exit() {
        let mut mixer = AudioMixer::mock().unwrap();
        let backend = detach(&mut mixer);
        let owner = Arc::downgrade(&mixer.render.0);
        let before = Instant::now();
        drop(mixer);
        assert!(before.elapsed() < Duration::from_secs(2));
        assert!(owner.upgrade().is_some());
        drop(backend);
        let deadline = Instant::now() + Duration::from_secs(2);
        while owner.upgrade().is_some() {
            assert!(Instant::now() < deadline);
            std::thread::yield_now();
        }
    }
    #[cfg(feature = "device")]
    #[test]
    fn rebuild_and_failed_open_do_not_wait_forever_for_detached_backends() {
        let mut mixer = AudioMixer::mock().unwrap();
        let old = detach(&mut mixer);
        let epoch = mixer.audio_epoch();
        let mut failed = None;
        let start = Instant::now();
        let new = mixer
            .rebuild_with(|main, capacity| {
                failed = Some(OutputBackend::mock(main, capacity));
                Err("init failed".into())
            })
            .unwrap();
        assert!(start.elapsed() < Duration::from_secs(2));
        assert_ne!(new.audio_epoch(), epoch);
        assert_eq!(new.device_error(), Some("init failed"));
        drop((old, failed));
    }
}
