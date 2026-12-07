use std::{mem, sync::Arc, time::Duration};

#[cfg(any(feature = "wgpu", test))]
use fret_base::ValuePort;
use fret_base::{BaseRuntime, ControlEvent, ControlInput, UiSurfaceRuntime};

#[cfg(feature = "wgpu")]
use fret_core::{AtlasRegion, NodeKind, TextureResolution, TextureResource};
use fret_core::{
    ChangeSource, DirtyFlags, FrameClockSample, ImeQuery, InputEvent, InputResponse, NodeId,
    PointerButton, PointerFilter, PointerId, SeatId, UiAction, UiCue, UiTree,
    layout::{EdgeInsets, Length, SafeEdge, ViewportMetrics},
    paint::PaintCache,
    text::{Blob, GenericFamily, TextLayoutCache},
};
use fret_data::{
    BlueprintError, DataStore, UiBlueprint,
    frame::{PublishedBatch, SurfaceFrame, SurfaceFrameInput},
    patch::{MountOptions, MountedBlueprint},
};
#[cfg(any(feature = "wgpu", test))]
use fret_data::{ColorScheme, SurfaceEnvironment, UiValue, patch::EnvironmentScope};
use fret_render::{DrawList, UiSurface};
#[cfg(feature = "wgpu")]
use fret_render::{FontResolver, FontSource, TextureId, UvRect};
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
pub(crate) type AtlasRegions = HashMap<TextureId, (TextureId, AtlasRegion)>;

#[cfg(feature = "wgpu")]
#[derive(Debug)]
struct SpriteAtlasBinding {
    texture: TextureId,
    logical: TextureResource,
    mapped: TextureResource,
}

