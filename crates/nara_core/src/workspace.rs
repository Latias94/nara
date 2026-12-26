//! Single source of truth for Nara v1 project workspace layout (`.nara/{derived,local,run}/`).
//!
//! Separates hidden project workspace data into three strict lifecycle tiers:
//! - `.nara/derived/`: 100% deterministic, disposable outputs (`nara clean` default target).
//! - `.nara/local/`: user-local editor state, recovery autosaves, trash, and crash WALs
//!   (preserved by default `nara clean`).
//! - `.nara/run/`: transient runtime lockfiles, active session IPC, and temporary play staging.

use std::path::{Component, Path, PathBuf};

/// Canonical project workspace layout anchored at a project root directory.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ProjectWorkspaceLayout<'a> {
    root: &'a Path,
}

impl<'a> ProjectWorkspaceLayout<'a> {
    // ── Top-level project directories ───────────────────────────────────────────

    /// Hidden project workspace root directory name.
    pub const STATE_DIR: &'static str = ".nara";
    /// Default gitignored export distribution directory at the project root.
    pub const DIST_DIR: &'static str = "dist";

    // ── Three lifecycle tiers under `.nara/` ────────────────────────────────────

    /// Disposable deterministic outputs (`nara clean` default target).
    pub const DERIVED_DIR: &'static str = "derived";
    /// User-local editor settings, recovery, trash, and crash WALs.
    pub const LOCAL_DIR: &'static str = "local";
    /// Transient runtime lockfiles and active supervisor/MCP session state.
    pub const RUN_DIR: &'static str = "run";

    // ── `.nara/derived/` subdirectories & filenames ─────────────────────────────

    pub const IMPORT_CACHE_DIR: &'static str = "import-cache";
    pub const IMPORT_CACHE_GC_LOCK_FILE: &'static str = ".gc.lock";

    pub const COOK_DIR: &'static str = "cook";
    pub const GAME_ARCHIVE_FILE: &'static str = "game.npak";
    pub const ARCHIVE_RECEIPT_FILE: &'static str = "game.npak.receipt.json";
    pub const ASSET_BUILD_MANIFEST_FILE: &'static str = "assets.manifest";
    pub const PACKS_DIR: &'static str = "packs";
    pub const PSO_MANIFEST_FILE: &'static str = "pso_manifest.json";
    pub const PSO_MANIFEST_COOKED_FILE: &'static str = "pso_manifest.npso";
    pub const COOK_LOCK_FILE: &'static str = "cook.lock";
    pub const COOK_PENDING_FILE: &'static str = "cook-pending";

    pub const SCHEMA_DIR: &'static str = "schema";
    pub const AUTHORING_SCHEMA_FILE: &'static str = "authoring.json";

    pub const TOOLS_DIR: &'static str = "tools";
    pub const TOOL_DESCRIBE_FILE: &'static str = "describe.json";

    pub const REBUILD_DIR: &'static str = "rebuild";

    // ── `.nara/local/` subdirectories & filenames ───────────────────────────────

    pub const EDITOR_LAYOUT_FILE: &'static str = "editor-layout.json";
    pub const EDITOR_STATE_FILE: &'static str = "editor-state.ron";
    pub const AUTOSAVE_DIR: &'static str = "autosave";
    pub const TRASH_DIR: &'static str = "trash";
    pub const SAVE_JOURNAL_DIR: &'static str = "save-journal";
    pub const SAVE_JOURNAL_PENDING_FILE: &'static str = "pending.ron";
    pub const TX_DIR: &'static str = "tx";
    pub const TX_LOCK_FILE: &'static str = "tx.lock";

    // ── `.nara/run/` subdirectories & filenames ─────────────────────────────────

    pub const LOCKS_DIR: &'static str = "locks";
    pub const BAKE_LIGHTING_LOCK_FILE: &'static str = "bake-lighting.lock";
    pub const TOOLS_LOCK_FILE: &'static str = "tools.lock";

    pub const SESSION_DIR: &'static str = "session";
    pub const SESSION_LOCK_FILE: &'static str = "session.lock";
    pub const SESSION_CLIENT_LOCK_FILE: &'static str = "client.lock";
    pub const SESSION_STATE_FILE: &'static str = "state.json";
    pub const SESSION_REQUEST_FILE: &'static str = "request.json";
    pub const SESSION_REPLY_FILE: &'static str = "reply.json";
    pub const SESSION_EVENTS_FILE: &'static str = "events.jsonl";

