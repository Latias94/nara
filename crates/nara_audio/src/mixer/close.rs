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
        // Kira already signals its desktop stream manager asynchronously.
        // Keep ownership here until its detached renderer returns.
        sustain(self.0.clone());
    }
}

// Reserve a return slot before opening each output. Only its owner publishes,
// and only a successful claim can access a published slot. No mutex is held
// during resource destruction, which may re-enter audio maintenance.
const MAX_OUTPUTS: usize = 64;
struct Slot {
    occupied: AtomicBool,
    published: AtomicBool,
    control: Mutex<Option<RenderControl>>,
}
static LATE: [Slot; MAX_OUTPUTS] = [const {
    Slot {
        occupied: AtomicBool::new(false),
        published: AtomicBool::new(false),
        control: Mutex::new(None),
    }
}; MAX_OUTPUTS];
static NEEDS_DRAIN: AtomicBool = AtomicBool::new(false);
pub(super) struct OutputPermit(&'static Slot);
impl OutputPermit {
    pub(super) fn reserve() -> Result<Self, super::AudioError> {
        retry_late_reclaim(true);
        #[cfg(not(target_family = "wasm"))]
        WORKER.ensure(spawn_reclaimer)?;
        Self::claim(&LATE)
    }
    fn claim(slots: &'static [Slot]) -> Result<Self, super::AudioError> {
        slots
            .iter()
            .find(|slot| {
                slot.occupied
                    .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                    .is_ok()
            })
            .map(Self)
            .ok_or(super::AudioError::OutputCapacity)
    }
}
impl Drop for OutputPermit {
    fn drop(&mut self) {
        self.0.occupied.store(false, Ordering::Release);
    }
}
fn reap_late() -> bool {
    let mut empty = true;
    for slot in &LATE {
        if !slot.published.swap(false, Ordering::AcqRel) {
            continue;
        }
        let mut cell = slot.control.try_lock().expect("exclusive retirement claim");
        if cell.as_ref().is_some_and(returned) {
            let retired = cell.take();
            drop(cell);
            drop(retired);
        } else {
            drop(cell);
            slot.published.store(true, Ordering::Release);
            empty = false;
        }
    }
    empty
}
#[cfg(not(target_family = "wasm"))]
static WORKER: Reclaimer = Reclaimer::new();
#[cfg(not(target_family = "wasm"))]
struct Reclaimer {
    thread: std::sync::OnceLock<std::thread::Thread>,
    startup: Mutex<()>,
}
#[cfg(not(target_family = "wasm"))]
impl Reclaimer {
    const fn new() -> Self {
        Self {
            thread: std::sync::OnceLock::new(),
            startup: Mutex::new(()),
        }
    }
    // Reserve only after the last output has a guaranteed asynchronous return
    // path. Never spawn, wait or retry from an unmanaged destructor.
    fn ensure(
        &self,
        mut spawn: impl FnMut() -> std::io::Result<std::thread::Thread>,
    ) -> Result<(), super::AudioError> {
        if self.thread.get().is_some() {
            return Ok(());
        }
        let _startup = self
            .startup
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if self.thread.get().is_none() {
            for delay in [0, 1, 4] {
                if delay > 0 {
                    std::thread::sleep(Duration::from_millis(delay));
                }
                if let Ok(worker) = spawn() {
                    self.thread.set(worker).expect("serialized startup");
                    return Ok(());
                }
            }
            return Err(super::AudioError::ReclaimerUnavailable);
        }
        Ok(())
    }
}
#[cfg(not(target_family = "wasm"))]
fn spawn_reclaimer() -> std::io::Result<std::thread::Thread> {
    std::thread::Builder::new()
        .name("nara-audio-output-reaper".into())
        .spawn(|| {
            loop {
                std::thread::park();
                while !reap_late() {
                    std::thread::park_timeout(Duration::from_millis(10));
                }
            }
        })
        .map(|h| h.thread().clone())
}
#[cfg(not(target_family = "wasm"))]
fn start_late_worker() -> bool {
    if let Some(worker) = WORKER.thread.get() {
        worker.unpark();
        true
    } else {
        false
    }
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
        let Ok(mut last) = LAST_RETRY.try_lock() else {
            return;
        };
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
    let slot = control.permit.0;
    *slot.control.try_lock().expect("reserved output slot") = Some(control);
    slot.published.store(true, Ordering::Release);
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
            world.remove_resource::<crate::MusicDirector>();
            let mut query =
                nara_ecs::query_including_disabled::<&mut crate::AudioStreamPlayback, ()>(world);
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
    #[test]
    fn reclaimer_retries_transient_failures_and_only_caches_success() {
        let worker = Reclaimer::new();
        assert!(
            worker
                .ensure(|| Err(std::io::ErrorKind::WouldBlock.into()))
                .is_err()
        );
        assert!(worker.thread.get().is_none());
        let mut attempts = 0;
        let mut handle = None;
        worker
            .ensure(|| {
                attempts += 1;
                if attempts == 1 {
                    return Err(std::io::ErrorKind::WouldBlock.into());
                }
                let spawned = std::thread::Builder::new().spawn(std::thread::park)?;
                let thread = spawned.thread().clone();
                handle = Some(spawned);
                Ok(thread)
            })
            .unwrap();
        assert_eq!(attempts, 2);
        worker.ensure(|| unreachable!()).unwrap();
        worker.thread.get().unwrap().unpark();
        handle.unwrap().join().unwrap();
    }
    #[test]
    fn standalone_music_prefetch_does_not_hold_runtime_open() {
        let path = std::env::temp_dir().join(format!("music-close-{}.ogg", std::process::id()));
        std::fs::write(&path, crate::stream::test_ogg::fixture()).unwrap();
        let mut app = App::new();
        app.add_plugin(AudioPlugin::mock()).unwrap();
        let mixer = app.world().resource::<AudioMixer>();
        let pump = mixer.pump.clone();
        let stream = crate::AudioStream::from_file(&path).unwrap();
        let n = stream.frame_count();
        let mut standalone = crate::MusicPrefetch::from_stream(stream);
        standalone.prime(mixer, 0..n).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while standalone.state() == crate::MusicPrefetchState::Priming {
            assert!(Instant::now() < deadline);
            standalone.fill().unwrap();
            std::thread::yield_now();
        }
        assert!(pump.workers_pending());
        assert!(RuntimeInstance::start(app).unwrap().finish().is_ok());
        assert!(!pump.workers_pending());
        assert!(standalone.fill().is_err());
        std::fs::remove_file(path).unwrap();
    }
    #[test]
    fn reserve_before_open_bounds_late_generations() {
        static SLOTS: [Slot; 2] = [const {
            Slot {
                occupied: AtomicBool::new(false),
                published: AtomicBool::new(false),
                control: Mutex::new(None),
            }
        }; 2];
        let a = OutputPermit::claim(&SLOTS).unwrap();
        let b = OutputPermit::claim(&SLOTS).unwrap();
        assert!(matches!(
            OutputPermit::claim(&SLOTS),
            Err(crate::AudioError::OutputCapacity)
        ));
        drop(a);
        let c = OutputPermit::claim(&SLOTS).unwrap();
        assert!(!std::ptr::eq(b.0, c.0));
    }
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
