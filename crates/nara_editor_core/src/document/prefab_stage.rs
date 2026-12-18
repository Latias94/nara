use nara_core::{AssetId, DocumentId};
use nara_scene::authoring::{PrefabInstance, prefab::PrefabVariant};
use thiserror::Error;

/// The maximum number of isolated prefab stages that may be nested in one editor navigation.
pub const MAX_PREFAB_STAGE_DEPTH: usize = 16;

/// A compact description of the sparse edits carried by a prefab variant.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PrefabVariantSummary {
    pub base_prefab: AssetId,
    pub override_count: usize,
    pub added_children: usize,
    pub removed_children: usize,
}

impl From<&PrefabVariant> for PrefabVariantSummary {
    fn from(variant: &PrefabVariant) -> Self {
        Self {
            base_prefab: variant.base_prefab,
            override_count: variant.overrides.len(),
            added_children: variant.added_children.len(),
            removed_children: variant.removed_children.len(),
        }
    }
}

/// One visible entry in the isolated prefab-stage breadcrumb strip.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrefabStageBreadcrumb {
    pub label: String,
    pub document: DocumentId,
    pub asset: Option<AssetId>,
    pub variant: Option<PrefabVariantSummary>,
}

#[derive(Debug, Error, Clone, Copy, PartialEq, Eq)]
pub enum PrefabStageError {
    #[error("prefab stage depth exceeds {MAX_PREFAB_STAGE_DEPTH} levels")]
    DepthExceeded,
    #[error("prefab stage navigation would create an inheritance cycle through {0}")]
    InheritanceCycle(AssetId),
    #[error("the prefab stage has no breadcrumb at index {0}")]
    MissingBreadcrumb(usize),
}

/// UI-independent navigation state for isolated scene and prefab editing.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PrefabStageStack {
    entries: Vec<PrefabStageBreadcrumb>,
}

impl PrefabStageStack {
    #[must_use]
    pub fn new(document: DocumentId, label: impl Into<String>) -> Self {
        Self {
            entries: vec![PrefabStageBreadcrumb {
                label: label.into(),
                document,
                asset: None,
                variant: None,
            }],
        }
    }

    #[must_use]
    pub fn breadcrumbs(&self) -> &[PrefabStageBreadcrumb] {
        &self.entries
    }

    #[must_use]
    pub fn active(&self) -> Option<&PrefabStageBreadcrumb> {
        self.entries.last()
    }

    #[must_use]
    pub fn is_isolated(&self) -> bool {
        self.entries.len() > 1
    }

    /// Enters a prefab referenced by a selected scene instance.
    pub fn enter_instance(
        &mut self,
        document: DocumentId,
        label: impl Into<String>,
        instance: &PrefabInstance,
        variant: Option<&PrefabVariant>,
    ) -> Result<(), PrefabStageError> {
        self.enter(document, label, instance.asset, variant)
    }

    /// Enters a prefab or one of its variant layers after the caller has loaded its document.
    pub fn enter(
        &mut self,
        document: DocumentId,
        label: impl Into<String>,
        asset: AssetId,
        variant: Option<&PrefabVariant>,
    ) -> Result<(), PrefabStageError> {
        if self.entries.len() == MAX_PREFAB_STAGE_DEPTH {
            return Err(PrefabStageError::DepthExceeded);
        }
        if self.entries.iter().any(|entry| entry.asset == Some(asset)) {
            return Err(PrefabStageError::InheritanceCycle(asset));
        }
        self.entries.push(PrefabStageBreadcrumb {
            label: label.into(),
            document,
            asset: Some(asset),
            variant: variant.map(Into::into),
        });
        Ok(())
    }

    /// Returns to an ancestor breadcrumb and discards all deeper stage entries.
    pub fn jump_to(&mut self, index: usize) -> Result<(), PrefabStageError> {
        if index >= self.entries.len() {
            return Err(PrefabStageError::MissingBreadcrumb(index));
        }
        self.entries.truncate(index + 1);
        Ok(())
    }

    /// Leaves the active isolated stage and returns the parent scene or variant.
    pub fn exit(&mut self) -> bool {
        if self.entries.len() <= 1 {
            return false;
        }
        self.entries.pop();
        true
    }
}