    pub const MCP_PLAY_DIR_PREFIX: &'static str = "mcp-play-";

    // ── Portable project-relative paths ─────────────────────────────────────────

    pub const DERIVED_REL: &'static str = ".nara/derived";
    pub const LOCAL_REL: &'static str = ".nara/local";
    pub const RUN_REL: &'static str = ".nara/run";

    pub const IMPORT_CACHE_REL: &'static str = ".nara/derived/import-cache";
    pub const COOK_DIR_REL: &'static str = ".nara/derived/cook";
    pub const COOK_ARCHIVE_REL: &'static str = ".nara/derived/cook/game.npak";
    pub const COOK_PACKS_REL: &'static str = ".nara/derived/cook/packs";
    pub const SCHEMA_DIR_REL: &'static str = ".nara/derived/schema";
    pub const AUTHORING_SCHEMA_REL: &'static str = ".nara/derived/schema/authoring.json";
    pub const TOOLS_DIR_REL: &'static str = ".nara/derived/tools";
    pub const TOOL_DESCRIBE_REL: &'static str = ".nara/derived/tools/describe.json";
    pub const REBUILD_DIR_REL: &'static str = ".nara/derived/rebuild";

    pub const EDITOR_LAYOUT_REL: &'static str = ".nara/local/editor-layout.json";
    pub const EDITOR_STATE_REL: &'static str = ".nara/local/editor-state.ron";
    pub const AUTOSAVE_REL: &'static str = ".nara/local/autosave";
    pub const TRASH_REL: &'static str = ".nara/local/trash";
    pub const SAVE_JOURNAL_REL: &'static str = ".nara/local/save-journal";
    pub const TX_REL: &'static str = ".nara/local/tx";

    pub const LOCKS_REL: &'static str = ".nara/run/locks";
    pub const SESSION_REL: &'static str = ".nara/run/session";
    pub const SESSION_LOCK_REL: &'static str = ".nara/run/session/session.lock";
    pub const SESSION_EVENTS_REL: &'static str = ".nara/run/session/events.jsonl";

    // ── Component slices for confined `SafeDir` traversal ───────────────────────

