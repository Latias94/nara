#![forbid(unsafe_code)]

use std::{
    collections::{HashMap, VecDeque},
    sync::{
        Arc, OnceLock,
        atomic::{AtomicU64, Ordering},
    },
};

use fret_core::{NodeId, TextureResolution, TextureResource, UiTree, UiValue};
use fret_data::DataStore;
use fret_host::SharedGpuContext;
use fret_render::{AlphaMode, ColorTransfer, TextureId};
use fret_wgpu::{ExternalTextureDesc, TextureSamplerDesc};
use nara_core::{AssetId, vfs::VfsPath};
use nara_editor_core::{AssetThumbnail, AssetThumbnailCache, DocumentStamp, EditorProject};
use nara_scene::components::{Sprite3dSource, SpriteAnimatorSource, SpriteSource};

use super::{AssetsPanel, Workspace};
use crate::workspace::jobs::{RetirementTracker, WakeCallback};
use worker::{Completion, Preview, ThumbJob, Worker};

mod worker;

// Bound both the number of GPU slots and the work retained for a single view.
const MAX_TILES: usize = AssetThumbnailCache::DEFAULT_CAPACITY;

struct Tile {
    path: String,
    row: usize,
    image: Option<Arc<AssetThumbnail>>,
    loading: bool,
}

#[derive(Default)]
pub(super) struct Thumbnails {
    cache: AssetThumbnailCache,
    worker: Option<Worker>,
    retirements: Option<RetirementTracker>,
    retries: u8,
    generation: Arc<AtomicU64>,
    wake: Arc<OnceLock<WakeCallback>>,
    pending: VecDeque<ThumbJob>,
    models: Option<Arc<EditorProject>>,
    atlas_stamp: Option<(DocumentStamp, u64)>,
    atlases: HashMap<AssetId, VfsPath>,
    tiles: Vec<Tile>,
    uploaded: Vec<Option<(Arc<AssetThumbnail>, fret_wgpu::ExternalTextureHandle)>>,
    ready: HashMap<String, (TextureId, [f32; 2])>,
    changed: bool,
}

impl Drop for Thumbnails {
    fn drop(&mut self) {
        self.generation.fetch_add(1, Ordering::AcqRel);
        self.pending.clear();
        if let (Some(worker), Some(retirements)) = (self.worker.take(), self.retirements.as_ref()) {
            worker.retire(retirements);
        }
    }
}

impl Thumbnails {
    pub(super) fn retire(&mut self, retirements: &RetirementTracker) {
        self.generation.fetch_add(1, Ordering::AcqRel);
        self.pending.clear();
        if let Some(worker) = self.worker.take() {
            worker.retire(retirements);
        }
    }

    pub(super) fn cancel(&mut self) {
        self.generation.fetch_add(1, Ordering::AcqRel);
        self.retries = 0;
        self.pending.clear();
        self.tiles.clear();
        self.changed = true;
    }

    pub(super) fn sync_atlases(&mut self, ws: &Workspace) -> bool {
        let stamp = (ws.session().stamp(), ws.asset_scan_revision);
        if self.atlas_stamp == Some(stamp) {
            return false;
        }
        if self.atlas_stamp.is_none_or(|(_, scan)| scan != stamp.1) {
            self.models = None;
        }
        self.atlas_stamp = Some(stamp);
        let mut atlases = HashMap::new();
        // Flipbooks store UVs. The paired sprite on the same entity owns the atlas.
        for row in &ws.session().preview_scene().entities {
            let animator = row.typed::<SpriteAnimatorSource>().ok().flatten();
            let spatial = row.typed::<Sprite3dSource>().ok().flatten();
            let binding =
                nara_sprite_anim::effective_flipbook_binding(animator.as_ref(), spatial.as_ref())
                    .map(|(set, _)| set);
            let mut pair = |set: Option<AssetId>, image: Option<nara_asset::AssetProductRef>| {
                let image = image
                    .filter(|key| key.is_primary())
                    .map(|key| key.source_id());
                if let Some(set) = set
                    && let Some(path) = image.and_then(|id| ws.project.asset_hint(id))
                    && nara_editor_viewport_wgpu::assets::supports_image(path.as_str())
                {
                    atlases.entry(set).or_insert(path);
                }
            };
            if let Ok(Some(sprite)) = row.typed::<SpriteSource>() {
                pair(binding, sprite.image);
            }
            if let Some(sprite) = spatial {
                pair(binding, sprite.image);
            }
        }
        let changed = self.atlases != atlases;
        self.atlases = atlases;
        changed
    }

