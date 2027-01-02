//! Retained Fret documents and their host-owned surface state.

use std::sync::Arc;

use fret_base::BaseRuntime;
use fret_core::{
    FrameClockSample, NodeId, UiTree,
    paint::PaintCache,
    text::{Blob, TextLayoutCache},
};
use fret_data::{
    DataStore,
    frame::SurfaceFrameInput,
    runtime::{FretBundle, MountedBundle},
};
use fret_render::DrawList;

use crate::{FretHostBindings, mounted_asset::UiResources};

#[cfg(feature = "wgpu")]
mod atlas;
mod frame;
mod input;
mod language;
pub use language::{UiLanguageProfile, UiLocaleError, UiTextDirection};
mod mounting;
mod snapshot;

#[cfg(feature = "wgpu")]
pub(crate) use atlas::AtlasRegions;
#[cfg(feature = "wgpu")]
pub(crate) use mounting::material_path;
#[cfg(test)]
pub(crate) use snapshot::CANDIDATE_CONSTRUCTIONS;

use input::DocumentInputHandler;

#[derive(Debug, Clone)]
pub(crate) struct BundleProgram {
    pub(crate) image: FretBundle,
    pub(crate) bindings: Arc<FretHostBindings>,
    pub(crate) internal_row_entries: Arc<[String]>,
}

#[derive(Debug)]
enum DocumentMount {
    Bundle {
        program: BundleProgram,
        mount: Box<MountedBundle>,
    },
    #[cfg(any(feature = "fret-source", feature = "fret-authoring"))]
    Source(Box<MountedBundle>),
}

impl DocumentMount {
    fn mounted_mut(&mut self) -> &mut MountedBundle {
        match self {
            Self::Bundle { mount, .. } => mount,
            #[cfg(any(feature = "fret-source", feature = "fret-authoring"))]
            Self::Source(mount) => mount,
        }
    }

    fn root(&self) -> NodeId {
        match self {
            Self::Bundle { mount, .. } => mount.root(),
            #[cfg(any(feature = "fret-source", feature = "fret-authoring"))]
            Self::Source(mount) => mount.root(),
        }
    }
}

/// A retained Fret template with its data, interaction state, and reusable paint commands.
///
/// Shipping profiles mount compiled `.fretb` images or cooked UI assets. Source editing with
/// `UiDocument::new` and `patch` requires `fret-source` (`nara/ui-source`).
#[derive(Debug)]
pub struct UiDocument {
    pub(crate) inner: Box<UiDocumentInner>,
}

#[derive(Debug)]
pub(crate) struct UiDocumentInner {
    pub(crate) observation: crate::causality::DocumentObservation,
    pub(crate) collections: crate::collection::CollectionRegistry,
    contract_revision: u64,
    tree: Box<UiTree>,
    data: Box<DataStore>,
    controls: Box<BaseRuntime>,
    mount: Option<DocumentMount>,
    template: Box<str>,
    text: TextLayoutCache,
    paint: PaintCache,
    draw_list: DrawList,
    scratch_draw_list: DrawList,
    scratch_synced: bool,
    draw_fingerprint: u64,
    prepared: Option<SurfaceFrameInput>,
    clock: FrameClockSample,
    #[cfg(feature = "wgpu")]
    consumed_extraction: Option<nara_render_core::RenderPresentationStamp>,
    prepared_revision: u64,
    layout_revision: u64,
    prepared_inputs: (u64, u64),
    resources: Arc<UiResources>,
    installed_faces: std::collections::HashSet<crate::FontFaceId>,
    registered_fonts: Vec<(crate::FontFaceId, u32, Blob<u8>)>,
    language: Option<UiLanguageProfile>,
    input_handler: Option<DocumentInputHandler>,
    #[cfg(feature = "debug-hud")]
    inspection: Option<crate::debug_hud::InspectionObservation>,
    #[cfg(feature = "wgpu")]
    atlas_regions: AtlasRegions,
    #[cfg(feature = "wgpu")]
    atlas_scratch: atlas::AtlasScratch,
    #[cfg(feature = "wgpu")]
    sprite_resources: std::collections::HashMap<NodeId, atlas::SpriteAtlasBinding>,
}

impl UiDocumentInner {
    fn mount(&self) -> &DocumentMount {
        self.mount.as_ref().expect("live document mount")
    }
}

impl Drop for UiDocumentInner {
    fn drop(&mut self) {
        match self.mount.take() {
            Some(DocumentMount::Bundle { mount, .. }) => {
                let _ = self
                    .controls
                    .unmount_bundle(&mut self.tree, &mut self.data, *mount);
            }
            #[cfg(any(feature = "fret-source", feature = "fret-authoring"))]
            Some(DocumentMount::Source(mut mount)) => {
                self.controls
                    .unmount(&mut self.tree, &mut self.data, &mut mount);
            }
            None => {}
        }
    }
}

impl UiDocument {
    pub(crate) fn focus_tree(&mut self) -> &mut UiTree {
        &mut self.inner.tree
    }
    pub fn root(&self) -> NodeId {
        self.inner.mount().root()
    }

    pub fn data(&self) -> &DataStore {
        &self.inner.data
    }

    pub fn data_mut(&mut self) -> &mut DataStore {
        &mut self.inner.data
    }

    /// Borrows the live tree for queries such as [`UiTree::ime_query`] after preparation.
    pub fn tree(&self) -> &UiTree {
        &self.inner.tree
    }

    #[cfg(feature = "debug-hud")]
    pub(crate) fn inspection(&mut self) -> &mut crate::debug_hud::InspectionObservation {
        let root = self.root();
        self.inner.inspection.get_or_insert_with(|| {
            crate::debug_hud::InspectionObservation::attach(&mut self.inner.tree, root)
        })
    }

    #[cfg(feature = "debug-hud")]
    pub(crate) fn clear_inspection(&mut self) {
        if let Some(inspection) = self.inner.inspection.take() {
            inspection.detach(&mut self.inner.tree);
        }
    }
}

#[cfg(all(test, any(feature = "fret-source", feature = "fret-authoring")))]
#[path = "../../tests/unit/document.rs"]
mod tests;

#[cfg(test)]
#[path = "../../tests/unit/dialogue_presentation.rs"]
mod dialogue_presentation;
#[cfg(test)]
#[path = "../../tests/unit/document_fonts.rs"]
mod font_tests;
#[cfg(test)]
#[path = "../../tests/unit/prompt_inline.rs"]
mod prompt_inline;