    pub const DERIVED_COMPONENTS: &'static [&'static str] = &[Self::STATE_DIR, Self::DERIVED_DIR];
    pub const LOCAL_COMPONENTS: &'static [&'static str] = &[Self::STATE_DIR, Self::LOCAL_DIR];
    pub const RUN_COMPONENTS: &'static [&'static str] = &[Self::STATE_DIR, Self::RUN_DIR];

    pub const IMPORT_CACHE_COMPONENTS: &'static [&'static str] =
        &[Self::STATE_DIR, Self::DERIVED_DIR, Self::IMPORT_CACHE_DIR];
    pub const COOK_COMPONENTS: &'static [&'static str] =
        &[Self::STATE_DIR, Self::DERIVED_DIR, Self::COOK_DIR];
    pub const COOK_PACKS_COMPONENTS: &'static [&'static str] = &[
        Self::STATE_DIR,
        Self::DERIVED_DIR,
        Self::COOK_DIR,
        Self::PACKS_DIR,
    ];
    pub const SCHEMA_COMPONENTS: &'static [&'static str] =
        &[Self::STATE_DIR, Self::DERIVED_DIR, Self::SCHEMA_DIR];
    pub const TOOLS_COMPONENTS: &'static [&'static str] =
        &[Self::STATE_DIR, Self::DERIVED_DIR, Self::TOOLS_DIR];
    pub const REBUILD_COMPONENTS: &'static [&'static str] =
        &[Self::STATE_DIR, Self::DERIVED_DIR, Self::REBUILD_DIR];

    pub const AUTOSAVE_COMPONENTS: &'static [&'static str] =
        &[Self::STATE_DIR, Self::LOCAL_DIR, Self::AUTOSAVE_DIR];
    pub const TRASH_COMPONENTS: &'static [&'static str] =
        &[Self::STATE_DIR, Self::LOCAL_DIR, Self::TRASH_DIR];
    pub const SAVE_JOURNAL_COMPONENTS: &'static [&'static str] =
        &[Self::STATE_DIR, Self::LOCAL_DIR, Self::SAVE_JOURNAL_DIR];
    pub const TX_COMPONENTS: &'static [&'static str] =
        &[Self::STATE_DIR, Self::LOCAL_DIR, Self::TX_DIR];

    pub const LOCKS_COMPONENTS: &'static [&'static str] =
        &[Self::STATE_DIR, Self::RUN_DIR, Self::LOCKS_DIR];
    pub const SESSION_COMPONENTS: &'static [&'static str] =
        &[Self::STATE_DIR, Self::RUN_DIR, Self::SESSION_DIR];

    /// Constructs a workspace layout anchored at `root`.
    #[must_use]
    pub fn new(root: &'a Path) -> Self {
        Self { root }
    }

    /// Returns the anchored project root directory.
    #[must_use]
    pub const fn root(&self) -> &'a Path {
        self.root
    }

    /// Returns `<project>/.nara`.
    #[must_use]
    pub fn state_dir(&self) -> PathBuf {
        self.root.join(Self::STATE_DIR)
    }

    /// Returns `<project>/dist`.
    #[must_use]
    pub fn dist_dir(&self) -> PathBuf {
        self.root.join(Self::DIST_DIR)
    }

    /// Returns `<project>/dist/<target_or_preset>`.
    #[must_use]
    pub fn dist_target_dir(&self, target_or_preset: &str) -> PathBuf {
        self.dist_dir().join(target_or_preset)
    }

    // ── Tier 1: `.nara/derived/` ────────────────────────────────────────────────

    /// Returns `<project>/.nara/derived`.
    #[must_use]
    pub fn derived_dir(&self) -> PathBuf {
        self.state_dir().join(Self::DERIVED_DIR)
    }

    /// Returns `<project>/.nara/derived/import-cache`.
    #[must_use]
    pub fn import_cache_dir(&self) -> PathBuf {
        self.derived_dir().join(Self::IMPORT_CACHE_DIR)
    }

    /// Returns `<project>/.nara/derived/import-cache/.gc.lock`.
    #[must_use]
    pub fn import_cache_gc_lock(&self) -> PathBuf {
        self.import_cache_dir()
            .join(Self::IMPORT_CACHE_GC_LOCK_FILE)
    }

    /// Returns `<project>/.nara/derived/cook`.
    #[must_use]
    pub fn cook_dir(&self) -> PathBuf {
        self.derived_dir().join(Self::COOK_DIR)
    }

    /// Returns `<project>/.nara/derived/cook/game.npak`.
    #[must_use]
    pub fn cook_archive(&self) -> PathBuf {
        self.cook_dir().join(Self::GAME_ARCHIVE_FILE)
    }

    /// Returns `<project>/.nara/derived/cook/game.npak.receipt.json`.
    #[must_use]
    pub fn cook_receipt(&self) -> PathBuf {
        self.cook_dir().join(Self::ARCHIVE_RECEIPT_FILE)
    }

    /// Returns `<project>/.nara/derived/cook/assets.manifest`.
    #[must_use]
    pub fn cook_asset_manifest(&self) -> PathBuf {
        self.cook_dir().join(Self::ASSET_BUILD_MANIFEST_FILE)
    }

    /// Returns `<project>/.nara/derived/cook/packs`.
    #[must_use]
    pub fn cook_packs_dir(&self) -> PathBuf {
        self.cook_dir().join(Self::PACKS_DIR)
    }

    /// Returns `<project>/.nara/derived/cook/pso_manifest.json`.
    #[must_use]
    pub fn cook_pso_manifest_json(&self) -> PathBuf {
        self.cook_dir().join(Self::PSO_MANIFEST_FILE)
    }

    /// Returns `<project>/.nara/derived/cook/pso_manifest.npso`.
    #[must_use]
    pub fn cook_pso_manifest_cooked(&self) -> PathBuf {
        self.cook_dir().join(Self::PSO_MANIFEST_COOKED_FILE)
    }

    /// Returns `<project>/.nara/derived/cook/cook.lock`.
    #[must_use]
    pub fn cook_lock(&self) -> PathBuf {
        self.cook_dir().join(Self::COOK_LOCK_FILE)
    }

    /// Returns `<project>/.nara/derived/cook/cook-pending`.
    #[must_use]
    pub fn cook_pending(&self) -> PathBuf {
        self.cook_dir().join(Self::COOK_PENDING_FILE)
    }

    /// Returns `<project>/.nara/derived/schema`.
    #[must_use]
    pub fn schema_dir(&self) -> PathBuf {
        self.derived_dir().join(Self::SCHEMA_DIR)
    }

    /// Returns `<project>/.nara/derived/schema/authoring.json`.
    #[must_use]
    pub fn authoring_schema_cache(&self) -> PathBuf {
        self.schema_dir().join(Self::AUTHORING_SCHEMA_FILE)
    }

    /// Returns the filename `delivery-<hash>.json`.
    #[must_use]
    pub fn delivery_schema_file(hash: &str) -> String {
        format!("delivery-{hash}.json")
    }

    /// Returns the project-relative path `.nara/derived/schema/delivery-<hash>.json`.
    #[must_use]
    pub fn delivery_schema_rel(hash: &str) -> String {
        format!("{}/delivery-{hash}.json", Self::SCHEMA_DIR_REL)
    }

    /// Returns `<project>/.nara/derived/schema/delivery-<hash>.json`.
    #[must_use]
    pub fn delivery_schema_cache(&self, hash: &str) -> PathBuf {
        self.schema_dir().join(Self::delivery_schema_file(hash))
    }

    /// Returns `<project>/.nara/derived/tools`.
    #[must_use]
    pub fn tools_dir(&self) -> PathBuf {
        self.derived_dir().join(Self::TOOLS_DIR)
    }

    /// Returns `<project>/.nara/derived/tools/describe.json`.
    #[must_use]
    pub fn tool_describe_cache(&self) -> PathBuf {
        self.tools_dir().join(Self::TOOL_DESCRIBE_FILE)
    }

    /// Returns `<project>/.nara/derived/rebuild`.
    #[must_use]
    pub fn rebuild_dir(&self) -> PathBuf {
        self.derived_dir().join(Self::REBUILD_DIR)
    }

    /// Returns `<project>/.nara/derived/rebuild/gen-<generation>`.
    #[must_use]
    pub fn rebuild_generation_dir(&self, generation: u64) -> PathBuf {
        self.rebuild_dir().join(format!("gen-{generation}"))
    }

    // ── Tier 2: `.nara/local/` ──────────────────────────────────────────────────

    /// Returns `<project>/.nara/local`.
    #[must_use]
    pub fn local_dir(&self) -> PathBuf {
        self.state_dir().join(Self::LOCAL_DIR)
    }

    /// Returns `<project>/.nara/local/editor-layout.json`.
    #[must_use]
    pub fn editor_layout(&self) -> PathBuf {
        self.local_dir().join(Self::EDITOR_LAYOUT_FILE)
    }

    /// Returns `<project>/.nara/local/editor-state.ron`.
    #[must_use]
    pub fn editor_state(&self) -> PathBuf {
        self.local_dir().join(Self::EDITOR_STATE_FILE)
    }

    /// Returns `<project>/.nara/local/autosave`.
    #[must_use]
    pub fn autosave_dir(&self) -> PathBuf {
        self.local_dir().join(Self::AUTOSAVE_DIR)
    }

    /// Returns `<project>/.nara/local/trash`.
    #[must_use]
    pub fn trash_dir(&self) -> PathBuf {
        self.local_dir().join(Self::TRASH_DIR)
    }

    /// Returns `<project>/.nara/local/save-journal`.
    #[must_use]
    pub fn save_journal_dir(&self) -> PathBuf {
        self.local_dir().join(Self::SAVE_JOURNAL_DIR)
    }

    /// Returns `<project>/.nara/local/save-journal/pending.ron`.
    #[must_use]
    pub fn save_journal_pending(&self) -> PathBuf {
        self.save_journal_dir()
            .join(Self::SAVE_JOURNAL_PENDING_FILE)
    }

    /// Returns `<project>/.nara/local/tx`.
    #[must_use]
    pub fn tx_dir(&self) -> PathBuf {
        self.local_dir().join(Self::TX_DIR)
    }

    /// Returns `<project>/.nara/local/tx/tx.lock`.
    #[must_use]
    pub fn tx_lock(&self) -> PathBuf {
        self.tx_dir().join(Self::TX_LOCK_FILE)
    }

    // ── Tier 3: `.nara/run/` ────────────────────────────────────────────────────

    /// Returns `<project>/.nara/run`.
    #[must_use]
    pub fn run_dir(&self) -> PathBuf {
        self.state_dir().join(Self::RUN_DIR)
    }

    /// Returns `<project>/.nara/run/locks`.
    #[must_use]
    pub fn locks_dir(&self) -> PathBuf {
        self.run_dir().join(Self::LOCKS_DIR)
    }

    /// Returns the lockfile name `doc-<key:032x>.lock` for a document path key.
    #[must_use]
    pub fn document_lock_file(key: u128) -> String {
        format!("doc-{key:032x}.lock")
    }

    /// Returns `<project>/.nara/run/locks/doc-<key:032x>.lock`.
    #[must_use]
    pub fn document_lock(&self, key: u128) -> PathBuf {
        self.locks_dir().join(Self::document_lock_file(key))
    }

    /// Returns `<project>/.nara/run/locks/bake-lighting.lock`.
    #[must_use]
    pub fn bake_lighting_lock(&self) -> PathBuf {
        self.locks_dir().join(Self::BAKE_LIGHTING_LOCK_FILE)
    }

    /// Returns `<project>/.nara/run/locks/tools.lock`.
    #[must_use]
    pub fn tools_lock(&self) -> PathBuf {
        self.locks_dir().join(Self::TOOLS_LOCK_FILE)
    }

    /// Returns `<project>/.nara/run/session`.
    #[must_use]
    pub fn session_dir(&self) -> PathBuf {
        self.run_dir().join(Self::SESSION_DIR)
    }

    /// Returns `<project>/.nara/run/session/session.lock`.
    #[must_use]
    pub fn session_lock(&self) -> PathBuf {
        self.session_dir().join(Self::SESSION_LOCK_FILE)
    }

    /// Returns `<project>/.nara/run/session/client.lock`.
    #[must_use]
    pub fn session_client_lock(&self) -> PathBuf {
        self.session_dir().join(Self::SESSION_CLIENT_LOCK_FILE)
    }

    /// Returns `<project>/.nara/run/session/state.json`.
    #[must_use]
    pub fn session_state(&self) -> PathBuf {
        self.session_dir().join(Self::SESSION_STATE_FILE)
    }

    /// Returns `<project>/.nara/run/session/request.json`.
    #[must_use]
    pub fn session_request(&self) -> PathBuf {
        self.session_dir().join(Self::SESSION_REQUEST_FILE)
    }

    /// Returns `<project>/.nara/run/session/reply.json`.
    #[must_use]
    pub fn session_reply(&self) -> PathBuf {
        self.session_dir().join(Self::SESSION_REPLY_FILE)
    }

    /// Returns `<project>/.nara/run/session/events.jsonl`.
    #[must_use]
    pub fn session_events(&self) -> PathBuf {
        self.session_dir().join(Self::SESSION_EVENTS_FILE)
    }

    /// Returns `true` when `directory` ends with the canonical `.nara/derived/cook` state path.
    ///
    /// Used by runtime archive readers to distinguish a live project Cook output directory
    /// (which requires the shared `cook.lock` protocol) from a standalone exported bundle.
    #[must_use]
    pub fn is_cook_state_dir(directory: &Path) -> bool {
        let mut components = directory
            .components()
            .rev()
            .filter(|component| !matches!(component, Component::CurDir));
        let matches_normal = |component: Option<Component<'_>>, expected: &str| {
            matches!(
                component,
                Some(Component::Normal(name)) if name.eq_ignore_ascii_case(expected)
            )
        };
        matches_normal(components.next(), Self::COOK_DIR)
            && matches_normal(components.next(), Self::DERIVED_DIR)
            && matches_normal(components.next(), Self::STATE_DIR)
    }
}

