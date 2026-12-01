use std::{mem, sync::Arc};

use fret_core::{
    DirtyFlags, InputEvent, InputResponse, NodeId, NodeStyle, PointerButton, PointerEvents,
    PointerId, UiAction, UiCue, UiTree,
    layout::{AvailableSpace, EdgeInsets, Length, SafeEdge, Size, ViewportMetrics, layout_tree},
    paint::extract_draw_list,
    text::{Blob, GenericFamily, TextLayoutCache},
};
use fret_data::{
    BlueprintError, DataStore, UiBlueprint,
    patch::{MountedBlueprint, mount_blueprint, patch_blueprint},
};
use fret_render::DrawList;
#[cfg(feature = "wgpu")]
use fret_render::{DrawCmd, NineSliceInsets, TextureId, UvRect};
#[cfg(feature = "wgpu")]
use fret_wgpu::atlas::FontSource;
#[cfg(feature = "wgpu")]
use std::collections::HashMap;

const FIRA_SANS: &[u8] = include_bytes!("../assets/FiraSans-Regular.ttf");

use crate::mounted_asset::UiResources;

type InputHandler = fn(&mut UiTree, &mut DataStore, NodeId, InputEvent) -> InputResponse;

#[cfg(feature = "wgpu")]
pub(crate) type AtlasRegions = HashMap<TextureId, (TextureId, nara_asset::fret::FretAtlasSprite)>;

/// A retained Fret template with its data, interaction state, and reusable paint commands.
#[derive(Debug)]
pub struct UiDocument {
    tree: UiTree,
    data: DataStore,
    mounted: MountedBlueprint,
    text: TextLayoutCache,
    draw_list: DrawList,
    scratch_draw_list: DrawList,
    prepared: Option<(ViewportMetrics, f32, u64)>,
    #[cfg(feature = "wgpu")]
    prepared_revision: u64,
    resources: Arc<UiResources>,
    registered_fonts: Vec<Blob<u8>>,
    font_epoch: u64,
    input_handler: Option<InputHandler>,
    #[cfg(feature = "wgpu")]
    atlas_regions: AtlasRegions,
}

impl UiDocument {
    /// Mounts a named template and sets up the bundled sans-serif font.
    pub fn new(blueprint: UiBlueprint, template: &str) -> Result<Self, BlueprintError> {
        let mut tree = UiTree::new();
        let mut data = DataStore::new();
        let mounted = mount_blueprint(&mut tree, &mut data, blueprint, template, None)?;
        tree.set_style(
            mounted.root(),
            NodeStyle {
                pointer_events: PointerEvents::BoxNone,
                padding: EdgeInsets {
                    left: Some(Length::SafeInset(SafeEdge::Left, 0.0)),
                    top: Length::SafeInset(SafeEdge::Top, 0.0),
                    right: Some(Length::SafeInset(SafeEdge::Right, 0.0)),
                    bottom: Length::SafeInset(SafeEdge::Bottom, 0.0),
                    ..EdgeInsets::ZERO
                },
                ..NodeStyle::default()
            },
        )
        .map_err(|error| BlueprintError {
            span: Default::default(),
            message: error.to_string(),
        })?;

        let mut text = TextLayoutCache::new();
        let fonts = text.font_collection_mut();
        let families = fonts.register_fonts(Blob::new(Arc::new(FIRA_SANS)), None);
        fonts.set_generic_families(
            GenericFamily::SansSerif,
            families.into_iter().map(|(id, _)| id),
        );

        Ok(Self {
            tree,
            data,
            mounted,
            text,
            draw_list: DrawList::new(),
            scratch_draw_list: DrawList::new(),
            prepared: None,
            #[cfg(feature = "wgpu")]
            prepared_revision: 0,
            resources: Arc::default(),
            registered_fonts: Vec::new(),
            font_epoch: 0,
            input_handler: None,
            #[cfg(feature = "wgpu")]
            atlas_regions: AtlasRegions::new(),
        })
    }

    /// Applies a validated blueprint in place, retaining state for surviving node identities.
    pub fn patch(&mut self, blueprint: UiBlueprint) -> Result<(), BlueprintError> {
        patch_blueprint(&mut self.tree, &mut self.data, &mut self.mounted, blueprint)
    }

    pub fn data(&self) -> &DataStore {
        &self.data
    }

    pub fn data_mut(&mut self) -> &mut DataStore {
        &mut self.data
    }

    /// Borrows the live tree for queries such as [`UiTree::ime_query`] after preparation.
    pub fn tree(&self) -> &UiTree {
        &self.tree
    }

