use std::{mem, sync::Arc, time::Duration};

use fret_base::{BaseRuntime, UiSurfaceRuntime};

use fret_core::{
    DirtyFlags, FrameClockSample, ImeQuery, InputEvent, InputResponse, NodeId, PointerButton,
    PointerFilter, PointerId, SeatId, UiAction, UiCue, UiTree,
    layout::{EdgeInsets, Length, SafeEdge, ViewportMetrics},
    paint::PaintCache,
    text::{Blob, GenericFamily, TextLayoutCache},
};
#[cfg(feature = "wgpu")]
use fret_core::{NodeKind, TextureResolution, TextureResource};
use fret_data::{
    BlueprintError, DataStore, UiBlueprint,
    frame::{PublishedBatch, SurfaceFrame, SurfaceFrameInput},
    patch::{MountOptions, MountedBlueprint},
};
use fret_render::{DrawList, UiSurface};
#[cfg(feature = "wgpu")]
use fret_render::{FontResolver, FontSource, NineSliceInsets, TextureId, UvRect};
#[cfg(feature = "wgpu")]
use std::collections::HashMap;

const FIRA_SANS: &[u8] = include_bytes!("../assets/FiraSans-Regular.ttf");

use crate::mounted_asset::UiResources;

type InputHandler = fn(&mut UiTree, &mut DataStore, NodeId, InputEvent) -> InputResponse;
type ControlInputHandler =
    fn(&mut UiTree, &mut DataStore, &mut BaseRuntime, NodeId, InputEvent) -> InputResponse;

#[derive(Debug, Clone, Copy)]
enum DocumentInputHandler {
    Tree(InputHandler),
    Controls(ControlInputHandler),
}

#[cfg(feature = "wgpu")]
pub(crate) type AtlasRegions = HashMap<TextureId, (TextureId, nara_asset::fret::FretAtlasSprite)>;

/// A retained Fret template with its data, interaction state, and reusable paint commands.
#[derive(Debug)]
pub struct UiDocument {
    tree: UiTree,
    data: DataStore,
    mounted: MountedBlueprint,
    controls: BaseRuntime,
    template: Box<str>,
    text: TextLayoutCache,
    paint: PaintCache,
    draw_list: DrawList,
    scratch_draw_list: DrawList,
    draw_fingerprint: u64,
    prepared: Option<SurfaceFrameInput>,
    clock: FrameClockSample,
    prepared_revision: u64,
    layout_revision: u64,
    resources: Arc<UiResources>,
    registered_fonts: Vec<Blob<u8>>,
    input_handler: Option<DocumentInputHandler>,
    #[cfg(feature = "debug-hud")]
    inspection: Option<crate::debug_hud::InspectionObservation>,
    #[cfg(feature = "wgpu")]
    atlas_regions: AtlasRegions,
}

