use super::*;
use nara_editor_core::editor_ipc::{
    AuthoringEditorState, EDITOR_IPC_DIR_ENV, EditorControlServer, default_host_runtime_dir,
};
use nara_editor_core::play::{
    BatchCaptureError, BatchCapturePolicy, LIVE_SAMPLE_CACHE_CAPACITY, LIVE_SAMPLE_CACHE_MAX_BYTES,
    LiveCapabilities, LiveFieldAddress, LiveFieldSample, LiveReply, LiveWriteState,
    PendingLiveChange, PlayBaselineSnapshot, PostPlayReview,
};
use nara_reflect::{ComponentFieldSchema, FieldScope};
use std::collections::VecDeque;

#[cfg(test)]
mod tests;

type FieldKey = (EntityUuid, ComponentTypeId, ComponentFieldPath);

// Only transient receipts and values explicitly kept by the user need a cache.
// Unchanged fields borrow their launch value directly from the snapshot.
const MAX_FEEDBACK_FIELDS: usize = 512;
const MAX_FEEDBACK_BYTES: usize = 2 * 1024 * 1024;

#[derive(Default)]
struct FeedbackCache {
    entries: VecDeque<FieldFeedback>,
    bytes: usize,
}

struct FieldFeedback {
    key: FieldKey,
    kept: Option<ComponentValue>,
    write: Option<LiveWriteState>,
    bytes: usize,
}

impl FeedbackCache {
    fn get(&self, key: &FieldKey) -> Option<&FieldFeedback> {
        self.entries.iter().rev().find(|entry| entry.key == *key)
    }

    fn update(
        &mut self,
        sample: &LiveFieldSample,
        write: Option<LiveWriteState>,
        keep: bool,
    ) -> bool {
        let key = field_key(sample);
        if !keep && self.get(&key).and_then(|entry| entry.write) == write {
            return false;
        }
        let old = self
            .entries
            .iter()
            .position(|entry| entry.key == key)
            .and_then(|i| self.entries.remove(i));
        if let Some(ref old) = old {
            self.bytes -= old.bytes;
        }
        let (kept, bytes) = if keep {
            let bytes = sample.estimated_bytes();
            if bytes > MAX_FEEDBACK_BYTES {
                return true;
            }
            (Some(sample.value.clone()), bytes)
        } else if let Some(old) = old {
            (old.kept, old.bytes)
        } else {
            // A receipt does not retain the sampled payload.
            let address = LiveFieldSample {
                field_version: None,
                translation: None,
                stamp: sample.stamp,
                field: sample.field.clone(),
                value: ComponentValue::Null,
            };
            (None, address.estimated_bytes())
        };
        if (kept.is_none() && write.is_none()) || bytes > MAX_FEEDBACK_BYTES {
            return true;
        }
        while self.entries.len() >= MAX_FEEDBACK_FIELDS || self.bytes + bytes > MAX_FEEDBACK_BYTES {
            let evicted = self
                .entries
                .pop_front()
                .expect("admitted entry fits an empty cache");
            self.bytes -= evicted.bytes;
        }
        self.bytes += bytes;
        self.entries.push_back(FieldFeedback {
            key,
            kept,
            write,
            bytes,
        });
        true
    }
}

#[derive(Default)]
pub(super) struct LiveInspector {
    pub(super) play: Option<std::sync::mpsc::Sender<jobs::PlayRequest>>,
    baseline: Option<PlayBaselineSnapshot>,
    latest: BTreeMap<EntityUuid, String>,
    capabilities: Option<LiveCapabilities>,
    waiting: bool,
    pub(super) sample: Option<jobs::InspectorSample>,
    feedback: FeedbackCache,
    delta_bytes: usize,
    next: usize,
    last_error: Option<String>,
}

impl LiveInspector {
    fn remember_summary(&mut self, entity: EntityUuid, summary: String) {
        // field_summary is limited to 120 characters per entity.
        if self.latest.len() >= LIVE_SAMPLE_CACHE_CAPACITY && !self.latest.contains_key(&entity) {
            self.latest.pop_first();
        }
        self.latest.insert(entity, summary);
    }
}

impl Workspace {
    pub(crate) fn bind_control(&mut self) {
        if self.ipc.is_some() || self.prior_endpoint.is_some() {
            return;
        }

        let runtime_dir = default_host_runtime_dir();
        if !runtime_dir.is_absolute() {
            self.warn(format!("{EDITOR_IPC_DIR_ENV} must be an absolute path"));
            return;
        }
        self.bind_control_at(&runtime_dir);
    }