    pub(super) fn preview(
        &mut self,
        ws: &Workspace,
        id: AssetId,
        path: &str,
        row: usize,
        refresh: bool,
    ) -> String {
        use nara_asset::{
            MATERIAL_2D_IMPORTER, MATERIAL_3D_IMPORTER, MODEL_IMPORTER,
            PROPERTY_ANIMATION_IMPORTER, SPRITE_ANIMATION_IMPORTER, SuffixClassification,
            classify_authoring_filename,
        };
        // Rows are appended in display order and remain stable until cancellation.
        let existing = self.tiles.binary_search_by_key(&row, |tile| tile.row).ok();
        if existing.is_none() && self.tiles.len() >= MAX_TILES {
            return String::new();
        }
        let Some(SuffixClassification::Importer { importer, .. }) =
            classify_authoring_filename(path)
        else {
            return String::new();
        };
        let preview = match importer {
            MATERIAL_2D_IMPORTER => Preview::Material2d,
            MATERIAL_3D_IMPORTER => Preview::Material,
            PROPERTY_ANIMATION_IMPORTER => Preview::Animation,
            SPRITE_ANIMATION_IMPORTER => Preview::Flipbook(self.atlases.get(&id).cloned()),
            MODEL_IMPORTER => {
                let project = self
                    .models
                    .get_or_insert_with(|| Arc::new(ws.project.clone()));
                Preview::Model(Arc::clone(project), id, ws.thumbnail_revision)
            }
            _ if nara_editor_viewport_wgpu::assets::supports_image(path) => Preview::Image,
            _ => return String::new(),
        };
        let request = self.cache.request(path);
        let index = existing.unwrap_or_else(|| {
            self.tiles.push(Tile {
                path: path.into(),
                row,
                image: request.cached().cloned(),
                loading: false,
            });
            self.tiles.len() - 1
        });
        let tile = &mut self.tiles[index];
        if !tile.loading && (refresh || tile.image.is_none()) {
            tile.loading = true;
            self.pending.push_back(ThumbJob {
                root: ws.project.asset_directory().to_owned(),
                request,
                preview,
                generation: self.generation.load(Ordering::Acquire),
                slot: index,
            });
        }
        tile.image
            .as_ref()
            .map(|image| image.caption.clone())
            .unwrap_or_default()
    }

    fn disconnected(&mut self) {
        if let Some(mut worker) = self.worker.take() {
            worker.retry_unfinished(&mut self.pending, self.generation.load(Ordering::Acquire));
        }
        self.retries = self.retries.saturating_add(1);
    }

    pub(super) fn submit(&mut self) {
        const MAX_RETRIES: u8 = 3;
        while !self.pending.is_empty() {
            if self.retries > MAX_RETRIES {
                for job in self.pending.drain(..) {
                    self.tiles[job.slot].loading = false;
                }
                return;
            }
            if self.worker.is_none() {
                match Worker::spawn(self.generation.clone(), self.wake.clone(), self.retries) {
                    Ok(worker) => self.worker = Some(worker),
                    Err(error) => {
                        eprintln!("Cannot start asset previews: {error}");
                        self.disconnected();
                        continue;
                    }
                }
            }
            if self
                .worker
                .as_mut()
                .expect("spawned worker")
                .submit(&mut self.pending)
            {
                return;
            }
            self.disconnected();
        }
    }

    fn poll(&mut self, store: &mut DataStore) -> bool {
        let Some(worker) = &mut self.worker else {
            return false;
        };
        let (completed, connected) = worker.poll();
        if !connected {
            self.disconnected();
        }
        if completed.is_empty() {
            self.submit();
            return false;
        }
        self.publish(store, completed)
    }

    fn publish(&mut self, store: &mut DataStore, completed: Vec<Completion>) -> bool {
        let mut captions = Vec::new();
        let mut changed = false;
        for result in completed {
            if result.generation != self.generation.load(Ordering::Acquire) {
                continue;
            }
            let tile = &mut self.tiles[result.slot];
            tile.loading = false;
            let image = match result.entry {
                Some(entry) => Some(self.cache.store_computed(entry)),
                None => {
                    self.cache.invalidate(&tile.path);
                    None
                }
            };
            match (&tile.image, &image) {
                (Some(old), Some(new)) if Arc::ptr_eq(old, new) => continue,
                (None, None) => continue,
                _ => {}
            }
            let caption = image.as_ref().map_or("", |image| image.caption.as_str());
            if tile.image.as_ref().map_or("", |old| old.caption.as_str()) != caption {
                captions.push((tile.row, UiValue::from(caption)));
            }
            tile.image = image;
            changed = true;
        }
        self.submit();
        if !captions.is_empty() {
            use fret_data::ValueStep::{Field, Index};
            let path = store.path("nara.assets.tiles");
            for (row, caption) in captions {
                let _ = store.update_in_place(path, &[Index(row), Field("dimensions")], caption);
            }
        }
        self.changed |= changed;
        changed
    }
}

