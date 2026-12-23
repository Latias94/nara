use std::{
    collections::BTreeMap,
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Receiver, Sender},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use anyhow::{Context as _, Result};
use nara_asset::watch::{AssetWatcher, RELOAD_RETRY_DELAYS, is_transient_reload_error};
use nara_core::{AssetId, DocumentId, vfs::DirAssetSource};
use nara_editor_core::{DocumentStamp, EditorDocument, EditorProject, EditorSession, ProjectError};
use nara_scene::authoring::SceneDocument;

use nara_editor_viewport_wgpu::PreviewAssets;

pub(super) const PREVIEW: u8 = 1;
pub(super) const EXTERNAL: u8 = 2;
pub(super) const DISCOVER: u8 = 4;
// AssetWatcher batches for at most 100 ms. Fret supplies the native edge,
// while AssetWatcher owns path filtering, ignore files, and remounts.
const WATCH_BATCH: Duration = Duration::from_millis(110);
enum WatchCommand {
    Files,
    Retry(Instant),
    Autosave(Option<Instant>),
    Stop,
}

#[derive(Clone, PartialEq, Eq)]
pub struct ReloadGuard {
    pub active: DocumentId,
    pub index: u64,
    pub tabs: Vec<ReloadTab>,
}

#[derive(Clone, PartialEq, Eq)]
pub struct ReloadTab {
    pub stamp: DocumentStamp,
    pub asset: Option<AssetId>,
    pub dirty: bool,
    pub path: Option<PathBuf>,
}

pub struct ReloadRequest {
    pub guard: ReloadGuard,
    pub project: EditorProject,
    pub sessions: BTreeMap<DocumentId, EditorSession>,
    pub assets: Arc<PreviewAssets>,
    pub flags: u8,
    pub sources: BTreeMap<AssetId, DocumentId>,
}

pub struct PreparedReload {
    pub guard: ReloadGuard,
    pub project: EditorProject,
    pub disks: BTreeMap<DocumentId, EditorDocument>,
    pub prefabs: BTreeMap<AssetId, SceneDocument>,
    pub assets: PreviewAssets,
}

pub enum HotReloadMessage {
    ChangesDetected(u8),
    Prepared(u8, Result<Box<PreparedReload>, String>),
    WorkerExited,
    Warning(String),
}

type WakeSlot = Arc<Mutex<Option<Arc<dyn Fn() + Send + Sync>>>>;

fn fire_wake(slot: &WakeSlot) {
    let cb = slot.lock().unwrap_or_else(|e| e.into_inner()).clone();
    if let Some(wake) = cb {
        wake();
    }
}

pub struct HotReload {
    retirements: super::jobs::RetirementTracker,
    assets: Arc<PreviewAssets>,
    stop: Arc<AtomicBool>,
    wake: WakeSlot,
    pub messages: Receiver<HotReloadMessage>,
    prepare_tx: Option<Sender<ReloadRequest>>,
    last_error: Option<String>,
    watcher_thread: Option<JoinHandle<()>>,
    commands: Sender<WatchCommand>,
    loader_thread: Option<JoinHandle<()>>,
    in_flight: Option<u8>,
}