    pub fn bind_control_at(&mut self, runtime_dir: &Path) {
        match EditorControlServer::bind_next(runtime_dir, self.project.directory()) {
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

    pub(crate) fn live_field_label(
        &self,
        key: &FieldKey,
        authored: Option<&ComponentValue>,
    ) -> &'static str {
        if !self.tracks_runtime_entity(key.0) {
            return "Authored";
        }
        let state = self.live.feedback.get(key);
        match state.and_then(|field| field.write) {
            Some(LiveWriteState::Pending) => return "Pending",
            Some(LiveWriteState::Rejected) => return "Rejected",
            None => {}
        }
        let initial = self.live_baseline_value(key);
        if let Some(delta) = self.live_deltas.get(key)
            && authored != Some(&delta.sample.value)
        {
            // Receipt polling must not clear a failed local capture. After a document
            // change recompute the three-way conflict, including Undo and Redo.
            if let Some(stamp) = delta.keep_conflict
                && (stamp == self.session().stamp() || authored != initial)
            {
                return "Rejected";
            }
            return "Live";
        }
        if let Some(kept) = state.and_then(|entry| entry.kept.as_ref())
            && Some(kept) == authored
        {
            return "Kept";
        }
        if initial.is_some() && initial != authored {
            return "Modified";
        }
        "Authored"
    }

    pub(crate) fn live_baseline_value(&self, key: &FieldKey) -> Option<&ComponentValue> {
        self.live
            .baseline
            .as_ref()?
            .field_value(key.0, &key.1, &key.2)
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
            for (entity, _, _) in self.live_deltas.keys() {
                rows.entry(*entity).or_insert((0, "")).0 += 1;
            }
        }
        rows
    }

    pub fn has_pending_live_review(&self) -> bool {
        !self.status.is_playing() && !self.live_deltas.is_empty()
    }

    pub(crate) fn check_local_write(&self, path: &str) -> std::io::Result<()> {
        if self
            .ipc
            .as_ref()
            .is_some_and(|ipc| ipc.has_active_write_lease(path))
        {
            return Err(std::io::Error::new(
                std::io::ErrorKind::WouldBlock,
                format!(
                    "Cannot write {path} while an external write lease is active. Retry after release or expiry."
                ),
            ));
        }
        Ok(())
    }

    pub(crate) fn check_asset_write(&self, relative: &str) -> std::io::Result<()> {
        self.check_local_write(&format!(
            "{}/{relative}",
            self.project.manifest().paths.assets
        ))
    }

    pub(crate) fn check_document_write(&self, id: DocumentId) -> std::io::Result<()> {
        if let Some(path) = self.document_path(id) {
            self.check_local_write(&path)?;
        }
        Ok(())
    }

    fn document_path(&self, id: DocumentId) -> Option<String> {
        let path = self.documents.session(id).ok()?.document().path()?;
        Some(
            path.strip_prefix(self.project.directory())
                .ok()?
                .to_str()?
                .replace(std::path::MAIN_SEPARATOR, "/"),
        )
    }

    pub(crate) fn record_draft(
        &self,
        state: &mut AuthoringEditorState,
        id: DocumentId,
        detail: &str,
    ) {
        state.generated_inputs_dirty = true;
        if let Some(path) = self.document_path(id) {
            state.inspector_draft(&path, id, detail);
        }
    }

    fn authoring_state(&self) -> AuthoringEditorState {
        let mut state = AuthoringEditorState::default();
        state.generated_inputs_dirty =
            self.status == JobStatus::Schema || self.deferred_schema.is_some();
        if state.generated_inputs_dirty {
            state.asset_edit(
                nara_project::workflow::SCHEMA_CACHE_PATH,
                nara_editor_core::editor_ipc::AuthoringConflictKind::DirtyTab,
            );
        }
        self.record_pending_imports(&mut state);
        for tab in &self.tabs {
            let Ok(session) = self.documents.session(tab.id) else {
                continue;
            };
            let dirty = session.is_dirty() || session.gesture_active();
            state.generated_inputs_dirty |= dirty;
            let Some(path) = self.document_path(tab.id) else {
                continue;
            };
            state.generated_source(&path);
            if dirty {
                state.dirty_tab(&path, tab.id);
            }
            let depth =
                self.documents.undo_status(tab.id).depth + self.documents.redo_status(tab.id).depth;
            state.undo_history(&path, tab.id, depth);
        }
        state
    }

