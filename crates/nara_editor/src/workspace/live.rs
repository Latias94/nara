use std::{
    sync::atomic::{AtomicU64, Ordering},
    time::Duration,
};

use super::*;
use nara_editor_core::{
    editor_ipc::EditorControlServer,
    play::{
        BatchCapturePolicy, LiveCapabilities, LiveFieldAddress, LiveFieldSample, LiveReply,
        LiveRequestTicket, PendingLiveChange, PlayBaselineSnapshot, PlayModeSession,
        PostPlayReview,
    },
};
use nara_reflect::FieldScope;

const TIMEOUT: Duration = Duration::from_secs(2);
type FieldKey = (EntityUuid, ComponentTypeId, ComponentFieldPath);

#[derive(Default)]
pub(super) struct LiveInspector {
    pub(super) play: Option<jobs::SharedPlay>,
    baseline: Option<PlayBaselineSnapshot>,
    capabilities: Option<LiveCapabilities>,
    ticket: Option<LiveRequestTicket>,
    next: usize,
    last_error: Option<String>,
}

impl Workspace {
    pub(crate) fn bind_control(&mut self) {
        if self.ipc.is_some() {
            return;
        }

        let runtime_dir = std::env::var_os("NARA_EDITOR_IPC_DIR")
            .or_else(|| std::env::var_os("XDG_RUNTIME_DIR"))
            .map_or_else(std::env::temp_dir, PathBuf::from);
        if !runtime_dir.is_absolute() {
            self.warn("NARA_EDITOR_IPC_DIR must be an absolute path");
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
                self.info(format!(
                    "Editor Control available with NARA_EDITOR_IPC_DIR={}",
                    runtime_dir.display()
                ));
                self.ipc = Some(server);
            }
            Err(error) => self.warn(format!("Editor Control unavailable: {error}")),
        }
    }

    pub fn live_document(&self) -> Option<DocumentId> {
        self.live
            .baseline
            .as_ref()
            .map(PlayBaselineSnapshot::document_id)
    }

    pub fn has_pending_live_review(&self) -> bool {
        !self.status.is_playing() && !self.live_deltas.is_empty()
    }

    pub(super) fn poll_control(&mut self) -> bool {
        let Some(shared) = self.live.play.clone() else {
            if let Some(ipc) = &mut self.ipc {
                ipc.poll(&mut self.documents, None);
            }
            return false;
        };
        // Don't block the UI while the worker drains process output or stops the child.
        let Ok(mut play) = shared.try_lock() else {
            return false;
        };
        if let Some(ipc) = &mut self.ipc {
            ipc.poll(&mut self.documents, Some(&mut play));
        }
        if !matches!(self.status, JobStatus::Running | JobStatus::Paused) {
            return false;
        }
        match self.sample_inspector(&mut play) {
            Ok(changed) => changed,
            Err(error) => {
                let message = format!("Live Inspector: {error:#}");
                if self.live.last_error.as_ref() == Some(&message) {
                    return false;
                }
                self.live.last_error = Some(message.clone());
                self.warn(message);
                true
            }
        }
    }

    fn sample_inspector(&mut self, play: &mut PlayModeSession) -> Result<bool> {
        if let Some(ticket) = self.live.ticket {
            let Some(reply) = play.take_live_reply(ticket) else {
                return Ok(false);
            };
            self.live.ticket = None;
            match reply? {
                LiveReply::Capabilities(capabilities) => {
                    self.live.baseline = play.play_baseline().cloned();
                    self.live.capabilities = Some(capabilities);
                }
                LiveReply::Field(sample) => {
                    let Some(id) = self.live_document() else {
                        return Ok(false);
                    };
                    let baseline = self.live.baseline.as_ref().expect("bound baseline");
                    let (initial, current) =
                        baseline.compared_values(self.documents.session(id)?, &sample)?;
                    let key = field_key(&sample);
                    if sample.value == initial || sample.value == current {
                        return Ok(self.live_deltas.remove(&key).is_some());
                    }
                    if self
                        .live_deltas
                        .get(&key)
                        .is_some_and(|delta| delta.live == sample.value)
                    {
                        return Ok(false);
                    }
                    self.live_deltas.insert(key, delta(initial, sample));
                    return Ok(true);
                }
                _ => {}
            }
        }
        let Some(capabilities) = &self.live.capabilities else {
            self.live.ticket = Some(play.describe_live_capabilities(TIMEOUT)?);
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
            self.live.ticket = Some(play.read_live_field(
                provenance.session_epoch,
                LiveFieldAddress {
                    target: provenance.target,
                    component: component.clone(),
                    path: path.clone(),
                },
                TIMEOUT,
            )?);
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
