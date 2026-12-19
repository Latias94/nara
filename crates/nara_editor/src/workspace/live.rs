use std::sync::atomic::{AtomicU64, Ordering};

use super::*;
use nara_editor_core::{
    editor_ipc::{EDITOR_IPC_DIR_ENV, EditorControlServer, default_host_runtime_dir},
    play::{
        BatchCapturePolicy, LiveCapabilities, LiveFieldAddress, LiveFieldSample, LiveReply,
        PendingLiveChange, PlayBaselineSnapshot, PostPlayReview,
    },
};
use nara_reflect::FieldScope;

type FieldKey = (EntityUuid, ComponentTypeId, ComponentFieldPath);

#[derive(Default)]
pub(super) struct LiveInspector {
    pub(super) play: Option<std::sync::mpsc::Sender<jobs::PlayRequest>>,
    baseline: Option<PlayBaselineSnapshot>,
    latest: BTreeMap<EntityUuid, String>,
    capabilities: Option<LiveCapabilities>,
    waiting: bool,
    pub(super) sample: Option<jobs::InspectorSample>,
    next: usize,
    last_error: Option<String>,
}

impl Workspace {
    pub(crate) fn bind_control(&mut self) {
        if self.ipc.is_some() {
            return;
        }

        let runtime_dir = default_host_runtime_dir();
        if !runtime_dir.is_absolute() {
            self.warn(format!("{EDITOR_IPC_DIR_ENV} must be an absolute path"));
            return;
        }
        self.bind_control_at(&runtime_dir);
    }

    pub(crate) fn bind_control_at(&mut self, runtime_dir: &Path) {
        static EPOCH: AtomicU64 = AtomicU64::new(1);
        match EditorControlServer::bind(
            runtime_dir,
            self.project.directory(),
            EPOCH.fetch_add(1, Ordering::Relaxed),
        ) {
            Ok(server) => {
                let wake = self.wake.clone();
                match server.into_background(move || {
                    if let Some(wake) = &wake {
                        wake()
                    }
                }) {
                    Ok(inbox) => {
                        self.ipc = Some(inbox);
                        self.info("Editor IPC ready");
                    }
                    Err(error) => self.warn(format!("Could not start Editor IPC: {error}")),
                }
            }
            Err(error) => {
                eprintln!("Editor Control unavailable: {error}");
                self.warn("Editor Control unavailable");
            }
        }
    }

    pub fn live_document(&self) -> Option<DocumentId> {
        self.live
            .baseline
            .as_ref()
            .map(PlayBaselineSnapshot::document_id)
    }

    pub(crate) fn tracks_runtime_entity(&self, entity: EntityUuid) -> bool {
        self.live_document() == Some(self.active_tab().id)
            && self
                .live
                .baseline
                .as_ref()
                .is_some_and(|baseline| baseline.provenance(entity).is_some())
    }

    pub(crate) fn remote_fields(&self) -> BTreeMap<EntityUuid, (usize, &str)> {
        let mut rows = BTreeMap::new();
        if self.live_document() == Some(self.active_tab().id) {
            for (&entity, summary) in &self.live.latest {
                rows.insert(entity, (0, summary.as_str()));
            }
            for delta in self.live_deltas.values() {
                rows.entry(delta.entity).or_insert((0, "")).0 += 1;
            }
        }
        rows
    }

    pub fn has_pending_live_review(&self) -> bool {
        !self.status.is_playing() && !self.live_deltas.is_empty()
    }

