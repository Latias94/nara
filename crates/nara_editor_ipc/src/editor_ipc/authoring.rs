use super::{
    AuthoringConflictKind as Kind, AuthoringConflictWire, EditorControlResponse as Response,
    EditorIpcError, EditorIpcErrorCode, MAX_AUTHORING_LEASE_PATHS, MAX_AUTHORING_LEASE_TTL_MS,
};
use nara_core::{DocumentId, identity::try_uuid_v7, vfs::VfsPath};
use std::{
    collections::{BTreeMap, BTreeSet},
    time::{Duration, Instant},
};

/// Per-tick snapshot. Match the asset catalogue's case-insensitive path uniqueness rule.
#[derive(Default, Debug, Clone)]
pub struct AuthoringEditorState {
    dirty_tabs: BTreeMap<String, DocumentId>,
    inspector_drafts: BTreeMap<String, (DocumentId, BTreeSet<String>)>,
    undo_history: BTreeMap<String, (DocumentId, usize)>,
    asset_edits: BTreeMap<String, Vec<Kind>>,
    generated_source_open: BTreeSet<String>,
    pub generated_inputs_dirty: bool,
}

impl AuthoringEditorState {
    pub fn dirty_tab(&mut self, path: &str, id: DocumentId) {
        self.dirty_tabs.insert(path.to_lowercase(), id);
    }
    pub fn inspector_draft(&mut self, path: &str, id: DocumentId, field: impl Into<String>) {
        self.inspector_drafts
            .entry(path.to_lowercase())
            .or_insert_with(|| (id, BTreeSet::new()))
            .1
            .insert(field.into());
    }
    pub fn undo_history(&mut self, path: &str, id: DocumentId, depth: usize) {
        if depth > 0 {
            self.undo_history.insert(path.to_lowercase(), (id, depth));
        }
    }
    /// Asset inspectors have no scene document identity.
    pub fn asset_edit(&mut self, path: &str, kind: Kind) {
        self.generated_inputs_dirty |= matches!(kind, Kind::DirtyTab | Kind::InspectorDraft);
        self.asset_edits
            .entry(path.to_lowercase())
            .or_default()
            .push(kind);
    }
    pub fn generated_source(&mut self, path: &str) {
        let path = path.to_lowercase();
        if path.starts_with("src/generated/") && path.ends_with(".rs") {
            self.generated_source_open.insert(path);
        }
    }

    fn conflicts(&self, path: &str, key: &str, out: &mut Vec<AuthoringConflictWire>) {
        let mut add = |kind, document_id, detail| {
            out.push(AuthoringConflictWire {
                path: path.into(),
                kind,
                document_id,
                detail,
            })
        };
        let companion = key
            .strip_suffix(".meta")
            .map_or_else(|| format!("{key}.meta"), str::to_owned);
        for candidate in [key, &companion] {
            if let Some(edits) = self.asset_edits.get(candidate) {
                for &kind in edits {
                    add(kind, None, format!("Asset inspector for {candidate}"));
                }
            }
            if let Some(&id) = self.dirty_tabs.get(candidate) {
                add(
                    Kind::DirtyTab,
                    Some(id),
                    format!("Unsaved changes in {candidate}"),
                );
            }
            if let Some((id, fields)) = self.inspector_drafts.get(candidate) {
                for field in fields {
                    add(Kind::InspectorDraft, Some(*id), field.clone());
                }
            }
            if let Some(&(id, depth)) = self.undo_history.get(candidate) {
                add(
                    Kind::UndoHistoryConflict,
                    Some(id),
                    format!("{depth} undo/redo steps"),
                );
            }
        }
        if key.starts_with("src/generated/")
            && key.ends_with(".rs")
            && (self.generated_inputs_dirty
                || !self.dirty_tabs.is_empty()
                || !self.inspector_drafts.is_empty()
                || self.generated_source_open.contains(key))
        {
            add(
                Kind::GeneratedSourceOpen,
                self.dirty_tabs.get(key).copied(),
                "Generated source is open or its inputs have pending edits".into(),
            );
        }
    }
}

struct Lease {
    client_id: String,
    paths: BTreeSet<String>,
    expires_at: Instant,
}

#[derive(Default)]
pub(super) struct AuthoringLeaseStore(BTreeMap<String, Lease>);

impl AuthoringLeaseStore {
    fn evict_expired(&mut self) {
        let now = Instant::now();
        self.0.retain(|_, lease| lease.expires_at > now);
    }

    pub(super) fn acquire(
        &mut self,
        state: &AuthoringEditorState,
        client_id: String,
        mut paths: Vec<String>,
        ttl_ms: u64,
    ) -> Result<Response, EditorIpcError> {
        if client_id.trim().is_empty()
            || !(1..=MAX_AUTHORING_LEASE_PATHS).contains(&paths.len())
            || paths.iter().any(|path| VfsPath::new(path).is_err())
        {
            return Err(EditorIpcError::new(
                EditorIpcErrorCode::InvalidRequest,
                format!(
                    "Expected a client ID and 1..={MAX_AUTHORING_LEASE_PATHS} portable project-relative paths"
                ),
            ));
        }
        paths.sort();
        paths.dedup();
        self.evict_expired();
        let mut conflicts = Vec::new();
        let mut keys = BTreeSet::new();
        for path in &paths {
            let key = path.to_lowercase();
            state.conflicts(path, &key, &mut conflicts);
            if self
                .0
                .values()
                .any(|lease| lease.client_id != client_id && lease.paths.contains(&key))
            {
                conflicts.push(AuthoringConflictWire {
                    path: path.clone(),
                    kind: Kind::ActiveWriteLease,
                    document_id: None,
                    detail: "Another client holds a write lease".into(),
                });
            }
            keys.insert(key);
        }
        if !conflicts.is_empty() {
            conflicts.sort_by(|a, b| {
                (&a.path, a.kind as u8, a.document_id, &a.detail).cmp(&(
                    &b.path,
                    b.kind as u8,
                    b.document_id,
                    &b.detail,
                ))
            });
            conflicts.dedup();
            return Ok(Response::AuthoringLeaseDenied { conflicts });
        }
        let expires_in_ms = ttl_ms.clamp(1, MAX_AUTHORING_LEASE_TTL_MS);
        let lease_id = try_uuid_v7()
            .map_err(|e| EditorIpcError::new(EditorIpcErrorCode::Internal, e.to_string()))?
            .to_string();
        self.0.insert(
            lease_id.clone(),
            Lease {
                client_id,
                paths: keys,
                expires_at: Instant::now() + Duration::from_millis(expires_in_ms),
            },
        );
        Ok(Response::AuthoringLeaseGranted {
            lease_id,
            expires_in_ms,
            paths,
        })
    }
    pub(super) fn release(&mut self, lease_id: String) -> Response {
        self.evict_expired();
        Response::AuthoringLeaseReleased {
            released: self.0.remove(&lease_id).is_some(),
            lease_id,
        }
    }
}
