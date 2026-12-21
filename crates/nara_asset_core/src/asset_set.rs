use crate::{AssetDependencyEdge, AssetDependencyKind, AssetId, AssetProductRef, NpakEntryKind};
use AssetDependencyImportance::OptionalDeferred;
use AssetSetBlockingReason as Reason;
use std::collections::{BTreeMap, BTreeSet, HashMap};
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum AssetDependencyImportance {
    #[default]
    Required,
    OptionalDeferred,
    Ignored,
}

/// Source-specific rules take precedence over dependency kind, then entry kind.
/// By default even weak links are required. Roots are always required.
#[derive(Clone, Debug, Default)]
pub struct AssetSetDependencyFilter {
    pub assets: BTreeMap<AssetId, AssetDependencyImportance>,
    pub dependency_kinds: BTreeMap<AssetDependencyKind, AssetDependencyImportance>,
    pub entry_kinds: HashMap<NpakEntryKind, AssetDependencyImportance>,
}

impl AssetSetDependencyFilter {
    pub fn classify(&self, edge: &AssetDependencyEdge) -> AssetDependencyImportance {
        let entry_kind = edge
            .expected_kind
            .and_then(|kind| self.entry_kinds.get(&kind));
        self.assets
            .get(&edge.target.source_id())
            .or_else(|| self.dependency_kinds.get(&edge.kind))
            .or(entry_kind)
            .copied()
            .unwrap_or_default()
    }
}

#[derive(Clone, Debug, Default)]
#[must_use]
pub struct AssetSetRequest {
    pub roots: Vec<AssetProductRef>,
    pub dependency_filter: AssetSetDependencyFilter,
    pub expected_kinds: BTreeMap<AssetProductRef, NpakEntryKind>,
    /// When specified, only this AssetServer mount may publish a generation.
    pub source_generation: Option<u64>,
}

impl AssetSetRequest {
    pub fn from_sources(roots: impl IntoIterator<Item = AssetId>) -> Self {
        Self::from_products(roots.into_iter().map(AssetProductRef::primary))
    }

    pub fn from_products(roots: impl IntoIterator<Item = AssetProductRef>) -> Self {
        let roots: BTreeSet<_> = roots.into_iter().collect();
        Self {
            roots: roots.into_iter().collect(),
            ..Self::default()
        }
    }

    pub fn with_filter(mut self, filter: AssetSetDependencyFilter) -> Self {
        self.dependency_filter = filter;
        self
    }

    pub fn with_optional_asset(mut self, id: AssetId) -> Self {
        self.dependency_filter.assets.insert(id, OptionalDeferred);
        self
    }

    pub fn with_optional_dependency_kind(mut self, kind: AssetDependencyKind) -> Self {
        self.dependency_filter
            .dependency_kinds
            .insert(kind, OptionalDeferred);
        self
    }

    pub fn with_optional_entry_kind(mut self, kind: NpakEntryKind) -> Self {
        self.dependency_filter
            .entry_kinds
            .insert(kind, OptionalDeferred);
        self
    }

    pub fn with_expected_kind(mut self, id: AssetProductRef, kind: NpakEntryKind) -> Self {
        self.expected_kinds.insert(id, kind);
        self
    }

    pub fn with_source_generation(mut self, generation: impl Into<Option<u64>>) -> Self {
        self.source_generation = generation.into();
        self
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AssetSetBlockingReason {
    Pending,
    MissingSegment {
        segment_id: Option<String>,
    },
    Failed {
        message: String,
    },
    ConflictingKinds {
        first: NpakEntryKind,
        second: NpakEntryKind,
    },
    KindMismatch {
        expected: NpakEntryKind,
        actual: NpakEntryKind,
    },
    MissingProduct,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AssetSetBlockingPath {
    pub chain: Vec<AssetProductRef>,
    pub reason: AssetSetBlockingReason,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum AssetSetAttempt {
    Ready {
        revision: u64,
    },
    #[default]
    Pending,
    Failed,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AssetSetStatus {
    pub usable_revision: Option<u64>,
    pub latest_attempt: AssetSetAttempt,
    blocking_paths: Vec<AssetSetBlockingPath>,
    pending: Vec<AssetProductRef>,
    failed: Vec<AssetProductRef>,
    pub optional_missing: Vec<AssetProductRef>,
    pub stale: bool,
}

impl AssetSetStatus {
    pub fn pending_products(&self) -> &[AssetProductRef] {
        &self.pending
    }

    pub fn failed_products(&self) -> &[AssetProductRef] {
        &self.failed
    }

    pub fn blocking_paths(&self) -> &[AssetSetBlockingPath] {
        &self.blocking_paths
    }

    pub fn pending_sources(&self) -> Vec<AssetId> {
        let mut sources: Vec<_> = self.pending.iter().map(|p| p.source_id()).collect();
        sources.dedup();
        sources
    }

    pub fn is_usable(&self) -> bool {
        self.usable_revision.is_some()
    }

    pub fn is_up_to_date(&self) -> bool {
        matches!(self.latest_attempt, AssetSetAttempt::Ready { .. })
    }

    pub fn block(&mut self, chain: Vec<AssetProductRef>, reason: AssetSetBlockingReason) {
        let id = *chain.last().expect("a blocking path includes its root");
        match &reason {
            Reason::Pending | Reason::MissingSegment { .. } => self.pending.push(id),
            _ => self.failed.push(id),
        }
        self.blocking_paths
            .push(AssetSetBlockingPath { chain, reason });
    }
}