    pub(super) fn poll_control(&mut self) -> bool {
        let _ = self.documents.poll_gizmo_lease();
        let active = self
            .live
            .play
            .as_ref()
            .filter(|_| self.status != JobStatus::Stopping);
        let changed = self.ipc.as_ref().is_some_and(|ipc| {
            ipc.poll(&mut self.documents, |request| {
                if let Some(tx) = active {
                    if let Err(std::sync::mpsc::SendError(jobs::PlayRequest::Ipc(request))) =
                        tx.send(jobs::PlayRequest::Ipc(request))
                    {
                        request.inactive();
                    }
                } else {
                    request.inactive();
                }
            })
        });
        if !matches!(self.status, JobStatus::Running | JobStatus::Paused) {
            return changed;
        }
        let Some(play) = active.cloned() else {
            return changed;
        };
        match self.sample_inspector(&play) {
            Ok(sampled) => changed || sampled,
            Err(error) => {
                let message = format!("Live Inspector: {error:#}");
                if self.live.last_error.as_ref() == Some(&message) {
                    return changed;
                }
                self.live.last_error = Some(message.clone());
                self.warn(message);
                true
            }
        }
    }

    fn sample_inspector(
        &mut self,
        play: &std::sync::mpsc::Sender<jobs::PlayRequest>,
    ) -> Result<bool> {
        if self.live.waiting {
            let Some(sample) = self.live.sample.take() else {
                return Ok(false);
            };
            self.live.waiting = false;
            match sample.reply.map_err(anyhow::Error::msg)? {
                LiveReply::Capabilities(capabilities) => {
                    self.live_revision = self.live_revision.wrapping_add(1);
                    self.live.baseline = sample.baseline;
                    self.live.capabilities = Some(capabilities);
                    self.request_field(play)?;
                    return Ok(true);
                }
                LiveReply::Field(sample) => {
                    let changed = self.observe_field(sample)?;
                    if changed {
                        self.live_revision = self.live_revision.wrapping_add(1);
                    }
                    self.request_field(play)?;
                    return Ok(changed);
                }
                _ => {}
            }
        }
        self.request_field(play)
    }

    fn observe_field(&mut self, sample: LiveFieldSample) -> Result<bool> {
        let Some(id) = self.live_document() else {
            return Ok(false);
        };
        let baseline = self.live.baseline.as_ref().expect("bound baseline");
        let (initial, current) = baseline.compared_values(self.documents.session(id)?, &sample)?;
        let key = field_key(&sample);
        let summary = field_summary(&sample);
        let refreshed = self.live.latest.get(&key.0) != Some(&summary)
            && self.outliner_lens == OutlinerLensKind::Remote;
        self.live.latest.insert(key.0, summary);
        if sample.value == initial || sample.value == current {
            return Ok(self.live_deltas.remove(&key).is_some() || refreshed);
        }
        if self
            .live_deltas
            .get(&key)
            .is_some_and(|delta| delta.live == sample.value)
        {
            return Ok(refreshed);
        }
        self.live_deltas.insert(key, delta(initial, sample));
        Ok(true)
    }

    fn request_field(&mut self, play: &std::sync::mpsc::Sender<jobs::PlayRequest>) -> Result<bool> {
        let Some(capabilities) = &self.live.capabilities else {
            self.live.waiting = play.send(jobs::PlayRequest::Describe).is_ok();
            return Ok(false);
        };
        let Some(baseline) = &self.live.baseline else {
            return Ok(false);
        };
        let session = self.documents.session(baseline.document_id())?;
        let [entity] = session.selection().entities() else {
            return Ok(false);
        };
        let Some(provenance) = baseline.provenance(*entity) else {
            return Ok(false);
        };
        let Some(row) = session
            .preview_scene()
            .entities
            .iter()
            .find(|row| row.id == *entity)
        else {
            return Ok(false);
        };
        let mut fields = Vec::new();
        for capability in &capabilities.components {
            if !row.components.contains_key(&capability.component) {
                continue;
            }
            let Some(schema) = session.registry().schema(&capability.component) else {
                continue;
            };
            if schema.version() != capability.schema_version {
                continue;
            }
            for field in schema.fields() {
                let allowed = match &capability.permissions.read {
                    FieldScope::All => true,
                    FieldScope::None => false,
                    FieldScope::AllowList(paths) => paths.contains(field.path()),
                };
                if allowed {
                    fields.push((&capability.component, field.path()));
                }
            }
        }
        if !fields.is_empty() {
            let (component, path) = fields[self.live.next % fields.len()];
            self.live.next = self.live.next.wrapping_add(1);
            self.live.waiting = play
                .send(jobs::PlayRequest::Read(
                    provenance.session_epoch,
                    LiveFieldAddress {
                        target: provenance.target,
                        component: component.clone(),
                        path: path.clone(),
                    },
                ))
                .is_ok();
        }
        Ok(false)
    }