impl AssetsPanel {
    /// Return a loaded thumbnail on the current page, if available.
    pub fn thumbnail(&self, path: &str) -> Option<&Arc<AssetThumbnail>> {
        self.thumbnails
            .tiles
            .iter()
            .find(|tile| tile.path == path)?
            .image
            .as_ref()
    }

    #[cfg(test)]
    pub(crate) fn thumbnail_generation(&self) -> std::sync::Weak<AtomicU64> {
        Arc::downgrade(&self.thumbnails.generation)
    }

    #[cfg(test)]
    pub(crate) fn thumbnail_stats(&self) -> (u64, usize, usize) {
        let state = &self.thumbnails;
        (
            state.generation.load(Ordering::Acquire),
            state.tiles.iter().filter(|tile| tile.loading).count(),
            state.cache.entry_count(),
        )
    }
}

impl AssetsPanel {
    /// Synchronous capture barrier. Live frames only poll completed work.
    pub fn flush_thumbnails(
        &mut self,
        store: &mut DataStore,
        ws: &Workspace,
    ) -> Result<(), std::sync::mpsc::RecvError> {
        self.poll_thumbnails(store, ws);
        while let Some(worker) = &mut self.thumbnails.worker {
            let batch = match worker.wait_for_batch() {
                Ok(batch) => batch,
                Err(error) => {
                    self.thumbnails.disconnected();
                    self.thumbnails.submit();
                    if self.thumbnails.worker.is_none() {
                        return Err(error);
                    }
                    continue;
                }
            };
            if batch.is_empty() {
                break;
            }
            self.thumbnails.publish(store, batch);
            self.sync_sorted(store);
        }
        Ok(())
    }
}

// Slot one belongs to the scene viewport. Keep this range stable across project switches.
fn texture_id(index: usize) -> TextureId {
    TextureId(0x4e41_0000 + index as u32)
}

impl AssetsPanel {
    pub fn reset_project(&mut self) {
        let state = &mut self.thumbnails;
        state.cancel();
        let mut thumbnails = Thumbnails::default();
        thumbnails.generation = Arc::clone(&state.generation);
        thumbnails.worker = state.worker.take();
        thumbnails.retirements = state.retirements.clone();
        thumbnails.wake = Arc::clone(&state.wake);
        thumbnails.uploaded = std::mem::take(&mut state.uploaded);
        thumbnails.changed = true;
        *self = Self {
            thumbnails,
            ..Default::default()
        };
    }

    pub(crate) fn set_retirements(&mut self, retirements: RetirementTracker) {
        self.thumbnails.retirements = Some(retirements);
    }

    pub(crate) fn retire(&mut self, retirements: &RetirementTracker) {
        self.thumbnails.retire(retirements);
    }

    pub(crate) fn set_thumbnail_wake(&self, wake: WakeCallback) {
        // The initial asset sync runs before the host supplies its event proxy.
        if self.thumbnails.wake.set(Arc::clone(&wake)).is_ok() && self.thumbnails_ready() {
            wake();
        }
    }

    pub(crate) fn thumbnails_ready(&self) -> bool {
        self.thumbnails
            .worker
            .as_ref()
            .is_some_and(Worker::has_results)
    }

    pub(crate) fn poll_thumbnails(&mut self, store: &mut DataStore, ws: &Workspace) -> bool {
        if self.last_mode.is_some()
            && (self.last_scan_revision != ws.asset_scan_revision
                || self.last_thumbnail_revision != ws.thumbnail_revision
                || self.current_folder != self.last_folder)
        {
            return false;
        }
        let changed = self.thumbnails.poll(store);
        if changed {
            self.sync_sorted(store);
        }
        changed
    }

    pub fn reset_textures(&mut self) {
        self.thumbnails.uploaded.clear();
        self.thumbnails.ready.clear();
        self.thumbnails.changed = true;
    }