    /// Requests keyboard focus for a node in this document.
    pub fn set_focus(&mut self, node: Option<NodeId>) {
        self.tree.set_focus(node);
    }

    #[cfg(feature = "wgpu")]
    pub(crate) fn set_input_seat(&mut self, seat: nara_input::InputSeatId) {
        self.tree.set_input_seat(seat.get());
    }

    /// Registers a validated game font as a sans-serif fallback or named family.
    pub fn register_font_face(&mut self, font: &crate::FontFace) {
        self.register_font(Blob::new(font.shared_bytes()));
    }

    pub(crate) fn replace_resources(&mut self, resources: Arc<UiResources>) {
        if self.resources.fonts != resources.fonts {
            self.text = TextLayoutCache::new();
            let fonts = self.text.font_collection_mut();
            let families = fonts.register_fonts(Blob::new(Arc::new(FIRA_SANS)), None);
            fonts.set_generic_families(
                GenericFamily::SansSerif,
                families.into_iter().map(|(id, _)| id),
            );
            let extra = self.registered_fonts.iter().cloned().chain(
                resources
                    .fonts
                    .values()
                    .map(|font| Blob::new(font.shared_bytes())),
            );
            for font in extra {
                let families = fonts.register_fonts(font, None);
                fonts.append_generic_families(
                    GenericFamily::SansSerif,
                    families.into_iter().map(|(id, _)| id),
                );
            }
            self.invalidate_text_layout();
            self.font_epoch = self.font_epoch.wrapping_add(1);
        }
        self.resources = resources;
    }

    pub(crate) fn resources(&self) -> &Arc<UiResources> {
        &self.resources
    }

    #[cfg(feature = "wgpu")]
    pub(crate) const fn font_epoch(&self) -> u64 {
        self.font_epoch
    }

    #[cfg(feature = "wgpu")]
    pub(crate) fn set_atlas_regions(&mut self, regions: AtlasRegions) {
        if regions != self.atlas_regions {
            self.atlas_regions = regions;
            self.prepared = None;
        }
    }

    /// Binds an in-memory image using the URI written in the document's `texture` property.
    pub fn set_image(&mut self, uri: impl Into<String>, image: nara_asset::image::ImageAsset) {
        Arc::make_mut(&mut self.resources)
            .images
            .insert(uri.into(), Arc::new(image));
    }

    pub fn root(&self) -> NodeId {
        self.mounted.root()
    }

    /// Registers font faces by name and appends their families to the sans-serif fallbacks.
    pub fn register_font(&mut self, font: Blob<u8>) {
        let fonts = self.text.font_collection_mut();
        self.registered_fonts.push(font.clone());
        let families = fonts.register_fonts(font, None);
        fonts.append_generic_families(
            GenericFamily::SansSerif,
            families.into_iter().map(|(id, _)| id),
        );
    }

    /// Flushes bindings, advances active motion, and prepares paint for a logical viewport.
    /// `scale` is the number of physical pixels per logical pixel.
    pub fn prepare(
        &mut self,
        metrics: ViewportMetrics,
        scale: f32,
        elapsed_seconds: f32,
    ) -> Result<(), BlueprintError> {
        self.mounted.flush(&mut self.tree, &mut self.data)?;
        let delta = self.mounted.take_delta();
        for node in delta.removed {
            self.text.remove(node);
        }
        for node in delta.props_changed {
            if self
                .tree
                .kind(node)
                .is_some_and(|kind| kind.text_content().is_none())
            {
                self.text.remove(node);
            }
        }
        if self.tree.has_active_animations() {
            self.tree.tick_animations(elapsed_seconds);
        }

        let font_revision = self.text.font_db_rev();
        if self
            .prepared
            .is_some_and(|(_, old_scale, old_font_revision)| {
                old_scale != scale || old_font_revision != font_revision
            })
        {
            self.invalidate_text_layout();
        }
        let inputs = (metrics, scale, font_revision);
        if self.prepared != Some(inputs) || self.tree.has_dirty_visuals() {
            let root = self.root();
            layout_tree(
                &mut self.tree,
                metrics,
                |node, kind, style, known, available| {
                    let Some(content) = kind.text_content() else {
                        return Size::ZERO;
                    };
                    let width = known
                        .width
                        .map_or(available.width, AvailableSpace::Definite);
                    let (width, height) = self
                        .text
                        .measure_intrinsic(node, content, style, width, scale);
                    Size { width, height }
                },
            );
            extract_draw_list(
                &self.tree,
                root,
                &mut self.text,
                scale,
                &mut self.scratch_draw_list,
            );
            #[cfg(feature = "wgpu")]
            if !self.atlas_regions.is_empty() {
                apply_atlas_regions(&mut self.scratch_draw_list, &self.atlas_regions);
            }
            // Input can dirty paint even when the renderer would receive the same commands.
            if self.draw_list.commands() != self.scratch_draw_list.commands()
                || self.draw_list.glyphs() != self.scratch_draw_list.glyphs()
            {
                mem::swap(&mut self.draw_list, &mut self.scratch_draw_list);
            }
            self.prepared = Some(inputs);
            #[cfg(feature = "wgpu")]
            {
                self.prepared_revision = self.prepared_revision.wrapping_add(1);
            }
        }
        self.tree.clear_dirty();
        Ok(())
    }

