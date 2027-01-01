use super::*;
use crate::desktop::storage::SaveWarnings;
use nara::{
    app::{App, RuntimeInstance},
    save::{
        LoadedSaveSlot, MemorySaveBackend, MemorySaveFault, SaveCommitRequest, SaveFuture,
        SaveOperationId,
    },
};
use std::{
    sync::{
        Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    task::{Poll, Waker},
    time::Instant,
};

// Blocking a save worker here can also block the remote write that releases it.
#[derive(Default)]
struct CommitGate {
    released: bool,
    waiter: Option<Waker>,
}

struct Controlled {
    inner: MemorySaveBackend,
    attempts: AtomicUsize,
    gate: Arc<Mutex<CommitGate>>,
}

impl SaveBackend for Controlled {
    fn capabilities(&self) -> nara::save::SaveCapabilities {
        self.inner.capabilities()
    }
    fn load_slot<'a>(
        &'a self,
        key: &'a SaveSlotKey,
    ) -> SaveFuture<'a, Result<Option<LoadedSaveSlot>, SaveError>> {
        self.inner.load_slot(key)
    }
    fn inspect_operation<'a>(
        &'a self,
        key: &'a SaveSlotKey,
        id: SaveOperationId,
    ) -> SaveFuture<'a, Result<Option<SaveCommitReceipt>, SaveError>> {
        self.inner.inspect_operation(key, id)
    }
    fn commit(
        &self,
        request: SaveCommitRequest,
    ) -> SaveFuture<'_, Result<SaveCommitReceipt, SaveError>> {
        Box::pin(async move {
            match self.attempts.fetch_add(1, Ordering::Relaxed) {
                0 => {
                    std::future::poll_fn(|cx| {
                        let mut gate = self.gate.lock().unwrap();
                        if gate.released {
                            Poll::Ready(())
                        } else {
                            gate.waiter = Some(cx.waker().clone());
                            Poll::Pending
                        }
                    })
                    .await
                }
                1 => self
                    .inner
                    .fail_next_commit(MemorySaveFault::QuotaExceeded)?,
                _ => {}
            }
            self.inner.commit(request).await
        })
    }
}

type Slot = ManagedSaveSlot<SettingsSnapshot, Controlled>;

fn setup() -> (App, SaveStore<MemorySaveBackend>, impl FnOnce()) {
    let inner = MemorySaveBackend::default();
    let remote = SaveStore::with_backend(inner.clone());
    remote
        .save(SAVE_SLOT, &SettingsSnapshot::from(&Settings::default()))
        .unwrap();
    let gate = Arc::new(Mutex::new(CommitGate::default()));
    let backend = Controlled {
        inner,
        attempts: AtomicUsize::new(0),
        gate: Arc::clone(&gate),
    };
    let slot = Slot::with_store_blocking(save_config().unwrap(), SaveStore::with_backend(backend));
    let mut app = App::new();
    app.register_save_slot_close(|slot: &mut Slot| Some(slot))
        .unwrap();
    let world = app.world_mut().unwrap();
    install(world, None).unwrap();
    world.insert_resource(slot);
    settle_slot::<Controlled>(world);
    let release = move || {
        let waiter = {
            let mut gate = gate.lock().unwrap();
            gate.released = true;
            gate.waiter.take()
        };
        if let Some(waiter) = waiter {
            waiter.wake();
        }
    };
    (app, remote, release)
}

fn drive(world: &mut World, warnings: &mut SaveWarnings) {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        world.resource_mut::<Slot>().poll(Duration::ZERO);
        if settle_slot::<Controlled>(world) {
            apply(world).unwrap();
        }
        warnings.observe(&mut world.resource_mut::<Slot>());
        if !world.resource::<Slot>().has_pending_write() {
            break;
        }
        assert!(Instant::now() < deadline);
        std::thread::yield_now();
    }
}

#[test]
fn reverting_in_flight_survives_quota_retry_and_runtime_close() {
    let (mut app, remote, release) = setup();
    let world = app.world_mut().unwrap();
    let mut warnings = SaveWarnings::default();
    world.resource_mut::<Settings>().quality = RenderQualityTier::Low;
    submit_to::<Controlled>(world, false);
    world.resource_mut::<Settings>().quality = RenderQualityTier::High;
    submit_to::<Controlled>(world, false);
    release();
    drive(world, &mut warnings);
    assert!(warnings.can_retry());
    assert_eq!(
        world.resource::<SettingsStorage>().saved.quality,
        RenderQualityTier::Low
    );
    assert_eq!(
        world.resource::<Settings>().quality,
        RenderQualityTier::High
    );
    submit_to::<Controlled>(world, true);
    drive(world, &mut warnings);
    assert!(!warnings.can_retry());
    assert_eq!(
        remote
            .load::<SettingsSnapshot>(SAVE_SLOT)
            .unwrap()
            .into_settings()
            .quality,
        RenderQualityTier::High
    );
    RuntimeInstance::start(app).unwrap().finish().unwrap();
}

#[test]
fn concurrent_confirm_changes_on_both_sides_of_a_quota_failure_stay_remote() {
    let (mut app, remote, release) = setup();
    let world = app.world_mut().unwrap();
    let mut warnings = SaveWarnings::default();
    world.resource_mut::<Settings>().quality = RenderQualityTier::Low;
    submit_to::<Controlled>(world, false);
    let east = Settings {
        confirm_convention: ConfirmConvention::EastConfirm,
        ..Default::default()
    };
    remote
        .save(SAVE_SLOT, &SettingsSnapshot::from(&east))
        .unwrap();
    release();
    drive(world, &mut warnings);
    assert!(warnings.can_retry());
    assert_eq!(
        world.resource::<Settings>().confirm_convention,
        ConfirmConvention::EastConfirm
    );
    assert_eq!(
        world.resource::<SettingsStorage>().dirty.confirm_convention,
        0
    );
    remote
        .save(SAVE_SLOT, &SettingsSnapshot::from(&Settings::default()))
        .unwrap();
    submit_to::<Controlled>(world, true);
    drive(world, &mut warnings);
    assert!(!warnings.can_retry());
    let persisted = remote
        .load::<SettingsSnapshot>(SAVE_SLOT)
        .unwrap()
        .into_settings();
    assert_eq!(persisted.quality, RenderQualityTier::Low);
    assert_eq!(
        persisted.confirm_convention,
        ConfirmConvention::SouthConfirm
    );
    assert_eq!(*world.resource::<Settings>(), persisted);
}