#[cfg(all(feature = "native-fs", any(unix, windows)))]
impl crate::fs::SafeDir {
    /// Opens a non-empty sequence of child directory names relative to this handle, rejecting links.
    pub fn open_nested_dir(&self, components: &[&str]) -> std::io::Result<Self> {
        let Some((first, rest)) = components.split_first() else {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "expected at least one directory component",
            ));
        };
        let mut current = self.open_dir(first)?;
        for component in rest {
            current = current.open_dir(component)?;
        }
        Ok(current)
    }

    /// Opens or creates a non-empty sequence of private child directories, rejecting links.
    pub fn ensure_nested_dir(&self, components: &[&str]) -> std::io::Result<Self> {
        let Some((first, rest)) = components.split_first() else {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "expected at least one directory component",
            ));
        };
        let mut current = self.ensure_dir(first)?;
        for component in rest {
            current = current.ensure_dir(component)?;
        }
        Ok(current)
    }

    /// Opens or creates a non-empty sequence of crash-durable private child directories,
    /// rejecting links.
    pub fn ensure_durable_nested_dir(&self, components: &[&str]) -> std::io::Result<Self> {
        let Some((first, rest)) = components.split_first() else {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "expected at least one directory component",
            ));
        };
        let mut current = self.ensure_durable_dir(first)?;
        for component in rest {
            current = current.ensure_durable_dir(component)?;
        }
        Ok(current)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn canonical_three_tier_paths_match_layout_contract() {
        let root = Path::new("project");
        let layout = ProjectWorkspaceLayout::new(root);

        assert_eq!(layout.state_dir(), root.join(".nara"));
        assert_eq!(layout.dist_target_dir("web"), root.join("dist/web"));

        assert_eq!(
            layout.import_cache_dir(),
            root.join(".nara/derived/import-cache")
        );
        assert_eq!(
            layout.cook_archive(),
            root.join(".nara/derived/cook/game.npak")
        );
        assert_eq!(
            layout.cook_packs_dir(),
            root.join(".nara/derived/cook/packs")
        );
        assert_eq!(
            layout.authoring_schema_cache(),
            root.join(".nara/derived/schema/authoring.json")
        );
        assert_eq!(
            layout.delivery_schema_cache("abc123"),
            root.join(".nara/derived/schema/delivery-abc123.json")
        );
        assert_eq!(
            ProjectWorkspaceLayout::delivery_schema_rel("abc123"),
            ".nara/derived/schema/delivery-abc123.json"
        );
        assert_eq!(
            layout.tool_describe_cache(),
            root.join(".nara/derived/tools/describe.json")
        );
        assert_eq!(
            layout.rebuild_generation_dir(7),
            root.join(".nara/derived/rebuild/gen-7")
        );

        assert_eq!(
            layout.editor_layout(),
            root.join(".nara/local/editor-layout.json")
        );
        assert_eq!(
            layout.editor_state(),
            root.join(".nara/local/editor-state.ron")
        );
        assert_eq!(layout.autosave_dir(), root.join(".nara/local/autosave"));
        assert_eq!(layout.trash_dir(), root.join(".nara/local/trash"));
        assert_eq!(
            layout.save_journal_pending(),
            root.join(".nara/local/save-journal/pending.ron")
        );
        assert_eq!(layout.tx_lock(), root.join(".nara/local/tx/tx.lock"));

        assert_eq!(
            layout.document_lock(0x12ab),
            root.join(".nara/run/locks/doc-000000000000000000000000000012ab.lock")
        );
        assert_eq!(
            layout.bake_lighting_lock(),
            root.join(".nara/run/locks/bake-lighting.lock")
        );
        assert_eq!(layout.tools_lock(), root.join(".nara/run/locks/tools.lock"));
        assert_eq!(
            layout.session_events(),
            root.join(".nara/run/session/events.jsonl")
        );
    }

    #[test]
    fn cook_state_dir_detection_matches_only_canonical_cook_tier() {
        assert!(ProjectWorkspaceLayout::is_cook_state_dir(Path::new(
            ".nara/derived/cook"
        )));
        assert!(ProjectWorkspaceLayout::is_cook_state_dir(Path::new(
            "/workspace/game/.nara/derived/cook"
        )));
        assert!(ProjectWorkspaceLayout::is_cook_state_dir(Path::new(
            ".NARA/Derived/Cook/."
        )));
        assert!(!ProjectWorkspaceLayout::is_cook_state_dir(Path::new(
            ".nara"
        )));
        assert!(!ProjectWorkspaceLayout::is_cook_state_dir(Path::new(
            "dist/host"
        )));
        assert!(!ProjectWorkspaceLayout::is_cook_state_dir(Path::new(
            "derived/cook"
        )));
    }

    #[cfg(all(feature = "native-fs", any(unix, windows)))]
    #[test]
    fn safe_dir_nested_helpers_create_and_reopen_tiers() {
        let temp = tempfile::tempdir().unwrap();
        let root = crate::fs::SafeDir::open_root(temp.path()).unwrap();
        assert!(root.open_nested_dir(&[]).is_err());

        let cook = root
            .ensure_durable_nested_dir(ProjectWorkspaceLayout::COOK_COMPONENTS)
            .unwrap();
        let reopened = root
            .open_nested_dir(ProjectWorkspaceLayout::COOK_COMPONENTS)
            .unwrap();
        assert!(cook.is_same_directory(&reopened).unwrap());
        assert!(ProjectWorkspaceLayout::new(temp.path()).cook_dir().is_dir());
    }
}