    pub(super) fn review_live(&mut self, review: PostPlayReview) {
        let pending = self
            .documents
            .session(review.baseline.document_id())
            .map_err(anyhow::Error::from)
            .and_then(|session| Ok(review.pending_changes(session)?));
        match pending {
            Ok(changes) => {
                self.live_revision = self.live_revision.wrapping_add(1);
                self.live_deltas.clear();
                for change in changes {
                    match change {
                        PendingLiveChange::Changed {
                            sample, baseline, ..
                        } => {
                            self.live_deltas
                                .insert(field_key(&sample), delta(baseline, sample));
                        }
                        PendingLiveChange::Detached(field) => {
                            self.warn(format!("Detached live field: {field:?}"))
                        }
                    }
                }
                self.live.latest.clear();
                let mut stamps = BTreeMap::new();
                for delta in self.live_deltas.values() {
                    let stamp = delta.sample.stamp;
                    if stamps.get(&delta.entity).is_none_or(|old| stamp >= *old) {
                        stamps.insert(delta.entity, stamp);
                        self.live
                            .latest
                            .insert(delta.entity, field_summary(&delta.sample));
                    }
                }
                self.live.baseline = Some(review.baseline);
            }
            Err(error) => self.warn(format!("Cannot review Play changes: {error}")),
        }
    }

    pub fn keep_live_field(
        &mut self,
        entity: EntityUuid,
        component: ComponentTypeId,
        path: ComponentFieldPath,
    ) -> bool {
        if self.live_document() != Some(self.active_tab().id) {
            return false;
        }
        self.keep_samples(&[(entity, component, path)])
    }

    pub fn keep_live_all(&mut self) -> bool {
        self.keep_samples(&self.live_deltas.keys().cloned().collect::<Vec<_>>())
    }

    fn keep_samples(&mut self, keys: &[FieldKey]) -> bool {
        let Some(baseline) = &self.live.baseline else {
            return false;
        };
        let samples: Vec<_> = keys
            .iter()
            .filter_map(|key| self.live_deltas.get(key).map(|delta| delta.sample.clone()))
            .collect();
        if samples.is_empty() {
            return false;
        }
        match baseline.capture_live_batch_in_workspace(
            &mut self.documents,
            baseline.document_id(),
            &samples,
            BatchCapturePolicy::FailOnAnyConflict,
        ) {
            Ok(report) => {
                self.live_revision = self.live_revision.wrapping_add(1);
                for key in keys {
                    self.live_deltas.remove(key);
                }
                if self.live_deltas.is_empty() {
                    self.post_play_review_open = false;
                }
                self.info(format!("Captured {} Play changes", report.captured_count));
                self.request_preview_assets();
                true
            }
            Err(error) => {
                self.warn(format!("Cannot keep Play changes: {error}"));
                false
            }
        }
    }
}

fn field_summary(sample: &LiveFieldSample) -> String {
    let value = crate::inspector::format_compact(&sample.value);
    format!("{} = {value}", sample.field.path)
        .chars()
        .take(120)
        .collect()
}

fn field_key(sample: &LiveFieldSample) -> FieldKey {
    (
        sample.field.target.entity,
        sample.field.component.clone(),
        sample.field.path.clone(),
    )
}

fn delta(baseline: ComponentValue, sample: LiveFieldSample) -> LiveFieldDelta {
    let (entity, component, path) = field_key(&sample);
    LiveFieldDelta {
        entity,
        component,
        path,
        baseline,
        live: sample.value.clone(),
        sample,
    }
}
