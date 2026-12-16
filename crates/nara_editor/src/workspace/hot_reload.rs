use std::{
    collections::BTreeMap,
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Receiver, Sender},
    },
    thread::{self, JoinHandle},
    time::Duration,
};

use anyhow::{Context as _, Result};
use nara_asset::watch::{AssetWatcher, RELOAD_RETRY_DELAYS, is_transient_reload_error};
use nara_core::{AssetId, DocumentId, vfs::DirAssetSource};
use nara_editor_core::{DocumentStamp, EditorDocument, EditorProject, EditorSession, ProjectError};
use nara_scene::authoring::SceneDocument;

use crate::viewport::PreviewAssets;

pub(super) const PREVIEW: u8 = 1;
pub(super) const EXTERNAL: u8 = 2;
pub(super) const DISCOVER: u8 = 4;
const WATCH_INTERVAL: Duration = Duration::from_millis(25);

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
    assets: Arc<PreviewAssets>,
    stop: Arc<AtomicBool>,
    wake: WakeSlot,
    pub messages: Receiver<HotReloadMessage>,
    prepare_tx: Option<Sender<ReloadRequest>>,
    last_error: Option<String>,
    watcher_thread: Option<JoinHandle<()>>,
    loader_thread: Option<JoinHandle<()>>,
    in_flight: Option<u8>,
}

impl HotReload {
    pub fn start(
        project_root: PathBuf,
        asset_directory: PathBuf,
        wake: Option<Arc<dyn Fn() + Send + Sync>>,
    ) -> std::io::Result<Self> {
        let stop = Arc::new(AtomicBool::new(false));
        let wake_slot: WakeSlot = Arc::new(Mutex::new(wake));
        let (msg_tx, msg_rx) = mpsc::channel();
        let (prepare_tx, prepare_rx) = mpsc::channel::<ReloadRequest>();

        let w_stop = Arc::clone(&stop);
        let w_tx = msg_tx.clone();
        let w_wake = Arc::clone(&wake_slot);
        let watcher_thread = thread::Builder::new()
            .name("nara-editor-watch".into())
            .spawn(move || {
                let _exit = WorkerExit {
                    tx: w_tx.clone(),
                    wake: w_wake.clone(),
                };
                let watcher = match AssetWatcher::under(&project_root, &asset_directory)
                    .with_context(|| format!("Could not watch '{}'", asset_directory.display()))
                {
                    Ok(watcher) => Some(watcher),
                    Err(error) => {
                        let _ = w_tx.send(HotReloadMessage::Warning(format!("{error:#}")));
                        fire_wake(&w_wake);
                        None
                    }
                };
                let mut tick = std::time::Instant::now();
                while !w_stop.load(Ordering::Relaxed) {
                    let external =
                        match watcher.as_ref().map(AssetWatcher::take_changed).transpose() {
                            Ok(Some(changed)) => changed,
                            Ok(None) => false,
                            Err(error) => {
                                let _ = w_tx.send(HotReloadMessage::Warning(format!(
                                    "Could not refresh the asset watch: {error:#}"
                                )));
                                false
                            }
                        };
                    if external {
                        if w_tx
                            .send(HotReloadMessage::ChangesDetected(EXTERNAL))
                            .is_err()
                        {
                            break;
                        }
                        fire_wake(&w_wake);
                    }
                    // ControlTransport is polled by the owner, including when the UI is idle.
                    if tick.elapsed() >= Duration::from_millis(75) {
                        tick = std::time::Instant::now();
                        fire_wake(&w_wake);
                    }
                    thread::sleep(WATCH_INTERVAL);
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
                let _ = watcher_thread.join();
                return Err(error);
            }
        };

        Ok(Self {
            assets: Arc::new(PreviewAssets::default()),
            stop,
            wake: wake_slot,
            messages: msg_rx,
            prepare_tx: Some(prepare_tx),
            last_error: None,
            watcher_thread: Some(watcher_thread),
            loader_thread: Some(loader_thread),
            in_flight: None,
        })
    }

    pub fn set_wake(&self, wake: Arc<dyn Fn() + Send + Sync>) {
        *self.wake.lock().unwrap_or_else(|e| e.into_inner()) = Some(wake);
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
        fire_wake(&self.wake);
    }
}

impl Drop for HotReload {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        drop(self.prepare_tx.take());
        if let Some(handle) = self.watcher_thread.take() {
            let _ = handle.join();
        }
        if let Some(handle) = self.loader_thread.take() {
            let _ = handle.join();
        }
    }
}

fn prepare_with_retries(request: &ReloadRequest, stop: &AtomicBool) -> Result<PreparedReload> {
    let mut delays = RELOAD_RETRY_DELAYS.into_iter();
    loop {
        let attempt = prepare_once(request);
        match attempt {
            Ok(prepared) => {
                // Model errors carry a usable last-good preview. Retry sharing violations
                // within the same budget, then publish that preview with its diagnostic.
                if prepared.assets.needs_retry()
                    && !stop.load(Ordering::Relaxed)
                    && let Some(delay) = delays.next()
                {
                    thread::sleep(delay);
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
                thread::sleep(delay);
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
    hr.in_flight = Some(EXTERNAL | DISCOVER);
    drop(hr.prepare_tx.take());
    hr.loader_thread.take().unwrap().join().unwrap();
    assert!(ws.poll_hot_reload(true));
    assert!(!ws.hot_reload.as_ref().unwrap().is_in_flight());
    assert_eq!(
        ws.pending_reload_flags & (EXTERNAL | DISCOVER),
        EXTERNAL | DISCOVER
    );
    assert!(
        ws.console
            .entries()
            .iter()
            .any(|line| line.message.contains("worker exited"))
    );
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
    use nara_reflect::{ComponentTypeId, ComponentValue};
    use nara_scene::spatial::Transform2d;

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
            .typed::<Transform2d>()
            .unwrap()
            .unwrap()
            .rotation
    };
    let change_disk = |value| {
        let mut disk = SceneDocument::read(&path).unwrap();
        let row = &mut disk.entities[0];
        let mut transform = row.typed::<Transform2d>().unwrap().unwrap();
        transform.rotation = value;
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
        component: ComponentTypeId::new("nara.Transform2d"),
        path: "rotation".parse().unwrap(),
        value: ComponentValue::f64(2.0).unwrap(),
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