    pub fn upload_thumbnails(&mut self, gpu: &mut SharedGpuContext) {
        let state = &mut self.thumbnails;
        if !std::mem::take(&mut state.changed) {
            return;
        }
        state.ready.clear();
        for (_, handle) in state.uploaded.iter().skip(state.tiles.len()).flatten() {
            let _ = handle.unregister(&mut gpu.renderer);
        }
        // Keep each tile's texture ID stable while earlier misses are still loading.
        state.uploaded.resize(state.tiles.len(), None);
        for (index, tile) in state.tiles.iter().enumerate() {
            let id = texture_id(index);
            let uploaded = &mut state.uploaded[index];
            let Some(image) = &tile.image else {
                if let Some((_, handle)) = uploaded.take() {
                    let _ = handle.unregister(&mut gpu.renderer);
                }
                continue;
            };
            if uploaded.as_ref().is_none_or(|(old, handle)| {
                !Arc::ptr_eq(old, image) || handle.resolve(&gpu.renderer).is_err()
            }) {
                let texture = gpu.device.create_texture(&wgpu::TextureDescriptor {
                    label: Some("Asset thumbnail"),
                    size: wgpu::Extent3d {
                        width: image.extent.width,
                        height: image.extent.height,
                        depth_or_array_layers: 1,
                    },
                    mip_level_count: 1,
                    sample_count: 1,
                    dimension: wgpu::TextureDimension::D2,
                    format: wgpu::TextureFormat::Rgba8UnormSrgb,
                    usage: wgpu::TextureUsages::COPY_DST | wgpu::TextureUsages::TEXTURE_BINDING,
                    view_formats: &[],
                    texture_binding_view_dimension: None,
                });
                gpu.queue.write_texture(
                    texture.as_image_copy(),
                    &image.rgba,
                    wgpu::TexelCopyBufferLayout {
                        offset: 0,
                        bytes_per_row: Some(image.extent.width * 4),
                        rows_per_image: None,
                    },
                    texture.size(),
                );
                let desc = ExternalTextureDesc::from_texture(
                    texture,
                    ColorTransfer::Linear,
                    AlphaMode::Straight,
                    TextureSamplerDesc::LINEAR,
                );
                let Ok(handle) = gpu.renderer.register_external_texture_handle(id, desc) else {
                    state.changed = true;
                    break;
                };
                *uploaded = Some((Arc::clone(image), handle));
            }
            let size = [image.extent.width as f32, image.extent.height as f32];
            state.ready.insert(tile.path.clone(), (id, size));
        }
    }

    pub fn bind_thumbnails(&self, tree: &mut UiTree, root: NodeId) {
        let mut pending = vec![root];
        while let Some(node) = pending.pop() {
            if tree.key(node) != Some("asset-thumbnail") {
                pending.extend_from_slice(tree.children(node));
                continue;
            }
            let preview = tree
                .authored_semantics(node)
                .and_then(|s| s.label.as_deref())
                .and_then(|path| self.thumbnails.ready.get(path))
                .copied();
            let _ = tree.set_texture_resource(
                node,
                TextureResource::default().with(|resource| {
                    resource.resolution = preview.map(|(id, _)| TextureResolution::Ready(id));
                }),
            );
            if let Ok(mut viewport) = tree.node_mut(node) {
                let _ = viewport.set_viewport_content_size(preview.map(|(_, size)| size));
            }
        }
    }
}

#[cfg(test)]
mod recovery_tests {
    use super::*;

    fn queued(root: &std::path::Path, preview: Preview) -> Thumbnails {
        let mut state = Thumbnails::default();
        let path = "example.png";
        state.tiles.push(Tile {
            path: path.into(),
            row: 0,
            image: None,
            loading: true,
        });
        state.pending.push_back(ThumbJob {
            root: root.into(),
            request: state.cache.request(path),
            preview,
            generation: 0,
            slot: 0,
        });
        state.submit();
        state
    }

    #[test]
    fn render_panic_releases_slot_without_losing_worker() {
        let dir = tempfile::tempdir().unwrap();
        let mut state = queued(dir.path(), Preview::Panic);
        let completed = state.worker.as_mut().unwrap().wait_for_batch().unwrap();
        assert!(matches!(
            completed.as_slice(),
            [Completion { entry: None, .. }]
        ));
        state.publish(&mut DataStore::new(), completed);
        assert!(!state.tiles[0].loading);
        assert!(state.worker.as_mut().unwrap().poll().1);
    }