impl HotReload {
    pub(super) fn start(
        retirements: super::jobs::RetirementTracker,
        project_root: PathBuf,
        asset_directory: PathBuf,
        wake: Option<Arc<dyn Fn() + Send + Sync>>,
    ) -> std::io::Result<Self> {
        let stop = Arc::new(AtomicBool::new(false));
        let wake_slot: WakeSlot = Arc::new(Mutex::new(wake));
        let (msg_tx, msg_rx) = mpsc::channel();
        let (prepare_tx, prepare_rx) = mpsc::channel::<ReloadRequest>();

        let (commands, events) = mpsc::channel();
        let notify = commands.clone();
        let w_tx = msg_tx.clone();
        let w_wake = Arc::clone(&wake_slot);
        let w_stop = stop.clone();
        let watcher_thread = thread::Builder::new()
            .name("nara-editor-watch".into())
            .spawn(move || {
                let _exit = WorkerExit {
                    tx: w_tx.clone(),
                    wake: w_wake.clone(),
                };
                let native =
                    fret_host::hot_reload::FsAssetProvider::with_wakeup(&project_root, move || {
                        let _ = notify.send(WatchCommand::Files);
                    });
                let mut watchers = native
                    .map_err(anyhow::Error::from)
                    .and_then(|native| {
                        Ok((
                            native,
                            AssetWatcher::under(&project_root, &asset_directory)?,
                        ))
                    })
                    .with_context(|| format!("Could not watch '{}'", asset_directory.display()))
                    .map_err(|error| {
                        let _ = w_tx.send(HotReloadMessage::Warning(format!("{error:#}")));
                        fire_wake(&w_wake);
                    })
                    .ok();
                let mut files: Option<Instant> = None;
                let mut trailing = None;
                let mut retry = None;
                let mut autosave = None;
                while !w_stop.load(Ordering::Acquire) {
                    let now = Instant::now();
                    if autosave.is_some_and(|at| now >= at) {
                        autosave = None;
                        fire_wake(&w_wake);
                    }
                    if retry.is_some_and(|at| now >= at) {
                        retry = None;
                        fire_wake(&w_wake);
                    }
                    if files.is_some_and(|at| now >= at) {
                        // A late edge can still be inside the native quiet window.
                        files = trailing.take().filter(|at| *at > now);
                        if let Some((_, watcher)) = &watchers {
                            let message = match watcher.take_changed() {
                                Ok(true) => Some(HotReloadMessage::ChangesDetected(EXTERNAL)),
                                Ok(false) => None,
                                Err(error) => {
                                    files = Some(Instant::now() + Duration::from_millis(210));
                                    Some(HotReloadMessage::Warning(format!(
                                        "Could not refresh the asset watch: {error:#}"
                                    )))
                                }
                            };
                            if let Some(message) = message {
                                if w_tx.send(message).is_err() {
                                    break;
                                }
                                fire_wake(&w_wake);
                            }
                        }
                    }
                    let deadline = files.into_iter().chain(retry).chain(autosave).min();
                    let command = if let Some(at) = deadline {
                        match events.recv_timeout(at.saturating_duration_since(Instant::now())) {
                            Ok(command) => command,
                            Err(mpsc::RecvTimeoutError::Timeout) => continue,
                            Err(mpsc::RecvTimeoutError::Disconnected) => break,
                        }
                    } else {
                        let Ok(command) = events.recv() else { break };
                        command
                    };
                    match command {
                        WatchCommand::Files => {
                            if let Some((native, _)) = &mut watchers {
                                // Acknowledge the coalesced edge before arming the next batch.
                                let _ = native.poll_changes();
                                let deadline = Instant::now() + WATCH_BATCH;
                                files.get_or_insert(deadline);
                                trailing = Some(deadline);
                            }
                        }
                        WatchCommand::Retry(at) => retry = Some(at),
                        WatchCommand::Autosave(at) => autosave = at,
                        WatchCommand::Stop => break,
                    }
                }
            })?;

        let l_stop = Arc::clone(&stop);
        let l_tx = msg_tx;
        let l_wake = Arc::clone(&wake_slot);
        let loader_thread = thread::Builder::new()
            .name("nara-editor-assets".into())
            .spawn(move || {
                let _exit = WorkerExit {
                    tx: l_tx.clone(),
                    wake: l_wake.clone(),
                };
                while let Ok(request) = prepare_rx.recv() {
                    if l_stop.load(Ordering::Relaxed) {
                        break;
                    }
                    let flags = request.flags;
                    let result = prepare_with_retries(&request, &l_stop);
                    if l_stop.load(Ordering::Relaxed) {
                        break;
                    }
                    let _ = l_tx.send(HotReloadMessage::Prepared(
                        flags,
                        result.map(Box::new).map_err(|error| format!("{error:#}")),
                    ));
                    fire_wake(&l_wake);
                }
            });
        let loader_thread = match loader_thread {
            Ok(handle) => handle,
            Err(error) => {
                stop.store(true, Ordering::Relaxed);
                let _ = commands.send(WatchCommand::Stop);
                retirements.reap(move || {
                    let _ = watcher_thread.join();
                });
                return Err(error);
            }
        };

        Ok(Self {
            retirements,
            assets: Arc::new(PreviewAssets::default()),
            stop,
            wake: wake_slot,
            messages: msg_rx,
            prepare_tx: Some(prepare_tx),
            last_error: None,
            watcher_thread: Some(watcher_thread),
            commands,
            loader_thread: Some(loader_thread),
            in_flight: None,
        })
    }

