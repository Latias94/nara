//! Scope boundaries, report grouping and coordination rules for each tier.
use super::*;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Kind {
    State,
    Derived,
    Cache,
    Cook,
    Tools,
    Rebuild,
    Leased,
    Run,
    Locks,
    Session,
    Local,
    Trash,
    Journal,
    Transaction,
    Contents,
    OsCache(OsCacheKind),
}

pub(super) struct Directory {
    pub kind: Kind,
    pub path: PathBuf,
    pub display: String,
    pub scope: &'static str,
    pub group: String,
}

impl Directory {
    pub fn root(path: PathBuf, display: String, scope: &'static str, kind: Kind) -> Self {
        Self {
            kind,
            path,
            group: display.clone(),
            display,
            scope,
        }
    }

    pub fn child(&self, name: &str) -> Self {
        use Kind::*;
        let (scope, kind) = match (self.kind, name) {
            (State, Layout::DERIVED_DIR) => ("derived", Derived),
            (State, Layout::RUN_DIR) => ("run", Run),
            (State, Layout::LOCAL_DIR) => ("local", Local),
            (Derived, Layout::IMPORT_CACHE_DIR) => ("cache", Cache),
            (Derived, Layout::COOK_DIR) => ("cook", Cook),
            (Derived, Layout::TOOLS_DIR) => ("tools", Tools),
            (Derived, Layout::SCHEMA_DIR) => ("schema", Contents),
            (Derived, Layout::REBUILD_DIR) => ("rebuild", Rebuild),
            (Rebuild, _) => ("rebuild", Leased),
            (Run, Layout::LOCKS_DIR) => ("run", Locks),
            (Run, Layout::SESSION_DIR) => ("run", Session),
            (Run, n) if n.starts_with(Layout::MCP_PLAY_DIR_PREFIX) => ("run", Leased),
            (Local, Layout::TRASH_DIR) => ("trash", Trash),
            (Local, Layout::SAVE_JOURNAL_DIR) => ("local", Journal),
            (Local, Layout::TX_DIR) => ("local", Transaction),
            _ => (self.scope, Contents),
        };
        let display = format!("{}/{name}", self.display);
        let group = if matches!(self.kind, State | Local | Run) || self.scope != scope {
            display.clone()
        } else {
            self.group.clone()
        };
        Self {
            kind,
            path: self.path.join(name),
            display,
            scope,
            group,
        }
    }

    pub fn coordinated_payload(&self) -> bool {
        matches!(
            self.kind,
            Kind::Cache
                | Kind::Cook
                | Kind::Journal
                | Kind::Transaction
                | Kind::Session
                | Kind::OsCache(OsCacheKind::SharedNic1)
        )
    }

    pub fn stable_lock(&self, name: &str) -> bool {
        match self.kind {
            Kind::Cache | Kind::OsCache(OsCacheKind::SharedNic1) => {
                name.eq_ignore_ascii_case(Layout::IMPORT_CACHE_GC_LOCK_FILE)
            }
            Kind::Cook => name.eq_ignore_ascii_case(Layout::COOK_LOCK_FILE),
            Kind::Journal => name.eq_ignore_ascii_case("transaction.lock"),
            Kind::Transaction => name.eq_ignore_ascii_case(Layout::TX_LOCK_FILE),
            Kind::Session | Kind::Locks => name
                .get(name.len().saturating_sub(5)..)
                .is_some_and(|ext| ext.eq_ignore_ascii_case(".lock")),
            Kind::Local => name.eq_ignore_ascii_case("trash.lock"),
            _ => false,
        }
    }

    // Never let a differently cased alias fall through to unguarded recursive cleanup.
    pub fn reserved_alias(&self, name: &str) -> bool {
        let reserved: &[&str] = match self.kind {
            Kind::Derived => &[
                Layout::IMPORT_CACHE_DIR,
                Layout::COOK_DIR,
                Layout::TOOLS_DIR,
                Layout::REBUILD_DIR,
                Layout::SCHEMA_DIR,
            ],
            Kind::Run => &[Layout::LOCKS_DIR, Layout::SESSION_DIR],
            Kind::Local => &[Layout::TRASH_DIR, Layout::SAVE_JOURNAL_DIR, Layout::TX_DIR],
            Kind::Leased => &[".active"],
            _ => &[],
        };
        reserved
            .iter()
            .any(|&n| n != name && n.eq_ignore_ascii_case(name))
            || (self.kind == Kind::Run
                && !name.starts_with(Layout::MCP_PLAY_DIR_PREFIX)
                && name
                    .to_ascii_lowercase()
                    .starts_with(Layout::MCP_PLAY_DIR_PREFIX))
    }
}
