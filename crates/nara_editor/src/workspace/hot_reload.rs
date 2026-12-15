use std::{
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
use nara_editor_core::{EditorProject, EditorSession, ProjectError};

use crate::viewport::PreviewAssets;

const PREVIEW: u8 = 1;
const EXTERNAL: u8 = 2;
const DISCOVER: u8 = 4;
const WATCH_INTERVAL: Duration = Duration::from_millis(25);

#[derive(Clone, PartialEq, Eq)]
pub struct ReloadGuard {
    pub scene: u64,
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
}

pub struct PreparedReload {
    pub guard: ReloadGuard,
    pub project: EditorProject,
    pub session: EditorSession,
    pub scene_changed: bool,
    pub assets: PreviewAssets,
}

pub enum HotReloadMessage {
    ChangesDetected(u8),
    Prepared(Result<Box<PreparedReload>, String>),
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
    in_flight: bool,
}

impl HotReload {
    pub fn start(
        project_root: PathBuf,
        asset_directory: PathBuf,
        initially_empty: bool,
        wake: Option<Arc<dyn Fn() + Send + Sync>>,
    ) -> Self {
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
                    thread::sleep(WATCH_INTERVAL);
                }
            })
            .ok();

        let l_stop = Arc::clone(&stop);
        let l_tx = msg_tx;
        let l_wake = Arc::clone(&wake_slot);
        let loader_thread = thread::Builder::new()
            .name("nara-editor-assets".into())
            .spawn(move || {
                while let Ok(request) = prepare_rx.recv() {
                    if l_stop.load(Ordering::Relaxed) {
                        break;
                    }
                    let result = prepare_with_retries(request, &l_stop);
                    if l_stop.load(Ordering::Relaxed) {
                        break;
                    }
                    let _ = l_tx.send(HotReloadMessage::Prepared(
                        result.map(Box::new).map_err(|error| format!("{error:#}")),
                    ));
                    fire_wake(&l_wake);
                }
            })
            .ok();

        Self {
            assets: Arc::new(PreviewAssets::default()),
            requests,
            stop,
            wake: wake_slot,
            messages: msg_rx,
            prepare_tx: Some(prepare_tx),
            last_error: None,
            watcher_thread,
            loader_thread,
            in_flight: false,
        }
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
        self.in_flight
    }

    pub fn submit_prepare(&mut self, request: ReloadRequest) -> bool {
        if self
            .prepare_tx
            .as_ref()
            .is_some_and(|tx| tx.send(request).is_ok())
        {
            self.in_flight = true;
            true
        } else {
            false
        }
    }

    pub fn finish_in_flight(&mut self) {
        self.in_flight = false;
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
) -> Result<PreparedReload> {
    let mut scene_changed = false;
    if flags & (EXTERNAL | DISCOVER) != 0 {
        if flags & DISCOVER != 0 {
            project.refresh_assets().map_err(project_reload_error)?;
        } else {
            project.rescan_assets().map_err(project_reload_error)?;
        }
        let schemas = session.registry().catalog().components();
        let disk = guard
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
        let prefabs = project
            .reload_prefabs(source, schemas)
            .map_err(project_reload_error)?;
        scene_changed = session.reload_sources(disk, prefabs)?;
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
        session,
        scene_changed,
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