    #[test]
    fn replacement_worker_completes_the_lost_slot() {
        let dir = tempfile::tempdir().unwrap();
        let mut state = queued(dir.path(), Preview::Image);
        let mut store = DataStore::new();
        state.worker.as_mut().unwrap().disconnect();
        state.poll(&mut store);
        assert_eq!(state.retries, 1);
        let batch = state.worker.as_mut().unwrap().wait_for_batch().unwrap();
        assert_eq!(batch.len(), 1);
        state.publish(&mut store, batch);
        assert!(!state.tiles[0].loading);
    }

    #[test]
    fn disconnect_replays_in_flight_work_with_a_per_generation_limit() {
        let dir = tempfile::tempdir().unwrap();
        let mut state = queued(dir.path(), Preview::Image);
        let mut store = DataStore::new();
        for _ in 0..4 {
            state.worker.as_mut().unwrap().disconnect();
            state.poll(&mut store);
        }
        assert!(state.worker.is_none() && state.pending.is_empty());
        assert!(!state.tiles[0].loading);
        state.cancel();
        assert_eq!(state.retries, 0);
    }

    #[test]
    fn retire_stops_worker_without_draining_queued_jobs_or_blocking_ui() {
        use std::sync::{
            atomic::{AtomicUsize, Ordering},
            mpsc,
        };
        use std::time::{Duration, Instant};

        let dir = tempfile::tempdir().unwrap();
        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let release_rx = Arc::new(std::sync::Mutex::new(release_rx));
        let rendered = Arc::new(AtomicUsize::new(0));

        let mut state = Thumbnails::default();
        for slot in 0..8 {
            let path = format!("item_{slot}.png");
            state.tiles.push(Tile {
                path: path.clone(),
                row: slot,
                image: None,
                loading: true,
            });
            let count = Arc::clone(&rendered);
            let entered = entered_tx.clone();
            let release = Arc::clone(&release_rx);
            state.pending.push_back(ThumbJob {
                root: dir.path().into(),
                request: state.cache.request(&path),
                preview: Preview::Hook(Arc::new(move || {
                    if count.fetch_add(1, Ordering::AcqRel) == 0 {
                        let _ = entered.send(());
                        let _ = release.lock().unwrap().recv();
                    }
                })),
                generation: 0,
                slot,
            });
        }
        state.submit();
        entered_rx.recv_timeout(Duration::from_secs(2)).unwrap();

        let retirements = RetirementTracker::default();
        let started = Instant::now();
        state.retire(&retirements);
        // Must return immediately without waiting for the in-flight render or remaining 7 jobs.
        assert!(started.elapsed() < Duration::from_millis(250));
        assert!(!retirements.wait(Duration::ZERO));

        drop(release_tx);
        assert!(retirements.wait(Duration::from_secs(2)));
        assert_eq!(
            rendered.load(Ordering::Acquire),
            1,
            "queued jobs must be skipped once stop is signaled"
        );
    }
}

#[test]
fn atlas_pairing_ignores_an_inline_set_shadowed_by_a_sibling() {
    use nara_editor_core::EditorCommand;
    let (_copy, mut ws) = crate::workspace::fixture();
    let id = ws.create(nara_core::Vec2::ZERO, None, None).unwrap();
    let image = ws
        .session()
        .preview_scene()
        .entities
        .iter()
        .find_map(|row| row.typed::<SpriteSource>().ok()??.image)
        .unwrap();
    let hidden: AssetId = "0193a100-1111-7000-8000-000000000011".parse().unwrap();
    let visible: AssetId = "0193a100-1111-7000-8000-000000000012".parse().unwrap();
    let mut row = nara_scene::authoring::SceneEntity::new(id, "Card");
    row.set(&Sprite3dSource {
        image: Some(image),
        flipbook: Some(hidden),
        flipbook_clip: Some("idle".into()),
        ..Default::default()
    })
    .unwrap();
    row.set(&SpriteAnimatorSource {
        set: visible,
        clip: "walk".into(),
    })
    .unwrap();
    for (component, value) in row.components {
        assert!(ws.apply(EditorCommand::SetComponent {
            entities: vec![id],
            component,
            value
        }));
    }
    let mut thumbnails = Thumbnails::default();
    thumbnails.sync_atlases(&ws);
    assert!(thumbnails.atlases.contains_key(&visible));
    assert!(!thumbnails.atlases.contains_key(&hidden));
}