    pub(super) fn autosave_at(&self, at: Option<Instant>) {
        let _ = self.commands.send(WatchCommand::Autosave(at));
    }

    pub fn retry_at(&self, at: Instant) {
        let _ = self.commands.send(WatchCommand::Retry(at));
    }
    pub fn set_wake(&self, wake: Arc<dyn Fn() + Send + Sync>) {
        let old = self
            .wake
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .replace(wake);
        drop(old);
    }

    pub fn preview_assets(&self) -> &PreviewAssets {
        &self.assets
    }

    pub fn preview_assets_arc(&self) -> Arc<PreviewAssets> {
        Arc::clone(&self.assets)
    }

    pub fn is_in_flight(&self) -> bool {
        self.in_flight.is_some()
    }

    pub fn submit_prepare(&mut self, request: ReloadRequest) -> bool {
        let flags = request.flags;
        if self
            .prepare_tx
            .as_ref()
            .is_some_and(|tx| tx.send(request).is_ok())
        {
            self.in_flight = Some(flags);
            true
        } else {
            false
        }
    }

    pub fn finish_in_flight(&mut self) -> u8 {
        self.in_flight.take().unwrap_or_default()
    }

    pub fn set_assets(&mut self, assets: PreviewAssets) {
        self.assets = Arc::new(assets);
        self.last_error = None;
    }

    pub fn record_error(&mut self, error: String) -> bool {
        if self.last_error.as_ref() == Some(&error) {
            return false;
        }
        self.last_error = Some(error);
        true
    }
}

struct WorkerExit {
    tx: Sender<HotReloadMessage>,
    wake: WakeSlot,
}

impl Drop for WorkerExit {
    fn drop(&mut self) {
        let _ = self.tx.send(HotReloadMessage::WorkerExited);
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| fire_wake(&self.wake)));
    }
}

impl HotReload {
    pub(super) fn retire(mut self) {
        self.stop_workers();
        let handles = [self.watcher_thread.take(), self.loader_thread.take()];
        self.retirements.reap(move || {
            for handle in handles.into_iter().flatten() {
                let _ = handle.join();
            }
        });
    }

    fn stop_workers(&mut self) {
        self.stop.store(true, Ordering::Release);
        let old = self.wake.lock().unwrap_or_else(|e| e.into_inner()).take();
        drop(old);
        let _ = self.commands.send(WatchCommand::Stop);
        drop(self.prepare_tx.take());
        if let Some(loader) = &self.loader_thread {
            loader.thread().unpark();
        }
    }
}

impl Drop for HotReload {
    fn drop(&mut self) {
        self.stop_workers();
        for handle in [self.watcher_thread.take(), self.loader_thread.take()]
            .into_iter()
            .flatten()
        {
            let _ = handle.join();
        }
    }
}

