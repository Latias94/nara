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

#[derive(Clone)]
pub(super) enum Preview {
    #[cfg(test)]
    Panic,
    #[cfg(test)]
    Hook(Arc<dyn Fn() + Send + Sync>),
    Image,
    Material2d,
    Material,
    Animation,
    Flipbook(Option<VfsPath>),
    Model(Arc<EditorProject>, AssetId, u64),
}

#[derive(Clone)]
pub(super) struct ThumbJob {
    pub root: PathBuf,
    pub request: AssetThumbnailRequest,
    pub preview: Preview,
    pub generation: u64,
    pub slot: usize,
}

impl ThumbJob {
    fn render(self) -> Option<AssetThumbnailEntry> {
        let assets = SafeDir::open_root(&self.root).ok()?;
        let request = self.request;
        let decode_path = |path: &str, bytes: &[u8]| {
            nara_editor_viewport_wgpu::assets::decode_thumbnail_image(path, bytes)
        };
        match self.preview {
            #[cfg(test)]
            Preview::Panic => panic!("thumbnail renderer"),
            #[cfg(test)]
            Preview::Hook(hook) => {
                hook();
                return None;
            }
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

// Wake an idle host even when the worker exits before publishing a completion.
struct WorkerWake {
    ready: Arc<AtomicBool>,
    callback: Arc<OnceLock<WakeCallback>>,
}

impl WorkerWake {
    fn notify(&self) {
        if !self.ready.swap(true, Ordering::AcqRel)
            && let Some(wake) = self.callback.get()
        {
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| wake()));
        }
    }
}

impl Drop for WorkerWake {
    fn drop(&mut self) {
        if thread::panicking() {
            self.notify();
        }
    }
}

pub(super) struct Worker {
    jobs: Option<SyncSender<ThumbJob>>,
    results: Option<Receiver<Completion>>,
    thread: Option<JoinHandle<()>>,
    stop: Arc<AtomicBool>,
    ready: Arc<AtomicBool>,
    outstanding: VecDeque<ThumbJob>,
}

impl Worker {
    pub fn spawn(
        generation: Arc<AtomicU64>,
        callback: Arc<OnceLock<WakeCallback>>,
        retries: u8,
    ) -> std::io::Result<Self> {
        let (jobs, input) = mpsc::sync_channel::<ThumbJob>(WINDOW);
        let (output, results) = mpsc::channel();
        let ready = Arc::new(AtomicBool::new(false));
        let stop = Arc::new(AtomicBool::new(false));
        let pending = ready.clone();
        let stop_flag = stop.clone();
        let current = generation;
        let thread = thread::Builder::new()
            .name("nara-editor-thumbs".into())
            .spawn(move || {
                // Disconnect results before the exit wake can cause the panel to poll.
                let signal = WorkerWake {
                    ready: pending,
                    callback,
                };
                let results_tx = output;
                if retries > 0 {
                    let deadline = std::time::Instant::now()
                        + std::time::Duration::from_millis(10 << (retries - 1));
                    while !stop_flag.load(Ordering::Acquire) {
                        let Some(remaining) =
                            deadline.checked_duration_since(std::time::Instant::now())
                        else {
                            break;
                        };
                        thread::park_timeout(remaining);
                    }
                }
                for job in input {
                    if stop_flag.load(Ordering::Acquire) {
                        break;
                    }
                    let generation = job.generation;
                    let slot = job.slot;
                    // A cancelled job still releases its slot, without opening the file.
                    let entry = if current.load(Ordering::Acquire) == generation {
                        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| job.render()))
                            .ok()
                            .flatten()
                    } else {
                        None
                    };
                    if stop_flag.load(Ordering::Acquire) {
                        break;
                    }
                    let result = Completion {
                        generation,
                        slot,
                        entry,
                    };
                    if results_tx.send(result).is_err() {
                        break;
                    }
                    signal.notify();
                }
            })?;
        Ok(Self {
            jobs: Some(jobs),
            results: Some(results),
            thread: Some(thread),
            stop,
            ready,
            outstanding: VecDeque::new(),
        })
    }

    fn signal_stop(&mut self) {
        self.stop.store(true, Ordering::Release);
        drop(self.jobs.take());
        drop(self.results.take());
        if let Some(thread) = &self.thread {
            thread.thread().unpark();
        }
    }

    pub fn retire(mut self, retirements: &crate::workspace::jobs::RetirementTracker) {
        self.signal_stop();
        if let Some(thread) = self.thread.take() {
            retirements.reap(move || {
                let _ = thread.join();
            });
        }
    }

    pub fn has_results(&self) -> bool {
        self.ready.load(Ordering::Acquire)
            || self.thread.as_ref().is_some_and(JoinHandle::is_finished)
    }

    pub fn submit(&mut self, pending: &mut VecDeque<ThumbJob>) -> bool {
        while self.outstanding.len() < WINDOW {
            let Some(job) = pending.front() else { break };
            match self
                .jobs
                .as_ref()
                .expect("live worker")
                .try_send(job.clone())
            {
                Ok(()) => self
                    .outstanding
                    .push_back(pending.pop_front().expect("front")),
                Err(mpsc::TrySendError::Full(_)) => break,
                Err(mpsc::TrySendError::Disconnected(_)) => return false,
            }
        }
        true
    }

    pub fn retry_unfinished(&mut self, pending: &mut VecDeque<ThumbJob>, generation: u64) {
        for job in self.outstanding.drain(..).rev() {
            if job.generation == generation {
                pending.push_front(job);
            }
        }
    }

    pub fn poll(&mut self) -> (Vec<Completion>, bool) {
        self.ready.store(false, Ordering::Release);
        let mut completed = Vec::new();
        let Some(results) = &self.results else {
            return (completed, false);
        };
        loop {
            match results.try_recv() {
                Ok(result) => {
                    self.outstanding.pop_front();
                    completed.push(result);
                }
                Err(mpsc::TryRecvError::Empty) => return (completed, true),
                Err(mpsc::TryRecvError::Disconnected) => return (completed, false),
            }
        }
    }

    pub fn wait_for_batch(&mut self) -> Result<Vec<Completion>, mpsc::RecvError> {
        let Some(results) = &self.results else {
            return Err(mpsc::RecvError);
        };
        let batch = (0..self.outstanding.len())
            .map(|_| results.recv())
            .collect::<Result<_, _>>()?;
        self.outstanding.clear();
        self.ready.store(false, Ordering::Release);
        Ok(batch)
    }

    #[cfg(test)]
    pub fn disconnect(&mut self) {
        self.stop.store(true, Ordering::Release);
        drop(self.jobs.take());
        if let Some(thread) = self.thread.take() {
            thread.thread().unpark();
            thread.join().unwrap();
        }
        if let Some(results) = &self.results {
            while results.try_recv().is_ok() {}
        }
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        self.signal_stop();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}