impl UiDocument {
    /// Mounts a named template and sets up the bundled sans-serif font.
    pub fn new(blueprint: UiBlueprint, template: &str) -> Result<Self, BlueprintError> {
        let mut tree = UiTree::new();
        tree.set_cue_capacity(1_024);
        let mut data = DataStore::new();
        let mut controls = BaseRuntime::default();
        let mounted = controls.mount(
            &mut tree,
            &mut data,
            blueprint,
            template,
            MountOptions::default(),
        )?;
        tree.node_mut(mounted.root())
            .and_then(|mut root| {
                root.edit_style(|style| {
                    style.pointer_filter = PointerFilter::IgnoreSelf;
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
            controls,
            template: template.into(),
            text,
            paint: PaintCache::new(),
            draw_fingerprint: draw_list.fingerprint(),
            draw_list,
            scratch_draw_list: DrawList::new(),
            prepared: None,
            clock: FrameClockSample {
                frame_epoch: 0,
                dt_seconds: 0.0,
                monotonic_ns: 0,
            },
            prepared_revision: 0,
            layout_revision: 0,
            resources: Arc::default(),
            registered_fonts: Vec::new(),
            input_handler: None,
            #[cfg(feature = "debug-hud")]
            inspection: None,
            #[cfg(feature = "wgpu")]
            atlas_regions: AtlasRegions::new(),
        })
    }

    /// Applies a validated blueprint in place, retaining state for surviving node identities.
    pub fn patch(&mut self, blueprint: UiBlueprint) -> Result<(), BlueprintError> {
        // NOTE(upstream-fret): remove once upstream exposes atomic reload through control settlement.
        // Exercise the candidate against a detached projection before any live node can be retired.
        let snapshot = self.data.snapshot();
        let mut tree = UiTree::new();
        let mut data = DataStore::new();
        data.hydrate(&snapshot);
        let mut mounted = self.mounted.module().mount(
            &mut tree,
            &mut data,
            &self.template,
            MountOptions {
                namespace: Some(self.mounted.namespace().clone()),
                track_changes: true,
                ..Default::default()
            },
        )?;
        if let Some(mut input) = self.prepared {
            input.root = mounted.root();
            input.publish_metrics(&tree, &mut data);
        }
        data.hydrate(&snapshot);
        let mut controls = BaseRuntime::default();
        controls.attach(&mut tree, &mut data, &mounted)?;
        controls.flush(&mut tree, &mut data, &mut mounted)?;
        controls.reload(&mut tree, &mut data, &mut mounted, blueprint.clone())?;
        self.controls
            .reload(&mut self.tree, &mut self.data, &mut self.mounted, blueprint)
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

    #[cfg(feature = "debug-hud")]
    pub(crate) fn inspection(&mut self) -> &mut crate::debug_hud::InspectionObservation {
        let root = self.root();
        self.inspection.get_or_insert_with(|| {
            crate::debug_hud::InspectionObservation::attach(&mut self.tree, root)
        })
    }

    #[cfg(feature = "debug-hud")]
    pub(crate) fn clear_inspection(&mut self) {
        if let Some(inspection) = self.inspection.take() {
            inspection.detach(&mut self.tree);
        }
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
    pub(crate) fn tab_focus_for_seat(&mut self, seat: SeatId, backwards: bool) -> InputResponse {
        let consumed = self.tree.tab_focus_for_seat(self.root(), seat, backwards);
        InputResponse {
            consumed,
            target: self.tree.focused_for_seat(seat).filter(|_| consumed),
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
        self.advance_clock(elapsed_seconds);
        self.present_surface(metrics, surface)
    }

    fn advance_clock(&mut self, seconds: f32) {
        let delta = Duration::try_from_secs_f32(seconds).unwrap_or_default();
        self.clock = FrameClockSample {
            frame_epoch: self.clock.frame_epoch.wrapping_add(1),
            dt_seconds: delta.as_secs_f32(),
            monotonic_ns: self
                .clock
                .monotonic_ns
                .saturating_add(u64::try_from(delta.as_nanos()).unwrap_or(u64::MAX)),
        };
    }

    #[cfg(feature = "wgpu")]
    pub(crate) fn prepare_render_frame(
        &mut self,
        metrics: ViewportMetrics,
        surface: UiSurface,
        elapsed_seconds: f32,
        new_frame: bool,
    ) -> Result<(), BlueprintError> {
        if new_frame {
            self.advance_clock(elapsed_seconds);
        }
        self.present_surface(metrics, surface)
    }

    fn present_surface(
        &mut self,
        metrics: ViewportMetrics,
        surface: UiSurface,
    ) -> Result<(), BlueprintError> {
        let mut input = SurfaceFrameInput::new(
            self.root(),
            metrics,
            surface.scale_factor(),
            self.clock.dt_seconds,
        )
        .for_surface(surface);
        let metrics_changed = self.prepared.is_none_or(|old| {
            old.viewport != input.viewport
                || old.scale_factor() != input.scale_factor()
                || matches!(old.render_surface(), UiSurface::ScreenOverlay { .. })
                    != matches!(surface, UiSurface::ScreenOverlay { .. })
        });
        let fonts_changed = self.draw_list.font_scope() != self.text.font_scope();
        input.force_extract = metrics_changed || fonts_changed;
        // The scratch list is only published when its content changes. Retain its font scope
        // between extractions so an idle tick can reuse the current draw list.
        self.scratch_draw_list
            .set_font_scope(self.draw_list.font_scope());
        let before = self.tree.settled_layout_revision();
        let mut runtime = UiSurfaceRuntime::new(
            SurfaceFrame {
                tree: &mut self.tree,
                store: &mut self.data,
                text: &mut self.text,
                paint_cache: &mut self.paint,
                draw_list: &mut self.scratch_draw_list,
            },
            &mut self.controls,
        )
        .with_clock(self.clock);
        runtime.advance(Duration::ZERO);
        if metrics_changed {
            runtime.refresh_for_input(input, [&mut self.mounted])?;
        } else {
            runtime.set_frame_metrics(input);
            runtime.flush([&mut self.mounted])?;
        }

        let mut geometry_dirty = has_dirty_geometry(runtime.frame.tree);
        #[cfg(feature = "wgpu")]
        let mut original_atlas_nodes = Vec::new();
        let result = runtime.finish_with_context(
            input,
            (),
            |(), input, tree, text| {
                input.layout(tree, text);
                geometry_dirty |= has_dirty_geometry(tree);
                #[cfg(feature = "wgpu")]
                if original_atlas_nodes.is_empty()
                    && (input.force_extract || tree.has_dirty_surface_visuals(input.root))
                {
                    original_atlas_nodes = map_atlas_nodes(tree, input.root, &self.atlas_regions);
                }
            },
            |()| None,
        );
        #[cfg(feature = "wgpu")]
        if !original_atlas_nodes.is_empty() {
            for (id, original, resource) in original_atlas_nodes {
                self.tree
                    .node_mut(id)
                    .and_then(|mut node| node.set_kind(original))
                    .and_then(|()| self.tree.set_texture_resource(id, resource))
                    .map_err(|error| BlueprintError::new(Default::default(), error.to_string()))?;
            }
            self.tree.clear_surface_visuals(input.root);
            self.tree.clear_dirty();
        }
        if metrics_changed
            || fonts_changed
            || geometry_dirty
            || self.tree.settled_layout_revision() != before
        {
            self.layout_revision = self.layout_revision.wrapping_add(1);
        }
        if result.repainted {
            // Hover can dirty paint without changing the commands passed to the renderer.
            let fingerprint = self.scratch_draw_list.fingerprint();
            if self.draw_fingerprint != fingerprint
                || self.draw_list.font_scope() != self.scratch_draw_list.font_scope()
            {
                mem::swap(&mut self.draw_list, &mut self.scratch_draw_list);
                self.draw_fingerprint = fingerprint;
            }
            self.prepared_revision = self.prepared_revision.wrapping_add(1);
        }
        self.prepared = Some(input);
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
        self.input_handler = Some(DocumentInputHandler::Tree(handler));
    }

    /// Installs document-specific input handling with access to the retained base controls.
    pub fn set_control_input_handler(&mut self, handler: ControlInputHandler) {
        self.input_handler = Some(DocumentInputHandler::Controls(handler));
    }

    /// Settles a published control proposal with the outcome of its host write.
    pub fn acknowledge_control_write(
        &mut self,
        action: &UiAction,
        outcome: fret_base::WriteOutcome,
    ) -> bool {
        let Some(key) = self.controls.edit_key_for_action(action) else {
            return false;
        };
        self.controls
            .acknowledge_write(&mut self.tree, &mut self.data, key, outcome)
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
        if let Some(DocumentInputHandler::Tree(handler)) = self.input_handler {
            return self.tree.with_input_origin(root, seat, |tree| {
                handler(tree, &mut self.data, root, event)
            });
        }
        let unclaimed_press = match event {
            InputEvent::PointerDown { id, .. } if !self.captures_pointer(id) => Some(id),
            _ => None,
        };
        let response = match self.input_handler {
            Some(DocumentInputHandler::Controls(handler)) => {
                self.tree.with_input_origin(root, seat, |tree| {
                    handler(tree, &mut self.data, &mut self.controls, root, event)
                })
            }
            _ => self.controls.dispatch(
                &mut self.tree,
                &mut self.data,
                root,
                event,
                Default::default(),
            ),
        };
        if !response.consumed
            && let Some(id) = unclaimed_press
            && !self.captures_pointer(id)
            && (response.target.is_none() || matches!(id, PointerId::Touch(_)))
        {
            // A missed press has no owner. Keep hover on an unclaimed hit.
            let _ = self.controls.dispatch(
                &mut self.tree,
                &mut self.data,
                root,
                InputEvent::PointerCancel { id },
                Default::default(),
            );
        }
        response
    }

    pub(crate) fn captures_pointer(&self, id: PointerId) -> bool {
        self.tree.pointer_capture(id).is_some() || self.has_transfer(id)
    }

    fn has_transfer(&self, id: PointerId) -> bool {
        // NOTE(upstream-fret): remove once upstream exposes a per-pointer transfer ownership query.
        // Ordinary Fret pointer dispatch registers TransferDrag against the primary press.
        self.tree
            .pointer_gesture(self.root(), id, PointerButton::Primary)
            .and_then(|gesture| self.tree.gesture_arena().sequence(gesture))
            .and_then(|sequence| self.tree.transfer_drag(sequence.key))
            .is_some_and(|drag| drag.is_live())
    }

    /// Returns the button that owns the current mouse capture or drag, if any.
    pub fn mouse_capture_button(&self) -> Option<PointerButton> {
        if self.has_transfer(PointerId::Mouse) {
            Some(PointerButton::Primary)
        } else {
            self.tree
                .pointer_capture(PointerId::Mouse)
                .map(|capture| capture.button)
        }
    }

    /// Publishes queued edits and returns host actions from the settled surface.
    pub fn publish_actions(&mut self) -> Result<PublishedBatch, BlueprintError> {
        UiSurfaceRuntime::new(
            SurfaceFrame {
                tree: &mut self.tree,
                store: &mut self.data,
                text: &mut self.text,
                paint_cache: &mut self.paint,
                draw_list: &mut self.scratch_draw_list,
            },
            &mut self.controls,
        )
        .with_clock(self.clock)
        .publish([&mut self.mounted], |_, _, _, _| {})
    }

    /// Drains host edits and triggers, leaving a rejected publication pending for retry.
    pub fn drain_actions(&mut self) -> Vec<UiAction> {
        self.publish_actions()
            .map(|batch| batch.into_actions().collect())
            .unwrap_or_default()
    }

    /// Projects the prepared document for an active AccessKit adapter.
    #[cfg(feature = "a11y")]
    pub fn accessibility_updates(
        &mut self,
        accessibility: &mut fret_a11y::Accessibility,
        target: fret_a11y::GraftTarget,
    ) -> Vec<fret_a11y::accesskit::TreeUpdate> {
        accessibility.update(&self.tree, self.root(), &mut self.text, target)
    }

    /// Routes an AccessKit action using the same retained control states as other input.
    #[cfg(feature = "a11y")]
    pub fn accessibility_action(
        &mut self,
        accessibility: &fret_a11y::Accessibility,
        request: fret_a11y::accesskit::ActionRequest,
    ) -> bool {
        use fret_a11y::ActionResult;
        let root = self.root();
        match accessibility.action(&mut self.tree, request) {
            ActionResult::Handled => true,
            ActionResult::TextEdited(node) => {
                self.controls.notify_text_edited(
                    &mut self.tree,
                    &mut self.data,
                    root,
                    node,
                    fret_core::ChangeSource::Programmatic,
                );
                true
            }
            ActionResult::Widget(request) => {
                use fret_core::semantics::SemanticsActions;
                use fret_core::{ChangeSource, EventKind};

                self.tree.with_input_origin(root, SeatId::PRIMARY, |tree| {
                    let dispatch = self.controls.dispatch_semantic_detailed(
                        tree,
                        &mut self.data,
                        root,
                        SeatId::PRIMARY,
                        request,
                    );
                    match request.action {
                        SemanticsActions::ACTIVATE => {
                            let triggered = !dispatch.consumed_activate
                                && tree.activate_semantic(root, request.target);
                            dispatch.handled || triggered
                        }
                        SemanticsActions::EXPAND | SemanticsActions::COLLAPSE
                            if !dispatch.handled =>
                        {
                            let event = if request.action == SemanticsActions::EXPAND {
                                EventKind::Expand
                            } else {
                                EventKind::Collapse
                            };
                            tree.trigger(request.target, &event, ChangeSource::Programmatic)
                        }
                        _ => dispatch.handled,
                    }
                })
            }
            _ => false,
        }
    }

    pub fn drain_cues(&mut self) -> Vec<UiCue> {
        self.tree.drain_cues().collect()
    }
}

fn has_dirty_geometry(tree: &UiTree) -> bool {
    tree.dirty_nodes().iter().any(|&id| {
        tree.dirty_flags(id)
            .intersects(DirtyFlags::LAYOUT | DirtyFlags::HIT)
    })
}

#[cfg(feature = "wgpu")]
fn map_atlas_nodes(
    tree: &mut UiTree,
    root: NodeId,
    regions: &AtlasRegions,
) -> Vec<(NodeId, NodeKind, TextureResource)> {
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
            NodeKind::Viewport {
                texture: Some(texture),
                uv,
                ..
            } => (texture, uv, None),
            _ => continue,
        };
        let resource = tree.texture_resource(id).copied().unwrap_or_default();
        let Some((page, region)) = resource
            .effective_texture(Some(*texture))
            .and_then(|texture| regions.get(&texture))
            .copied()
        else {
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
            let _ = tree.set_texture_resource(
                id,
                TextureResource {
                    resolution: Some(TextureResolution::Ready(page)),
                    ..resource
                },
            );
            originals.push((id, original, resource));
        }
    }
    originals
}

#[cfg(test)]
mod tests;