fn prepare_with_retries(request: &ReloadRequest, stop: &AtomicBool) -> Result<PreparedReload> {
    let mut delays = RELOAD_RETRY_DELAYS.into_iter();
    loop {
        anyhow::ensure!(!stop.load(Ordering::Acquire), "Reload cancelled");
        let attempt = prepare_once(request);
        match attempt {
            Ok(prepared) => {
                // Model errors carry a usable last-good preview. Retry sharing violations
                // within the same budget, then publish that preview with its diagnostic.
                if prepared.assets.needs_retry()
                    && !stop.load(Ordering::Relaxed)
                    && let Some(delay) = delays.next()
                {
                    thread::park_timeout(delay);
                    continue;
                }
                return Ok(prepared);
            }
            Err(error) if is_transient_reload_error(error.as_ref()) => {
                let Some(delay) = delays.next() else {
                    return Err(error);
                };
                if stop.load(Ordering::Relaxed) {
                    return Err(error);
                }
                thread::park_timeout(delay);
            }
            Err(error) => return Err(error),
        }
    }
}

fn prepare_once(request: &ReloadRequest) -> Result<PreparedReload> {
    let mut project = request.project.clone();
    let active = &request.sessions[&request.guard.active];
    let mut disks = BTreeMap::new();
    let mut prefabs = BTreeMap::new();
    let preview = if request.flags & (EXTERNAL | DISCOVER) != 0 {
        if request.flags & DISCOVER != 0 {
            project.refresh_assets().map_err(project_reload_error)?;
        } else {
            project.rescan_assets().map_err(project_reload_error)?;
        }
        let schemas = active.registry().catalog().components();
        for tab in &request.guard.tabs {
            if let Some(asset) = tab.asset {
                let disk = project
                    .reload_document(asset, schemas)
                    .map_err(project_reload_error)
                    .with_context(|| format!("Could not reload document asset {asset}"))?;
                disks.insert(tab.stamp.id, disk);
            }
        }
        let working = |id| {
            let session = &request.sessions[&id];
            disks
                .get(&id)
                .filter(|_| !session.is_dirty())
                .map_or(session.document().scene(), EditorDocument::scene)
        };
        let open = request
            .sources
            .iter()
            .map(|(&asset, &id)| (asset, working(id)))
            .collect();
        prefabs = project
            .reload_workspace_prefabs(
                request.sessions.keys().copied().map(working),
                schemas,
                &open,
            )
            .map_err(project_reload_error)?;
        let document = EditorDocument::new(working(request.guard.active).clone())?;
        let mut session = EditorSession::new(document, active.registry().clone());
        session.set_prefabs(prefabs.clone())?;
        Some(session)
    } else {
        None
    };
    let source = DirAssetSource::new(project.directory())?;
    let root = nara_asset::AssetSourcePath::new(project.manifest().paths.assets.as_str())?;
    let assets = PreviewAssets::load_scoped(
        preview.as_ref().unwrap_or(active).preview_scene(),
        &source,
        project.asset_database(),
        nara_asset::AssetPathScope::under(root),
        &request.assets,
    )?;
    Ok(PreparedReload {
        guard: request.guard.clone(),
        project,
        disks,
        prefabs,
        assets,
    })
}

fn project_reload_error(error: ProjectError) -> anyhow::Error {
    match error {
        ProjectError::Assets(error) => error.into(),
        ProjectError::Io(error) => error.into(),
        error => error.into(),
    }
}
#[cfg(test)]
#[test]
fn worker_exit_clears_in_flight_and_restarts_with_original_intent() {
    let (_copy, mut ws) = super::fixture();
    let hr = ws.hot_reload.as_mut().unwrap();
    let generation = hr.stop.clone();
    hr.in_flight = Some(EXTERNAL | DISCOVER);
    drop(hr.prepare_tx.take());
    hr.loader_thread.take().unwrap().join().unwrap();
    assert!(ws.poll_hot_reload(true));
    assert!(!ws.hot_reload.as_ref().unwrap().is_in_flight());
    assert_eq!(
        ws.pending_reload_flags & (EXTERNAL | DISCOVER),
        EXTERNAL | DISCOVER
    );
    assert!(generation.load(Ordering::Acquire));
    assert!(!ws.hot_reload.as_ref().unwrap().stop.load(Ordering::Acquire));
}