    fn invalidate_text_layout(&mut self) {
        // Taffy's leaf measurements must be refreshed along with the Fret text cache.
        let mut nodes = vec![self.root()];
        while let Some(node) = nodes.pop() {
            if self
                .tree
                .kind(node)
                .is_some_and(|kind| kind.text_content().is_some())
            {
                self.tree.mark_dirty(node, DirtyFlags::LAYOUT);
            }
            nodes.extend_from_slice(self.tree.children(node));
        }
    }

    /// Returns the last prepared commands and glyphs.
    pub fn draw_list(&self) -> &DrawList {
        &self.draw_list
    }

    #[cfg(feature = "wgpu")]
    pub(crate) const fn prepared_revision(&self) -> u64 {
        self.prepared_revision
    }

    /// Resolves a glyph font ID from this document's draw list.
    #[cfg(feature = "wgpu")]
    pub fn font(&self, id: u32) -> Option<FontSource<'_>> {
        let font = self.text.font(id)?;
        Some(FontSource {
            data: font.face.data.data(),
            index: font.face.index,
            normalized_coords: &font.normalized_coords,
            embolden: font.synthesis.embolden(),
            skew_degrees: font.synthesis.skew(),
        })
    }

    /// Installs document-specific input handling. The handler may delegate to `UiTree::dispatch_input`.
    pub fn set_input_handler(&mut self, handler: InputHandler) {
        self.input_handler = Some(handler);
    }

    /// Routes an input event in surface-local logical coordinates.
    pub fn dispatch(&mut self, event: InputEvent) -> InputResponse {
        let root = self.root();
        match self.input_handler {
            Some(handler) => handler(&mut self.tree, &mut self.data, root, event),
            None => self.tree.dispatch_input(root, event),
        }
    }

    /// Returns the button that owns the current mouse capture or drag, if any.
    pub fn mouse_capture_button(&self) -> Option<PointerButton> {
        if self
            .tree
            .drag_session()
            .is_some_and(|drag| drag.pointer() == PointerId::Mouse)
        {
            Some(PointerButton::Primary)
        } else {
            self.tree
                .pointer_capture(PointerId::Mouse)
                .map(|capture| capture.button)
        }
    }

    /// Applies local data edits and drains host-owned edits and triggers in input order.
    pub fn drain_actions(&mut self) -> Vec<UiAction> {
        self.data.drain_actions(&mut self.tree)
    }

    pub fn drain_cues(&mut self) -> Vec<UiCue> {
        self.tree.drain_cues()
    }
}

#[cfg(feature = "wgpu")]
fn apply_atlas_regions(draw_list: &mut DrawList, regions: &AtlasRegions) {
    for command in draw_list.commands_mut() {
        let (texture, uv, nine_slice) = match command {
            DrawCmd::Sprite {
                texture,
                uv,
                nine_slice,
                ..
            } => (texture, uv, Some(nine_slice)),
            DrawCmd::ExternalTexture { texture, uv, .. } => (texture, uv, None),
            _ => continue,
        };
        let Some(&(page, region)) = regions.get(texture) else {
            continue;
        };
        let [left, top, right, bottom] = region.uv;
        if *uv == UvRect::FULL
            && let Some(slice) = nine_slice.filter(|slice| slice.is_none())
        {
            *slice = region
                .nine_slice
                .map(|[left, right, top, bottom]| NineSliceInsets {
                    left,
                    right,
                    top,
                    bottom,
                });
        }
        let width = right - left;
        let height = bottom - top;
        *texture = page;
        *uv = UvRect {
            u0: left + uv.u0 * width,
            v0: top + uv.v0 * height,
            u1: left + uv.u1 * width,
            v1: top + uv.v1 * height,
        };
    }
}

#[cfg(test)]
mod tests;