/// A retained Fret template with its data, interaction state, and reusable paint commands.
#[derive(Debug)]
pub struct UiDocument {
    tree: UiTree,
    data: DataStore,
    mounted: MountedBlueprint,
    controls: BaseRuntime,
    #[cfg(any(feature = "wgpu", test))]
    template: Box<str>,
    text: TextLayoutCache,
    paint: PaintCache,
    draw_list: DrawList,
    scratch_draw_list: DrawList,
    draw_fingerprint: u64,
    prepared: Option<SurfaceFrameInput>,
    clock: FrameClockSample,
    #[cfg(feature = "wgpu")]
    consumed_extraction: Option<nara_render_core::RenderPresentationStamp>,
    prepared_revision: u64,
    layout_revision: u64,
    resources: Arc<UiResources>,
    registered_fonts: Vec<Blob<u8>>,
    input_handler: Option<DocumentInputHandler>,
    #[cfg(feature = "debug-hud")]
    inspection: Option<crate::debug_hud::InspectionObservation>,
    #[cfg(feature = "wgpu")]
    atlas_regions: AtlasRegions,
    #[cfg(feature = "wgpu")]
    sprite_resources: HashMap<NodeId, SpriteAtlasBinding>,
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
            #[cfg(any(feature = "wgpu", test))]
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
            #[cfg(feature = "wgpu")]
            consumed_extraction: None,
            prepared_revision: 0,
            layout_revision: 0,
            resources: Arc::default(),
            registered_fonts: Vec::new(),
            input_handler: None,
            #[cfg(feature = "debug-hud")]
            inspection: None,
            #[cfg(feature = "wgpu")]
            atlas_regions: AtlasRegions::new(),
            #[cfg(feature = "wgpu")]
            sprite_resources: HashMap::new(),
        })
    }

    /// Applies a validated blueprint in place, retaining state for surviving node identities.
    pub fn patch(&mut self, blueprint: UiBlueprint) -> Result<(), BlueprintError> {
        self.controls
            .reload(&mut self.tree, &mut self.data, &mut self.mounted, blueprint)
    }

    /// Builds an independent candidate for GPU resource admission.
    #[cfg(feature = "wgpu")]
    pub(crate) fn patch_candidate(&self, blueprint: UiBlueprint) -> Result<Self, BlueprintError> {
        let mut candidate = self.detached()?;
        candidate.patch(blueprint)?;
        Ok(candidate)
    }

    #[cfg(any(feature = "wgpu", test))]
    pub(crate) fn detached(&self) -> Result<Self, BlueprintError> {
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
                environment: self
                    .live_environment()
                    .map_or(EnvironmentScope::Surface, EnvironmentScope::Initial),
                ..Default::default()
            },
        )?;
        data.hydrate(&snapshot);
        let mut controls = BaseRuntime::default();
        controls.attach(&mut tree, &mut data, &mounted)?;
        let root = mounted.root();
        let mut nodes = vec![(self.root(), root)];
        while let Some((live, copy)) = nodes.pop() {
            nodes.extend(match_children(&self.tree, live, &tree, copy));
            let Some(live) = self
                .controls
                .control(live)
                .and_then(|id| self.controls.state(id))
            else {
                continue;
            };
            let Some(detached) = controls.control(copy).and_then(|id| controls.state(id)) else {
                continue;
            };
            if matches!(live.port(), ValuePort::Local(_))
                && matches!(detached.port(), ValuePort::Local(_))
                && live.accepted_value() != detached.accepted_value()
            {
                let target = detached
                    .parts()
                    .iter()
                    .find(|part| part.owner.part.0 == "input")
                    .map_or(copy, |part| part.node);
                if controls
                    .handle(
                        &mut tree,
                        &mut data,
                        root,
                        ControlInput {
                            target,
                            source: ChangeSource::Programmatic,
                            seat: SeatId::PRIMARY,
                            event: ControlEvent::Commit(live.accepted_value().clone()),
                        },
                    )
                    .is_none()
                {
                    return Err(BlueprintError::new(
                        Default::default(),
                        "cannot replay retained local control value",
                    ));
                }
            }
        }
        controls.flush(&mut tree, &mut data, &mut mounted)?;
        let draw_list = DrawList::new();
        let mut candidate = Self {
            tree,
            data,
            mounted,
            controls,
            template: self.template.clone(),
            text: TextLayoutCache::new(),
            paint: PaintCache::new(),
            draw_fingerprint: draw_list.fingerprint(),
            draw_list,
            scratch_draw_list: DrawList::new(),
            prepared: None,
            clock: self.clock,
            #[cfg(feature = "wgpu")]
            consumed_extraction: self.consumed_extraction,
            prepared_revision: 0,
            layout_revision: 0,
            resources: Arc::default(),
            registered_fonts: self.registered_fonts.clone(),
            input_handler: self.input_handler,
            #[cfg(feature = "debug-hud")]
            inspection: None,
            #[cfg(feature = "wgpu")]
            atlas_regions: self.atlas_regions.clone(),
            #[cfg(feature = "wgpu")]
            sprite_resources: HashMap::new(),
        };
        candidate.install_fonts(&self.resources);
        candidate.resources = Arc::clone(&self.resources);
        Ok(candidate)
    }

    #[cfg(any(feature = "wgpu", test))]
    fn live_environment(&self) -> Option<SurfaceEnvironment> {
        let surface = self.mounted.presenting_surface();
        let token = |name| {
            self.data
                .surface_environment_path(self.tree.id(), surface, name)
                .and_then(|path| self.data.public_value(path))
        };
        let number = |name, default| {
            token(name)
                .and_then(UiValue::as_f64)
                .map_or(default, |value| value as f32)
        };
        let flag = |name| token(name).and_then(UiValue::as_bool).unwrap_or_default();
        let metrics = self.prepared.map(|input| input.viewport).or_else(|| {
            token("$env.vw")?.as_f64()?;
            Some(ViewportMetrics::new([0.0; 2]))
        })?;
        let mut environment =
            SurfaceEnvironment::new(metrics, number("$env.dpi", 1.0), number("$env.scale", 1.0));
        environment.viewport.size = [
            number("$env.vw", metrics.size[0]),
            number("$env.vh", metrics.size[1]),
        ];
        environment.viewport.safe_area.top = number("$env.safe-top", metrics.safe_area.top);
        environment.viewport.safe_area.right = number("$env.safe-right", metrics.safe_area.right);
        environment.viewport.safe_area.bottom =
            number("$env.safe-bottom", metrics.safe_area.bottom);
        environment.viewport.safe_area.left = number("$env.safe-left", metrics.safe_area.left);
        environment.color_scheme = match token("$env.color-scheme").and_then(UiValue::as_str) {
            Some("light") => Some(ColorScheme::Light),
            Some("dark") => Some(ColorScheme::Dark),
            _ => None,
        };
        environment.high_contrast = flag("$env.high-contrast");
        environment.reduced_transparency = flag("$env.reduced-transparency");
        environment.font_scale = number("$env.font-scale", 1.0);
        environment.hdr_headroom = number("$env.hdr-headroom", 1.0);
        Some(environment)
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
            self.install_fonts(&resources);
        }
        self.resources = resources;
    }

    fn install_fonts(&mut self, resources: &UiResources) {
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

    #[cfg(feature = "wgpu")]
    pub(crate) fn resources(&self) -> &Arc<UiResources> {
        &self.resources
    }

    #[cfg(feature = "wgpu")]
    pub(crate) fn set_atlas_regions(&mut self, regions: AtlasRegions) {
        if regions != self.atlas_regions {
            restore_sprite_resources(&mut self.tree, &mut self.sprite_resources);
            self.atlas_regions = regions;
            self.tree.mark_dirty(self.root(), DirtyFlags::PAINT);
        }
    }

    #[cfg(feature = "wgpu")]
    fn restore_atlas_bindings_for_flush(&mut self, refresh: bool) {
        if !self.sprite_resources.is_empty()
            && (refresh
                || self.data.has_pending_publication(&self.tree)
                || !self
                    .mounted
                    .pending_binding_nodes(&self.tree, &self.data, |_, property| {
                        matches!(property, "texture" | "fallback-texture" | "fallback-color")
                    })
                    .is_empty())
        {
            restore_sprite_resources(&mut self.tree, &mut self.sprite_resources);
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
        stamp: nara_render_core::RenderPresentationStamp,
    ) -> Result<(), BlueprintError> {
        let extraction = stamp.extracted();
        if self.consumed_extraction != Some(extraction) {
            self.consumed_extraction = Some(extraction);
            self.advance_clock(elapsed_seconds);
        }
        self.present_surface(metrics, surface)
    }

    #[cfg(feature = "wgpu")]
    pub(crate) fn has_consumed_extraction(&self) -> bool {
        self.consumed_extraction.is_some()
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
        #[cfg(feature = "wgpu")]
        self.restore_atlas_bindings_for_flush(
            metrics_changed || self.tree.has_dirty_surface_visuals(input.root),
        );
        #[cfg(feature = "wgpu")]
        let mut atlas = ViewportAtlasRestore {
            tree: &mut self.tree,
            originals: Vec::new(),
        };
        #[cfg(feature = "wgpu")]
        let tree = &mut *atlas.tree;
        #[cfg(not(feature = "wgpu"))]
        let tree = &mut self.tree;
        let mut runtime = UiSurfaceRuntime::new(
            SurfaceFrame {
                tree,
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
        let original_atlas_nodes = &mut atlas.originals;
        #[cfg(feature = "wgpu")]
        let sprite_resources = &mut self.sprite_resources;
        let result = runtime.finish_with_context(
            input,
            (),
            |(), input, tree, text| {
                input.layout(tree, text);
                geometry_dirty |= has_dirty_geometry(tree);
                #[cfg(feature = "wgpu")]
                if input.force_extract || tree.has_dirty_surface_visuals(input.root) {
                    map_atlas_nodes(
                        tree,
                        input.root,
                        &self.atlas_regions,
                        sprite_resources,
                        original_atlas_nodes,
                    );
                }
            },
            |()| None,
        );
        #[cfg(feature = "wgpu")]
        {
            let mapped = !atlas.originals.is_empty();
            drop(atlas);
            if mapped {
                self.tree.clear_surface_visuals(input.root);
                self.tree.clear_dirty();
            }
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
                self.scratch_draw_list = self.draw_list.clone();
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

    pub(crate) fn cancel_rejected_control_edit(&mut self, action: &UiAction) {
        let UiAction::SetPath { source, seat, .. } = *action else {
            return;
        };
        let root = self.root();
        self.controls.handle(
            &mut self.tree,
            &mut self.data,
            root,
            ControlInput {
                target: source,
                source: ChangeSource::Programmatic,
                seat,
                event: ControlEvent::Cancel,
            },
        );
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
        self.tree
            .active_transfer_drags()
            .any(|drag| drag.key.pointer == id)
    }

    /// Returns the button that owns the current mouse capture or drag, if any.
    pub fn mouse_capture_button(&self) -> Option<PointerButton> {
        self.tree
            .active_transfer_drags()
            .find(|drag| drag.key.pointer == PointerId::Mouse)
            .map(|drag| drag.key.button)
            .or_else(|| {
                self.tree
                    .pointer_capture(PointerId::Mouse)
                    .map(|capture| capture.button)
            })
    }

    /// Publishes queued edits and returns host actions from the settled surface.
    pub fn publish_actions(&mut self) -> Result<PublishedBatch, BlueprintError> {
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
        runtime.publish([&mut self.mounted], |_, _, _, _| {})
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

#[cfg(any(feature = "wgpu", test))]
fn match_children(
    live: &UiTree,
    live_parent: NodeId,
    copy: &UiTree,
    copy_parent: NodeId,
) -> Vec<(NodeId, NodeId)> {
    let live_children = live.children(live_parent);
    copy.children(copy_parent)
        .iter()
        .enumerate()
        .filter_map(|(index, &node)| {
            let peer = if let Some(key) = copy.key(node) {
                live_children
                    .iter()
                    .copied()
                    .find(|&child| live.key(child) == Some(key))?
            } else {
                *live_children.get(index)?
            };
            Some((peer, node))
        })
        .collect()
}

#[cfg(feature = "wgpu")]
struct ViewportAtlasRestore<'a> {
    tree: &'a mut UiTree,
    originals: Vec<(NodeId, NodeKind, TextureResource)>,
}

#[cfg(feature = "wgpu")]
impl Drop for ViewportAtlasRestore<'_> {
    fn drop(&mut self) {
        for (id, original, resource) in self.originals.drain(..) {
            if let Ok(mut node) = self.tree.node_mut(id) {
                let _ = node.set_kind(original);
                let _ = self.tree.set_texture_resource(id, resource);
            }
        }
    }
}

#[cfg(feature = "wgpu")]
fn restore_sprite_resources(
    tree: &mut UiTree,
    resources: &mut HashMap<NodeId, SpriteAtlasBinding>,
) {
    for (id, binding) in resources.drain() {
        if let Some(NodeKind::Sprite { texture, .. }) = tree.kind(id)
            && *texture == binding.texture
            && let Some(mut resource) = tree.texture_resource(id).copied()
            && resource.resolution == binding.mapped.resolution
        {
            resource.resolution = binding.logical.resolution;
            let _ = tree.set_texture_resource(id, resource);
        }
    }
}

#[cfg(feature = "wgpu")]
fn map_atlas_nodes(
    tree: &mut UiTree,
    root: NodeId,
    regions: &AtlasRegions,
    sprite_resources: &mut HashMap<NodeId, SpriteAtlasBinding>,
    originals: &mut Vec<(NodeId, NodeKind, TextureResource)>,
) {
    let mut pending = vec![root];
    while let Some(id) = pending.pop() {
        pending.extend_from_slice(tree.children(id));
        let resource = tree.texture_resource(id).copied().unwrap_or_default();
        match tree.kind(id) {
            Some(NodeKind::Sprite { texture, .. }) => {
                // The authored binding remains the logical sprite ID. Keep its resource
                // resolution for the next binding settlement.
                let texture = *texture;
                let mut logical = resource;
                if let Some(binding) = sprite_resources.get(&id)
                    && binding.texture == texture
                    && binding.mapped.resolution == resource.resolution
                {
                    logical.resolution = binding.logical.resolution;
                }
                if let Some((page, region)) = logical
                    .effective_texture(Some(texture))
                    .and_then(|texture| regions.get(&texture))
                    .copied()
                {
                    let mapped = TextureResource {
                        resolution: Some(TextureResolution::Ready(page)),
                        ..logical
                    };
                    if tree.set_atlas_region(id, Some(region)).is_ok() {
                        let _ = tree.set_texture_resource(id, mapped);
                        sprite_resources.insert(
                            id,
                            SpriteAtlasBinding {
                                texture,
                                logical,
                                mapped,
                            },
                        );
                    }
                } else {
                    let _ = tree.set_atlas_region(id, None);
                    let _ = tree.set_texture_resource(id, logical);
                    sprite_resources.remove(&id);
                }
            }
            Some(
                original @ NodeKind::Viewport {
                    texture,
                    uv,
                    fit,
                    interactive,
                },
            ) => {
                if originals.iter().any(|(mapped, _, _)| *mapped == id) {
                    continue;
                }
                let Some((page, region)) = resource
                    .effective_texture(*texture)
                    .and_then(|texture| regions.get(&texture))
                    .copied()
                else {
                    continue;
                };
                let original = original.clone();
                let width = region.uv.u1 - region.uv.u0;
                let height = region.uv.v1 - region.uv.v0;
                let uv = UvRect {
                    u0: region.uv.u0 + uv.u0 * width,
                    v0: region.uv.v0 + uv.v0 * height,
                    u1: region.uv.u0 + uv.u1 * width,
                    v1: region.uv.v0 + uv.v1 * height,
                };
                let mapped = NodeKind::Viewport {
                    texture: Some(page),
                    uv,
                    fit: *fit,
                    interactive: *interactive,
                };
                if let Ok(mut node) = tree.node_mut(id) {
                    originals.push((id, original, resource));
                    let _ = node.set_kind(mapped);
                    let _ = tree.set_texture_resource(
                        id,
                        TextureResource {
                            resolution: Some(TextureResolution::Ready(page)),
                            ..resource
                        },
                    );
                }
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests;