#[cfg(test)]
#[test]
fn worker_exit_preserves_later_messages_and_ui_refresh_requests() {
    let (_copy, mut ws) = super::fixture();
    let (sender, receiver) = mpsc::channel();
    ws.hot_reload.as_mut().unwrap().messages = receiver;
    sender.send(HotReloadMessage::WorkerExited).unwrap();
    sender
        .send(HotReloadMessage::ChangesDetected(DISCOVER))
        .unwrap();

    assert!(ws.poll_hot_reload(true));
    assert_eq!(ws.pending_reload_flags & DISCOVER, DISCOVER);

    ws.pending_reload_flags = 0;
    ws.refresh_assets();
    let (sender, receiver) = mpsc::channel();
    ws.hot_reload.as_mut().unwrap().messages = receiver;
    sender.send(HotReloadMessage::WorkerExited).unwrap();
    assert!(ws.poll_hot_reload(true));
    assert!(ws.poll_hot_reload(false) || ws.hot_reload.as_ref().unwrap().is_in_flight());
    assert_eq!(
        ws.hot_reload.as_ref().unwrap().in_flight.unwrap() & DISCOVER,
        DISCOVER
    );
}

#[cfg(test)]
#[test]
fn background_prefab_adopts_disk_and_reprojects_consumers_or_flags_local_conflict() {
    use nara_core::{EntityUuid, vfs::VfsPath};
    use nara_editor_core::{EditorCommand, EditorSession};
    use nara_reflect::ComponentTypeId;
    use nara_scene::spatial::Transform;

    let (_copy, mut ws) = super::fixture();
    let consumer = ws.active_tab().id;
    let instance = ws
        .session()
        .document()
        .scene()
        .entities
        .iter()
        .find(|row| row.prefab.is_some())
        .unwrap()
        .id;
    assert!(ws.open_asset(&VfsPath::new("power-cell.prefab.ron").unwrap()));
    let prefab = ws.active_tab().id;
    let root = ws.session().document().scene().entities[0].id;
    let path = ws.session().document().path().unwrap().to_owned();
    let prefab_stamp = ws.session().stamp();
    let rotation = |session: &EditorSession, id: EntityUuid| {
        session
            .preview_scene()
            .entities
            .iter()
            .find(|row| row.id == id)
            .unwrap()
            .typed::<Transform>()
            .unwrap()
            .unwrap()
            .z_angle()
    };
    let change_disk = |value| {
        let mut disk = SceneDocument::read(&path).unwrap();
        let row = &mut disk.entities[0];
        let mut transform = row.typed::<Transform>().unwrap().unwrap();
        transform.rotation = nara_core::Quat::from_rotation_z(value);
        row.set(&transform).unwrap();
        disk.write(&path).unwrap();
    };
    let reload = |ws: &mut super::Workspace, flags| {
        let request = ws
            .reload_request(flags, ws.hot_reload.as_ref().unwrap().preview_assets_arc())
            .unwrap();
        let prepared = prepare_once(&request).unwrap();
        assert!(ws.apply_prepared_reload(flags, Ok(prepared), false));
    };

    assert!(ws.switch_tab(consumer));
    let consumer_stamp = ws.session().stamp();
    change_disk(1.5);
    reload(&mut ws, EXTERNAL);
    assert_eq!(rotation(ws.session(), instance), 1.5);
    assert_ne!(ws.session().stamp(), consumer_stamp);
    assert!(ws.switch_tab(prefab));
    assert_eq!(rotation(ws.session(), root), 1.5);
    assert_ne!(ws.session().stamp(), prefab_stamp);
    assert!(!ws.session().is_dirty());
    assert_eq!(ws.session().external_reload_conflict(), None);

    assert!(ws.apply(EditorCommand::SetField {
        entities: vec![root],
        component: ComponentTypeId::new("nara.Transform"),
        path: "rotation".parse().unwrap(),
        value: super::rotation_value(2.0),
    }));
    assert!(ws.switch_tab(consumer));
    change_disk(3.0);
    reload(&mut ws, DISCOVER);
    assert_eq!(rotation(ws.session(), instance), 2.0);
    assert!(ws.switch_tab(prefab));
    assert_eq!(rotation(ws.session(), root), 2.0);
    assert!(ws.session().is_dirty());
    assert_eq!(
        ws.session().external_reload_conflict(),
        Some(path.as_path())
    );
    assert!(ws.undo());
    assert_eq!(rotation(ws.session(), root), 1.5);
    assert!(!ws.session().is_dirty());
}

