use std::{mem, sync::Arc};

#[cfg(feature = "wgpu")]
use fret_core::NodeKind;
use fret_core::{
    DirtyFlags, ImeQuery, InputEvent, InputResponse, NodeId, PointerButton, PointerEvents,
    PointerId, SeatId, UiAction, UiCue, UiTree,
    layout::{EdgeInsets, LayoutPass, Length, SafeEdge, ViewportMetrics},
    paint::{PaintCache, extract_draw_list},
    text::{Blob, GenericFamily, TextLayoutCache},
};
use fret_data::{
    BlueprintError, DataStore, UiBlueprint,
    frame::SurfaceFrame,
    patch::{MountOptions, MountedBlueprint, patch_blueprint},
};
use fret_render::{DrawList, UiSurface};
#[cfg(feature = "wgpu")]
use fret_render::{FontResolver, FontSource, NineSliceInsets, TextureId, UvRect};
use fret_widgets::{UiSurfaceRuntime, WIDGET_TAGS, Widgets};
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
    widgets: Widgets,
    text: TextLayoutCache,
    paint: PaintCache,
    draw_list: DrawList,
    scratch_draw_list: DrawList,
    draw_fingerprint: u64,
    prepared: Option<(ViewportMetrics, f32, bool)>,
    prepared_revision: u64,
    layout_revision: u64,
    resources: Arc<UiResources>,
    registered_fonts: Vec<Blob<u8>>,
    input_handler: Option<InputHandler>,
    #[cfg(feature = "wgpu")]
    atlas_regions: AtlasRegions,
}

