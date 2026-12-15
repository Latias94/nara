use std::{
    collections::BTreeMap,
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU8, Ordering},
        mpsc::{self, Receiver, Sender},
    },
    thread::{self, JoinHandle},
    time::Duration,
};

use anyhow::{Context as _, Result};
use nara_asset::watch::{AssetWatcher, RELOAD_RETRY_DELAYS, is_transient_reload_error};
use nara_core::{AssetId, vfs::DirAssetSource};
use nara_editor_core::{DocumentStamp, EditorDocument, EditorProject, EditorSession, ProjectError};
use nara_scene::authoring::SceneDocument;

use crate::viewport::PreviewAssets;

pub(super) const PREVIEW: u8 = 1;
pub(super) const EXTERNAL: u8 = 2;
pub(super) const DISCOVER: u8 = 4;
const WATCH_INTERVAL: Duration = Duration::from_millis(25);

#[derive(Clone, PartialEq, Eq)]
pub struct ReloadGuard {
    pub scene: DocumentStamp,
    pub index: u64,
    pub active_asset: Option<AssetId>,
    pub dirty: bool,
    pub path: Option<PathBuf>,
}

pub struct ReloadRequest {
    pub guard: ReloadGuard,
    pub project: EditorProject,
    pub session: EditorSession,
    pub assets: Arc<PreviewAssets>,
    pub flags: u8,
    pub sources: BTreeMap<AssetId, SceneDocument>,
}

pub struct PreparedReload {
    pub guard: ReloadGuard,
    pub project: EditorProject,
    pub disk: Option<EditorDocument>,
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
    requests: Arc<AtomicU8>,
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
        initially_empty: bool,
        wake: Option<Arc<dyn Fn() + Send + Sync>>,
    ) -> std::io::Result<Self> {
        let requests = Arc::new(AtomicU8::new(
            PREVIEW | if initially_empty { EXTERNAL } else { 0 },
        ));
        let stop = Arc::new(AtomicBool::new(false));
        let wake_slot: WakeSlot = Arc::new(Mutex::new(wake));
        let (msg_tx, msg_rx) = mpsc::channel();
        let (prepare_tx, prepare_rx) = mpsc::channel::<ReloadRequest>();

        let w_requests = Arc::clone(&requests);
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
                    let flags =
                        w_requests.swap(0, Ordering::Relaxed) | if external { EXTERNAL } else { 0 };
                    if flags != 0 {
                        if w_tx.send(HotReloadMessage::ChangesDetected(flags)).is_err() {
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
                    let result = prepare_with_retries(request, &l_stop);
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
            requests,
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

    pub fn request_preview(&self) {
        self.requests.fetch_or(PREVIEW, Ordering::Relaxed);
    }

    pub fn request_discovery(&self) {
        self.requests.fetch_or(DISCOVER, Ordering::Relaxed);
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

fn prepare_with_retries(request: ReloadRequest, stop: &AtomicBool) -> Result<PreparedReload> {
    let mut delays = RELOAD_RETRY_DELAYS.into_iter();
    loop {
        let attempt = prepare_once(
            request.guard.clone(),
            request.project.clone(),
            request.session.snapshot_for_background()?,
            Arc::clone(&request.assets),
            request.flags,
            &request.sources,
        );
        match attempt {
            Ok(prepared) => return Ok(prepared),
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

fn prepare_once(
    guard: ReloadGuard,
    mut project: EditorProject,
    mut session: EditorSession,
    previous_assets: Arc<PreviewAssets>,
    flags: u8,
    sources: &BTreeMap<AssetId, SceneDocument>,
) -> Result<PreparedReload> {
    let mut disk = None;
    let mut prefabs = BTreeMap::new();
    if flags & (EXTERNAL | DISCOVER) != 0 {
        if flags & DISCOVER != 0 {
            project.refresh_assets().map_err(project_reload_error)?;
        } else {
            project.rescan_assets().map_err(project_reload_error)?;
        }
        let schemas = session.registry().catalog().components();
        disk = guard
            .active_asset
            .map(|id| {
                project
                    .reload_document(id, schemas)
                    .map_err(project_reload_error)
                    .with_context(|| format!("Could not reload scene asset {id}"))
            })
            .transpose()?;
        let source = disk
            .as_ref()
            .filter(|_| !guard.dirty)
            .map_or(session.document().scene(), |disk| disk.scene());
        prefabs = project
            .reload_prefabs(source, schemas)
            .map_err(project_reload_error)?;
        prefabs.extend(sources.clone());
        session.reload_sources(disk.clone(), prefabs.clone())?;
    }
    let source = DirAssetSource::new(project.directory())?;
    let assets = PreviewAssets::load(
        session.preview_scene(),
        &source,
        project.asset_database(),
        &previous_assets,
    )?;
    Ok(PreparedReload {
        guard,
        project,
        disk,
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
