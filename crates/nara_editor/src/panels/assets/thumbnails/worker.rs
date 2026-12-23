use std::{
    collections::VecDeque,
    path::PathBuf,
    sync::{
        Arc, OnceLock,
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc::{self, Receiver, SyncSender},
    },
    thread::{self, JoinHandle},
};

use nara_core::{AssetId, fs::SafeDir, vfs::VfsPath};
use nara_editor_core::{AssetThumbnail, AssetThumbnailEntry, AssetThumbnailRequest, EditorProject};

use crate::workspace::jobs::WakeCallback;

// Count jobs through publication so even a suspended surface bounds the result queue.
const WINDOW: usize = 16;

pub(super) enum Preview {
    Image,
    Material2d,
    Material,
    Animation,
    Flipbook(Option<VfsPath>),
    Model(Arc<EditorProject>, AssetId, u64),
}

pub(super) struct ThumbJob {
    pub root: PathBuf,
    pub request: AssetThumbnailRequest,
    pub preview: Preview,
    pub generation: u64,
    pub slot: usize,
    pub wake: Arc<OnceLock<WakeCallback>>,
}

impl ThumbJob {
    fn render(self) -> Option<AssetThumbnailEntry> {
        let assets = SafeDir::open_root(&self.root).ok()?;
        let request = self.request;
        let decode_path = |path: &str, bytes: &[u8]| {
            nara_editor_viewport_wgpu::assets::decode_thumbnail_image(path, bytes)
        };
        match self.preview {
            Preview::Image => {
                let path = request.path().to_owned();
                request.decode_in(&assets, |bytes| decode_path(&path, bytes))
            }
            Preview::Material2d => request.render_in(&assets, 0, None, |bytes, _| {
                AssetThumbnail::material2d(bytes)
            }),
            Preview::Material => {
                request.render_in(&assets, 0, None, |bytes, _| AssetThumbnail::material(bytes))
            }
            Preview::Animation => request.render_in(&assets, 0, None, |bytes, _| {
                AssetThumbnail::animation(bytes)
            }),
            Preview::Flipbook(atlas) => {
                let path = atlas.as_ref().map(VfsPath::as_str);
                request.render_in(&assets, 0, path, |bytes, img| {
                    let image = path
                        .zip(img)
                        .and_then(|(atlas_path, data)| decode_path(atlas_path, data).ok());
                    AssetThumbnail::flipbook(bytes, image.as_ref())
                })
            }
            Preview::Model(project, id, revision) => {
                request.render_in(&assets, revision, None, |bytes, _| {
                    nara_editor_viewport_wgpu::assets::model_thumbnail(&project, id, bytes)
                        .unwrap_or_else(|_| AssetThumbnail::model(&[], 0))
                })
            }
        }
        .ok()
    }
}

pub(super) struct Completion {
    pub generation: u64,
    pub slot: usize,
    pub entry: Option<AssetThumbnailEntry>,
}

pub(super) struct Worker {
    jobs: Option<SyncSender<ThumbJob>>,
    results: Receiver<Completion>,
    thread: Option<JoinHandle<()>>,
    generation: Arc<AtomicU64>,
    ready: Arc<AtomicBool>,
    outstanding: usize,
}

impl Worker {
    pub fn spawn(generation: Arc<AtomicU64>) -> std::io::Result<Self> {
        let (jobs, input) = mpsc::sync_channel::<ThumbJob>(WINDOW);
        let (output, results) = mpsc::channel();
        let ready = Arc::new(AtomicBool::new(false));
        let pending = Arc::clone(&ready);
        let current = Arc::clone(&generation);
        let thread = thread::Builder::new()
            .name("nara-editor-thumbs".into())
            .spawn(move || {
                for job in input {
                    let generation = job.generation;
                    let slot = job.slot;
                    let wake = Arc::clone(&job.wake);
                    // A cancelled job still releases its slot, without opening the file.
                    let entry = if current.load(Ordering::Acquire) == generation {
                        job.render()
                    } else {
                        None
                    };
                    let result = Completion {
                        generation,
                        slot,
                        entry,
                    };
                    if output.send(result).is_err() {
                        break;
                    }
                    if !pending.swap(true, Ordering::AcqRel)
                        && let Some(wake) = wake.get()
                    {
                        wake();
                    }
                }
            })?;
        Ok(Self {
            jobs: Some(jobs),
            results,
            thread: Some(thread),
            generation,
            ready,
            outstanding: 0,
        })
    }

    pub fn has_results(&self) -> bool {
        self.ready.load(Ordering::Acquire)
    }

    pub fn submit(&mut self, pending: &mut VecDeque<ThumbJob>) {
        while self.outstanding < WINDOW {
            let Some(job) = pending.pop_front() else {
                break;
            };
            // Each outstanding job owns one slot, including jobs from old generations.
            let jobs = self.jobs.as_ref().expect("live worker");
            if jobs.try_send(job).is_err() {
                pending.clear();
                break;
            }
            self.outstanding += 1;
        }
    }

    pub fn poll(&mut self) -> Vec<Completion> {
        // Rearm before reading so a concurrent publication cannot lose its wake.
        self.ready.store(false, Ordering::Release);
        let completed: Vec<_> = self.results.try_iter().collect();
        self.outstanding -= completed.len();
        completed
    }

    pub fn wait_for_batch(&mut self) -> Result<Vec<Completion>, mpsc::RecvError> {
        let count = std::mem::take(&mut self.outstanding);
        let batch = (0..count).map(|_| self.results.recv()).collect();
        self.ready.store(false, Ordering::Release);
        batch
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        self.generation.fetch_add(1, Ordering::AcqRel);
        drop(self.jobs.take());
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}