impl UiDocument {
    /// Mounts a named template and sets up the bundled sans-serif font.
    pub fn new(blueprint: UiBlueprint, template: &str) -> Result<Self, BlueprintError> {
        let mut tree = UiTree::new();
        tree.set_cue_capacity(1_024);
        let mut data = DataStore::new();
        let mounted = blueprint.compile(WIDGET_TAGS)?.mount(
            &mut tree,
            &mut data,
            template,
            MountOptions {
                track_changes: true,
                ..Default::default()
            },
        )?;
        tree.node_mut(mounted.root())
            .and_then(|mut root| {
                root.edit_style(|style| {
                    style.pointer_events = PointerEvents::BoxNone;
                    style.padding = EdgeInsets {
                        left: Some(Length::SafeInset(SafeEdge::Left, 0.0)),
                        top: Length::SafeInset(SafeEdge::Top, 0.0),
                        right: Some(Length::SafeInset(SafeEdge::Right, 0.0)),
                        bottom: Length::SafeInset(SafeEdge::Bottom, 0.0),
                        ..EdgeInsets::ZERO
                    };
                })
            })
            .map_err(|error| BlueprintError::new(Default::default(), error.to_string()))?;

        let mut text = TextLayoutCache::new();
        let fonts = text.font_collection_mut();
        let families = fonts.register_fonts(Blob::new(Arc::new(FIRA_SANS)), None);
        fonts.set_generic_families(
            GenericFamily::SansSerif,
            families.into_iter().map(|(id, _)| id),
        );

        let draw_list = DrawList::new();
        Ok(Self {
            tree,
            data,
            mounted,
            widgets: Widgets::default(),
            text,
            paint: PaintCache::new(),
            draw_fingerprint: draw_list.fingerprint(),
            draw_list,
            scratch_draw_list: DrawList::new(),
            prepared: None,
            prepared_revision: 0,
            layout_revision: 0,
            resources: Arc::default(),
            registered_fonts: Vec::new(),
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
    pub(crate) fn clear_input_focus(&mut self) {
        let seats = self
            .tree
            .focused_seats()
            .map(|(seat, _)| seat)
            .collect::<Vec<_>>();
        for seat in seats {
            self.tree.clear_focus_for_seat(seat);
        }
    }

    #[cfg(feature = "wgpu")]
    pub(crate) fn clear_seat_focus(&mut self, seat: SeatId) {
        self.tree.clear_focus_for_seat(seat);
    }

    #[cfg(feature = "wgpu")]
    pub(crate) fn page_gamepad_focus(&mut self, seat: SeatId, backwards: bool) -> InputResponse {
        use fret_core::behaviors::{FocusDirection, FocusStep, Interaction, RovingFocus};

        let root = self.root();
        let mut pending: Vec<_> = self
            .tree
            .surface_layers(root)
            .map(|layer| layer.root)
            .collect();
        pending.push(root);
        let mut candidates = Vec::new();
        while let Some(node) = pending.pop() {
            if !self.tree.eligibility(node).is_focus_eligible() {
                continue;
            }
            pending.extend(
                self.tree
                    .children(node)
                    .iter()
                    .rev()
                    .copied()
                    .filter(|&child| !self.tree.layers().is_layer_root(child)),
            );
            if let Some(style) = self.tree.style(node)
                && style.tab_index.map_or(style.focusable, |index| index >= 0)
                && self
                    .tree
                    .can_interact_for_seat(root, seat, node, Interaction::Focus)
            {
                candidates.push((
                    style
                        .tab_index
                        .filter(|&index| index > 0)
                        .unwrap_or(i32::MAX),
                    node,
                ));
            }
        }
        candidates.sort_by_key(|(index, _)| *index);
        let current = self.tree.focused_for_seat(seat);
        let target = RovingFocus::step_index(
            candidates.len(),
            candidates
                .iter()
                .position(|(_, node)| Some(*node) == current),
            FocusStep {
                direction: if backwards {
                    FocusDirection::Backward
                } else {
                    FocusDirection::Forward
                },
                wrap: false,
            },
        )
        .map(|index| candidates[index].1);
        let consumed =
            target.is_some_and(|node| self.tree.navigate_focus_for_seat(root, seat, node));
        InputResponse {
            consumed,
            target,
            ..Default::default()
        }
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
        }
        self.resources = resources;
    }

    #[cfg(feature = "wgpu")]
    pub(crate) fn resources(&self) -> &Arc<UiResources> {
        &self.resources
    }

    #[cfg(feature = "wgpu")]
    pub(crate) fn set_atlas_regions(&mut self, regions: AtlasRegions) {
        if regions != self.atlas_regions {
            self.atlas_regions = regions;
            self.tree.mark_dirty(self.root(), DirtyFlags::PAINT);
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
        let [width, height] = metrics.size;
        self.prepare_surface(
            metrics,
            UiSurface::ScreenOverlay {
                width,
                height,
                scale_factor: scale,
            },
            elapsed_seconds,
        )
    }

    pub(crate) fn prepare_surface(
        &mut self,
        metrics: ViewportMetrics,
        surface: UiSurface,
        elapsed_seconds: f32,
    ) -> Result<(), BlueprintError> {
        UiSurfaceRuntime {
            frame: SurfaceFrame {
                tree: &mut self.tree,
                store: &mut self.data,
                text: &mut self.text,
                paint_cache: &mut self.paint,
                draw_list: &mut self.scratch_draw_list,
            },
            widgets: &mut self.widgets,
        }
        .flush([&mut self.mounted])?;
        if self.tree.has_active_animations() {
            let _ = self.tree.tick_animations(elapsed_seconds);
        }

        let scale = surface.scale_factor();
        let inputs = (
            metrics,
            scale,
            matches!(surface, UiSurface::ScreenOverlay { .. }),
        );
        let metrics_changed = self.prepared != Some(inputs);
        let geometry_dirty = |tree: &UiTree| {
            tree.dirty_nodes().iter().any(|&id| {
                tree.dirty_flags(id)
                    .intersects(DirtyFlags::LAYOUT | DirtyFlags::HIT)
            })
        };
        let layout_dirty = geometry_dirty(&self.tree);
        let fonts_changed = self.draw_list.font_scope() != self.text.font_scope();
        if metrics_changed || layout_dirty || self.tree.has_dirty_visuals() || fonts_changed {
            let root = self.root();
            self.tree.layout(
                LayoutPass::new(metrics)
                    .for_surface(surface)
                    .with_text(&mut self.text, scale),
            );
            self.widgets.sync_layout(&mut self.tree);
            self.tree.reconcile_active_pointer_hover();
            if metrics_changed || layout_dirty || fonts_changed || geometry_dirty(&self.tree) {
                self.layout_revision = self.layout_revision.wrapping_add(1);
            }
            #[cfg(feature = "wgpu")]
            let atlas_nodes = map_atlas_nodes(&mut self.tree, root, &self.atlas_regions);
            extract_draw_list(
                &self.tree,
                root,
                &mut self.text,
                &mut self.paint,
                scale,
                &mut self.scratch_draw_list,
            );
            #[cfg(feature = "wgpu")]
            for (id, original) in atlas_nodes {
                self.tree
                    .node_mut(id)
                    .and_then(|mut node| node.set_kind(original))
                    .map_err(|error| BlueprintError::new(Default::default(), error.to_string()))?;
            }
            // Input can dirty paint even when the renderer would receive the same commands.
            let fingerprint = self.scratch_draw_list.fingerprint();
            if self.draw_fingerprint != fingerprint
                || self.draw_list.font_scope() != self.scratch_draw_list.font_scope()
            {
                mem::swap(&mut self.draw_list, &mut self.scratch_draw_list);
                self.draw_fingerprint = fingerprint;
            }
            self.prepared = Some(inputs);
            self.prepared_revision = self.prepared_revision.wrapping_add(1);
        }
        self.tree.clear_dirty();
        Ok(())
    }

    /// Returns the last prepared commands and glyphs.
    pub fn draw_list(&self) -> &DrawList {
        &self.draw_list
    }

    /// Advances when a new paint preparation processes dirty document state.
    pub const fn prepared_revision(&self) -> u64 {
        self.prepared_revision
    }

    /// Advances when preparation updates the document's input geometry.
    pub const fn layout_revision(&self) -> u64 {
        self.layout_revision
    }

    /// Resolves a glyph font ID from this document's draw list.
    #[cfg(feature = "wgpu")]
    pub fn font(&self, id: u32) -> Option<FontSource<'_>> {
        self.text.resolve_font(id)
    }

    /// Returns IME geometry in the document's logical coordinates after layout.
    pub fn ime_query(&mut self) -> Option<ImeQuery> {
        self.tree.ime_query(self.root(), &mut self.text)
    }

    /// Installs document-specific input handling. The handler may delegate to [`UiTree::dispatch`].
    pub fn set_input_handler(&mut self, handler: InputHandler) {
        self.input_handler = Some(handler);
    }

    /// Routes an input event in surface-local logical coordinates.
    pub fn dispatch(&mut self, event: InputEvent) -> InputResponse {
        let root = self.root();
        let seat = event.seat();
        // Native mouse and keyboard events use Fret's primary seat. Seed a controller's
        // focus from that cursor when the player switches devices for the first time.
        if seat != SeatId::PRIMARY
            && self.tree.focused_for_seat(seat).is_none()
            && let Some(node) = self.tree.focused()
        {
            let _ = self.tree.set_focus_for_seat(root, seat, node);
        }
        match self.input_handler {
            Some(handler) => handler(&mut self.tree, &mut self.data, root, event),
            None => {
                let unclaimed_press = match event {
                    InputEvent::PointerDown { id, .. } if !self.captures_pointer(id) => Some(id),
                    _ => None,
                };
                let response =
                    self.widgets
                        .dispatch(&mut self.tree, root, event, Default::default());
                if !response.consumed
                    && let Some(id) = unclaimed_press
                    && !self.captures_pointer(id)
                    && (response.target.is_none() || matches!(id, PointerId::Touch(_)))
                {
                    // A missed press has no owner. Keep hover on an unclaimed hit.
                    let _ = self.widgets.dispatch(
                        &mut self.tree,
                        root,
                        InputEvent::PointerCancel { id },
                        Default::default(),
                    );
                }
                response
            }
        }
    }

    pub(crate) fn captures_pointer(&self, id: PointerId) -> bool {
        self.tree.pointer_capture(id).is_some()
            || self
                .tree
                .drag_session()
                .is_some_and(|drag| drag.pointer() == id)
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
        self.tree.drain_cues().collect()
    }
}

#[cfg(feature = "wgpu")]
fn map_atlas_nodes(
    tree: &mut UiTree,
    root: NodeId,
    regions: &AtlasRegions,
) -> Vec<(NodeId, NodeKind)> {
    if regions.is_empty() {
        return Vec::new();
    }
    // Resolve the atlas before Fret extracts its sprite paint, including fit and mirroring.
    // Restore the logical texture IDs after extraction so bindings keep their original values.
    let mut originals = Vec::new();
    let mut pending = vec![root];
    while let Some(id) = pending.pop() {
        pending.extend_from_slice(tree.children(id));
        let Some(original) = tree.kind(id) else {
            continue;
        };
        let mut mapped = original.clone();
        let (texture, uv, nine_slice) = match &mut mapped {
            NodeKind::Sprite {
                texture,
                uv,
                nine_slice,
            } => (texture, uv, Some(nine_slice)),
            NodeKind::Viewport { texture, uv, .. } => (texture, uv, None),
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
                    inset_scale: 1.0,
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
        let original = original.clone();
        if let Ok(mut node) = tree.node_mut(id)
            && node.set_kind(mapped).is_ok()
        {
            originals.push((id, original));
        }
    }
    originals
}

#[cfg(test)]
mod tests;