#[cfg(test)]
#[test]
fn idle_watch_sleeps_until_native_change_or_explicit_deadline() {
    let root = tempfile::tempdir().unwrap();
    let assets = root.path().join("assets");
    std::fs::create_dir(&assets).unwrap();
    let (tx, rx) = mpsc::channel();
    let watch = HotReload::start(
        Default::default(),
        root.path().into(),
        assets.clone(),
        Some(Arc::new(move || {
            let _ = tx.send(());
        })),
    )
    .unwrap();
    // An immediate deadline is also a startup barrier for both native watchers.
    watch.retry_at(Instant::now());
    rx.recv_timeout(Duration::from_secs(3)).unwrap();
    watch.autosave_at(Some(Instant::now()));
    rx.recv_timeout(Duration::from_secs(3)).unwrap();
    watch.autosave_at(Some(Instant::now() + Duration::from_millis(100)));
    watch.autosave_at(None);
    assert!(matches!(
        rx.recv_timeout(Duration::from_millis(250)),
        Err(mpsc::RecvTimeoutError::Timeout)
    ));
    for value in ["one", "two"] {
        std::fs::write(assets.join("test.txt"), value).unwrap();
        rx.recv_timeout(Duration::from_secs(3)).unwrap();
        assert!(matches!(
            watch.messages.try_recv(),
            Ok(HotReloadMessage::ChangesDetected(EXTERNAL))
        ));
    }
}
#[cfg(test)]
#[test]
fn failed_watch_stays_asleep_and_shutdown_interrupts_wait() {
    let root = tempfile::tempdir().unwrap();
    let (tx, rx) = mpsc::channel();
    let watch = HotReload::start(
        Default::default(),
        root.path().join("absent"),
        root.path().join("assets"),
        Some(Arc::new(move || {
            let _ = tx.send(());
        })),
    )
    .unwrap();
    rx.recv_timeout(Duration::from_secs(3)).unwrap();
    assert!(matches!(
        watch.messages.try_recv(),
        Ok(HotReloadMessage::Warning(_))
    ));
    assert!(matches!(
        rx.recv_timeout(Duration::from_millis(250)),
        Err(mpsc::RecvTimeoutError::Timeout)
    ));
    drop(watch);
}
#[cfg(test)]
#[test]
fn worker_exit_contains_panicking_callback_during_unwind() {
    let (tx, rx) = mpsc::channel();
    let result = std::panic::catch_unwind(move || {
        let _exit = WorkerExit {
            tx,
            wake: Arc::new(Mutex::new(Some(Arc::new(|| panic!("wake failure"))))),
        };
        panic!("original failure");
    });
    assert_eq!(
        result.unwrap_err().downcast_ref::<&str>(),
        Some(&"original failure")
    );
    assert!(matches!(rx.try_recv(), Ok(HotReloadMessage::WorkerExited)));
}

#[cfg(test)]
#[test]
fn restart_does_not_wait_for_blocked_loader() {
    let (_root, mut ws) = super::fixture();
    let old = ws.hot_reload.as_mut().unwrap();
    let loader = old.loader_thread.take().unwrap();
    let (release, gate) = mpsc::channel();
    let (done, finished) = mpsc::channel();
    old.loader_thread = Some(thread::spawn(move || {
        let released = gate.recv_timeout(Duration::from_secs(5)).is_ok();
        loader.join().unwrap();
        done.send(released).unwrap();
    }));
    ws.restart_loader();
    assert!(ws.hot_reload.is_some());
    release.send(()).unwrap();
    assert!(finished.recv_timeout(Duration::from_secs(5)).unwrap());
}