    pub(super) fn poll_control(
        &mut self,
        inspect: impl FnOnce(&Self, &mut AuthoringEditorState),
    ) -> bool {
        if self
            .prior_endpoint
            .as_ref()
            .is_some_and(|rx| !matches!(rx.try_recv(), Err(std::sync::mpsc::TryRecvError::Empty)))
        {
            self.prior_endpoint = None;
            self.bind_control();
        }
        let _ = self.documents.poll_gizmo_lease();
        let active = self
            .live
            .play
            .as_ref()
            .filter(|_| self.status != JobStatus::Stopping);
        let changed = if let Some(ipc) = &self.ipc
            && ipc.has_pending()
        {
            let mut state = self.authoring_state();
            inspect(self, &mut state);
            ipc.poll_with_authoring_state(
                &mut self.documents,
                |request| {
                    if let Some(tx) = active {
                        if let Err(std::sync::mpsc::SendError(jobs::PlayRequest::Ipc(request))) =
                            tx.send(jobs::PlayRequest::Ipc(request))
                        {
                            request.inactive();
                        }
                    } else {
                        request.inactive();
                    }
                },
                &state,
            )
        } else {
            false
        };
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
            let writes = sample.writes;
            match sample.reply.map_err(anyhow::Error::msg)? {
                LiveReply::Capabilities(capabilities) => {
                    self.live_revision = self.live_revision.wrapping_add(1);
                    self.live.baseline = sample.baseline;
                    self.live.capabilities = Some(capabilities);
                    self.request_field(play)?;
                    return Ok(true);
                }
                LiveReply::Field(sample) => {
                    let changed = self.observe_field(sample, &writes)?;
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

    fn observe_field(
        &mut self,
        sample: LiveFieldSample,
        writes: &BTreeMap<ComponentFieldPath, LiveWriteState>,
    ) -> Result<bool> {
        let Some(baseline) = &self.live.baseline else {
            return Ok(false);
        };
        let session = self.documents.session(baseline.document_id())?;
        let (initial, current) = baseline.compared_values(session, &sample)?;
        let entity = sample.field.target.entity;
        let summary = field_summary(&sample);
        let mut changed = self.live.latest.get(&entity) != Some(&summary)
            && self.outliner_lens == OutlinerLensKind::Remote;
        self.live.remember_summary(entity, summary);
        for (leaf, differs) in project_sample(session, sample, &initial, &current) {
            changed |=
                self.live
                    .feedback
                    .update(&leaf, writes.get(&leaf.field.path).copied(), false);
            changed |= self.update_delta(leaf, differs);
        }
        Ok(changed)
    }

    fn remove_delta(&mut self, key: &FieldKey) -> Option<LiveFieldDelta> {
        let old = self.live_deltas.remove(key)?;
        self.live.delta_bytes -= old.bytes;
        Some(old)
    }

    fn update_delta(&mut self, sample: LiveFieldSample, differs: bool) -> bool {
        let key = field_key(&sample);
        if !differs {
            return self.remove_delta(&key).is_some();
        }
        if let Some(delta) = self.live_deltas.get_mut(&key)
            && delta.sample.value == sample.value
            && delta.sample.translation == sample.translation
            && delta.sample.field_version == sample.field_version
        {
            delta.sample.stamp = sample.stamp;
            return false;
        }
        let bytes = sample.estimated_bytes();
        let removed = self.remove_delta(&key);
        if bytes > LIVE_SAMPLE_CACHE_MAX_BYTES {
            return removed.is_some();
        }
        while self.live_deltas.len() >= LIVE_SAMPLE_CACHE_CAPACITY
            || self.live.delta_bytes + bytes > LIVE_SAMPLE_CACHE_MAX_BYTES
        {
            let Some((oldest, _)) = self.live_deltas.iter().min_by_key(|(_, d)| d.sample.stamp)
            else {
                break;
            };
            self.remove_delta(&oldest.clone());
        }
        self.live.delta_bytes += bytes;
        self.live_deltas.insert(
            key,
            LiveFieldDelta {
                sample,
                bytes,
                keep_conflict: removed.and_then(|delta| delta.keep_conflict),
            },
        );
        true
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
            for path in readable_paths(schema, &capability.permissions.read) {
                fields.push((&capability.component, schema, path));
            }
        }
        if !fields.is_empty() {
            let (component, schema, path) = fields[self.live.next % fields.len()];
            self.live.next = self.live.next.wrapping_add(1);
            self.live.waiting = play
                .send(jobs::PlayRequest::Read(
                    provenance.session_epoch,
                    LiveFieldAddress {
                        target: provenance.target,
                        component: component.clone(),
                        path: path.clone(),
                    },
                    schema
                        .field_at_path(path)
                        .filter(|field| field.path() == path)
                        .map(leaf_paths)
                        .unwrap_or_else(|| vec![path.clone()]),
                ))
                .is_ok();
        }
        Ok(false)
    }

    pub(super) fn finish_live(&mut self) {
        self.live.feedback = FeedbackCache::default();
        self.live.play = None;
        self.live.sample = None;
        self.live.capabilities = None;
        self.live.waiting = false;
        self.live_revision = self.live_revision.wrapping_add(1);
        if self.live_deltas.is_empty() {
            self.live = LiveInspector::default();
        }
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
                self.live = LiveInspector::default();
                for change in changes {
                    match change {
                        PendingLiveChange::Changed {
                            sample,
                            baseline,
                            authoring,
                            ..
                        } => {
                            let session = self
                                .documents
                                .session(review.baseline.document_id())
                                .expect("reviewed session");
                            for (leaf, differs) in
                                project_sample(session, sample, &baseline, &authoring)
                            {
                                self.update_delta(leaf, differs);
                            }
                        }
                        PendingLiveChange::Detached(field) => {
                            self.warn(format!("Detached live field: {field:?}"))
                        }
                    }
                }
                let mut stamps = BTreeMap::new();
                for delta in self.live_deltas.values() {
                    let entity = delta.sample.field.target.entity;
                    let stamp = delta.sample.stamp;
                    if stamps.get(&entity).is_none_or(|old| stamp >= *old) {
                        stamps.insert(entity, stamp);
                        self.live
                            .remember_summary(entity, field_summary(&delta.sample));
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
        if let Err(error) = self.check_document_write(baseline.document_id()) {
            self.warn(error.to_string());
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
                    if let Some(delta) = self.remove_delta(key) {
                        let receipt = self.live.feedback.get(key).and_then(|entry| entry.write);
                        self.live.feedback.update(&delta.sample, receipt, true);
                    }
                }
                if self.live_deltas.is_empty() {
                    self.post_play_review_open = false;
                }
                self.info(format!("Captured {} Play changes", report.captured_count));
                self.request_preview_assets();
                true
            }
            Err(error) => {
                if let BatchCaptureError::Conflicts(conflicts) = &error
                    && let Ok(session) = self.documents.session(baseline.document_id())
                {
                    for conflict in conflicts {
                        let field = &conflict.field;
                        let key = (
                            field.target.entity,
                            field.component.clone(),
                            field.path.clone(),
                        );
                        if let Some(delta) = self.live_deltas.get_mut(&key)
                            && delta.sample.field == *field
                        {
                            delta.keep_conflict = Some(session.stamp());
                        }
                    }
                }
                self.live_revision = self.live_revision.wrapping_add(1);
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

fn readable_paths<'a>(
    schema: &'a nara_reflect::ComponentSchema,
    scope: &'a FieldScope,
) -> Vec<&'a ComponentFieldPath> {
    match scope {
        FieldScope::None => Vec::new(),
        FieldScope::All => schema
            .fields()
            .iter()
            .map(ComponentFieldSchema::path)
            .collect(),
        FieldScope::AllowList(paths) => paths
            .iter()
            .filter(|path| {
                schema
                    .field_at_path(path)
                    .is_some_and(|field| field.path() == *path || !paths.contains(field.path()))
            })
            .collect(),
    }
}

fn leaf_paths(field: &ComponentFieldSchema) -> Vec<ComponentFieldPath> {
    crate::inspector::leaves(field.shape())
        .into_iter()
        .map(|(member, _)| {
            ComponentFieldPath::new(
                field
                    .path()
                    .segments()
                    .iter()
                    .chain(member.segments())
                    .cloned(),
            )
        })
        .collect()
}

/// Reads use the granted concrete path. Both live and post-Play samples are
/// split at exactly the same record boundaries as editable Inspector rows.
fn project_sample(
    session: &EditorSession,
    sample: LiveFieldSample,
    initial: &ComponentValue,
    current: &ComponentValue,
) -> Vec<(LiveFieldSample, bool)> {
    use nara_editor_core::play::LiveFieldDiff3Way;
    let changed = |initial: &ComponentValue, sample: &LiveFieldSample, current: &ComponentValue| {
        matches!(
            LiveFieldDiff3Way::compare(initial, sample, current),
            LiveFieldDiff3Way::LiveOnlyChanged | LiveFieldDiff3Way::ConflictBothChanged
        )
    };
    if sample.is_transform_rotation() {
        let differs = changed(initial, &sample, current);
        return vec![(sample, differs)];
    }
    let schema = session.registry().schema(&sample.field.component);
    let paths = schema
        .and_then(|schema| schema.field_at_path(&sample.field.path))
        .filter(|field| field.path() == &sample.field.path)
        .map(leaf_paths)
        .unwrap_or_default();
    if paths.is_empty() || (paths.len() == 1 && paths[0] == sample.field.path) {
        let differs = changed(initial, &sample, current);
        return vec![(sample, differs)];
    }
    paths
        .into_iter()
        .filter_map(|path| {
            let tail = ComponentFieldPath::new(
                path.segments()
                    .strip_prefix(sample.field.path.segments())?
                    .iter()
                    .cloned(),
            );
            let leaf = sample.leaf(path)?;
            let differs = changed(
                initial.get_path(&tail).ok()?,
                &leaf,
                current.get_path(&tail).ok()?,
            );
            Some((leaf, differs))
        })
        .collect()
}
