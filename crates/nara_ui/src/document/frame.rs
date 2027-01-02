use std::{collections::HashSet, mem, sync::Arc, time::Duration};

use fret_base::UiSurfaceRuntime;
use fret_core::{
    DirtyFlags, FrameClockSample, UiTree,
    layout::ViewportMetrics,
    text::{Blob, GenericFamily, TextLayoutCache},
};
use fret_data::{
    BlueprintError,
    frame::{SurfaceFrame, SurfaceFrameInput},
};
use fret_render::{DrawList, FontResolver, FontSource, UiSurface};

use super::UiDocument;
#[cfg(feature = "wgpu")]
use super::atlas::{ViewportAtlasRestore, map_atlas_nodes};
use crate::{FontFaceId, mounted_asset::UiResources};
use skrifa::raw::{CollectionRef, FontRef, TableProvider};

pub(super) const FIRA_SANS: &[u8] = include_bytes!("../../assets/FiraSans-Regular.ttf");

fn install_face(
    text: &mut TextLayoutCache,
    seen: &mut HashSet<FontFaceId>,
    id: FontFaceId,
    index: u32,
    blob: Blob<u8>,
) -> bool {
    if seen.contains(&id) {
        return false;
    }
    match text.register_font_face(blob, index) {
        Ok(_) => seen.insert(id),
        Err(error) => {
            tracing::warn!(?error, index, "Failed to register UI font face");
            false
        }
    }
}

// Stable partition keeps resource order within each pitch class. A TTC may mix both.
fn prioritize_fixed_pitch(text: &mut TextLayoutCache) {
    let fonts = text.font_collection_mut();
    let mut ids: Vec<_> = fonts.generic_families(GenericFamily::Monospace).collect();
    ids.sort_by_cached_key(|&id| {
        !fonts.family(id).is_some_and(|family| {
            family.fonts().iter().any(|face| {
                face.load(None).is_some_and(|data| {
                    FontRef::from_index(data.data(), face.index())
                        .and_then(|font| font.post())
                        .is_ok_and(|post| post.is_fixed_pitch() != 0)
                })
            })
        })
    });
    for generic in [GenericFamily::Monospace, GenericFamily::UiMonospace] {
        fonts.set_generic_families(generic, ids.iter().copied());
    }
}

impl UiDocument {
    /// Registers a validated game font for named and generic family selection.
    pub fn register_font_face(&mut self, font: &crate::FontFace) {
        self.register_face(font.id(), font.face_index(), || {
            Blob::new(font.shared_bytes())
        });
    }

    pub(crate) fn replace_resources(&mut self, resources: Arc<UiResources>) {
        if self.inner.resources.fonts != resources.fonts {
            self.install_fonts(&resources);
        }
        self.inner.resources = resources;
    }

    pub(super) fn install_fonts(&mut self, resources: &UiResources) {
        self.inner.text = TextLayoutCache::new();
        let inner = &mut *self.inner;
        inner.installed_faces.clear();
        let builtin = (
            FontFaceId::for_face(FIRA_SANS, 0),
            0,
            Blob::new(Arc::new(FIRA_SANS)),
        );
        let fonts = std::iter::once(builtin)
            .chain(
                resources
                    .fonts
                    .values()
                    .map(|font| (font.id(), font.face_index(), Blob::new(font.shared_bytes()))),
            )
            .chain(inner.registered_fonts.iter().cloned());
        for (id, index, blob) in fonts {
            install_face(&mut inner.text, &mut inner.installed_faces, id, index, blob);
        }
        prioritize_fixed_pitch(&mut inner.text);
        self.apply_language_fonts();
    }

    #[cfg(feature = "wgpu")]
    pub(crate) fn resources(&self) -> &Arc<UiResources> {
        &self.inner.resources
    }

    /// Binds an in-memory image using the URI written in the document's `texture` property.
    pub fn set_image(&mut self, uri: impl Into<String>, image: nara_asset::image::ImageAsset) {
        self.set_texture_source(uri, Arc::new(image));
    }
    /// Count of physical frame views registered with the renderer for this document.
    #[cfg(feature = "wgpu")]
    pub fn frame_image_registrations(&self) -> usize {
        self.inner
            .resources
            .frame_registrations
            .load(std::sync::atomic::Ordering::Relaxed)
    }
    /// Bind a named sprite to a logical render target. Its physical view may rotate.
    pub fn set_frame_image(
        &mut self,
        uri: impl Into<String>,
        image: nara_asset::Handle<nara_asset::RenderImage2d>,
    ) {
        self.set_texture_source(uri, image);
    }
    /// Returns the logical frame image associated with the given texture name.
    pub fn frame_image(&self, uri: &str) -> Option<nara_asset::Handle<nara_asset::RenderImage2d>> {
        self.inner.resources.frames.get(uri).copied()
    }
    pub fn set_texture_source(
        &mut self,
        uri: impl Into<String>,
        source: impl Into<crate::mounted_asset::UiTextureSource>,
    ) {
        use crate::mounted_asset::UiTextureSource::*;
        let source = source.into();
        let name = uri.into();
        if let FrameImage(handle) = &source
            && self.inner.resources.frames.get(&name) == Some(handle)
        {
            return;
        }
        let r = Arc::make_mut(&mut self.inner.resources);
        match source {
            Image(image) => {
                #[cfg(feature = "wgpu")]
                {
                    r.texture_version = Arc::new(());
                }
                if r.frames.remove(&name).is_some() {
                    #[cfg(feature = "wgpu")]
                    {
                        r.frame_version = Arc::new(());
                    }
                }
                r.images.insert(name, image);
            }
            FrameImage(handle) => {
                if r.images.contains_key(&name) {
                    r.images.remove(&name);
                    #[cfg(feature = "wgpu")]
                    {
                        r.texture_version = Arc::new(());
                    }
                }
                #[cfg(feature = "wgpu")]
                {
                    r.frame_version = Arc::new(());
                }
                r.frames.insert(name, handle);
            }
        }
    }

    /// Registers a font container for named and generic family selection.
    pub fn register_font(&mut self, font: Blob<u8>) {
        let faces = CollectionRef::new(font.data()).map_or(1, |collection| collection.len());
        for index in 0..faces {
            self.register_face(FontFaceId::for_face(font.data(), index), index, || {
                font.clone()
            });
        }
    }

    pub(super) fn register_face(
        &mut self,
        id: FontFaceId,
        index: u32,
        blob: impl FnOnce() -> Blob<u8>,
    ) {
        if self
            .inner
            .registered_fonts
            .iter()
            .any(|(known, ..)| *known == id)
        {
            return;
        }
        let font = blob();
        self.inner.registered_fonts.push((id, index, font.clone()));
        // Keep the explicit registration if a reload later drops the document resource.
        if install_face(
            &mut self.inner.text,
            &mut self.inner.installed_faces,
            id,
            index,
            font,
        ) {
            prioritize_fixed_pitch(&mut self.inner.text);
            self.apply_language_fonts();
        }
    }

    /// Last successfully prepared logical size, or zero before the first layout.
    pub fn logical_extent(&self) -> [f32; 2] {
        self.inner
            .prepared
            .map_or([0.0; 2], |frame| frame.viewport.size)
    }

    /// Physical pixels per logical pixel, defaulting to one before preparation.
    pub fn scale_factor(&self) -> f32 {
        self.inner
            .prepared
            .map_or(1.0, |frame| frame.scale_factor())
    }

    /// Settles a logical viewport on the CPU without advancing animation time.
    pub fn prepare_for_inspection(
        &mut self,
        width: f32,
        height: f32,
        scale_factor: f32,
    ) -> Result<(), BlueprintError> {
        self.prepare(ViewportMetrics::new([width, height]), scale_factor, 0.0)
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
        self.inner.clock = FrameClockSample {
            frame_epoch: self.inner.clock.frame_epoch.wrapping_add(1),
            dt_seconds: delta.as_secs_f32(),
            monotonic_ns: self
                .inner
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
        if self.inner.consumed_extraction != Some(extraction) {
            self.inner.consumed_extraction = Some(extraction);
            self.advance_clock(elapsed_seconds);
        }
        self.present_surface(metrics, surface)
    }

    #[cfg(feature = "wgpu")]
    pub(crate) fn has_consumed_extraction(&self) -> bool {
        self.inner.consumed_extraction.is_some()
    }

    pub(crate) fn settle_collection(&mut self) -> Result<(), crate::UiCollectionError> {
        let frame = self
            .inner
            .prepared
            .ok_or(crate::UiCollectionError::Unprepared)?;
        self.present_surface(frame.viewport, frame.render_surface())
            .map_err(|_| crate::UiCollectionError::Unprepared)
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
            self.inner.clock.dt_seconds,
        )
        .for_surface(surface);
        let metrics_changed = self.inner.prepared.is_none_or(|old| {
            old.viewport != input.viewport
                || old.scale_factor() != input.scale_factor()
                || matches!(old.render_surface(), UiSurface::ScreenOverlay { .. })
                    != matches!(surface, UiSurface::ScreenOverlay { .. })
        });
        let fonts_changed = self.inner.draw_list.font_scope() != self.inner.text.font_scope();
        input.force_extract = metrics_changed || fonts_changed;
        // The scratch list is only published when its content changes. Retain its font scope
        // between extractions so an idle tick can reuse the current draw list.
        self.inner
            .scratch_draw_list
            .set_font_scope(self.inner.draw_list.font_scope());
        let before = self.inner.tree.settled_layout_revision();
        #[cfg(feature = "wgpu")]
        self.restore_atlas_bindings_for_flush(
            metrics_changed || self.inner.tree.has_dirty_surface_visuals(input.root),
        );
        let inner = &mut *self.inner;
        #[cfg(feature = "wgpu")]
        let atlas = ViewportAtlasRestore {
            tree: &mut inner.tree,
            scratch: &mut inner.atlas_scratch,
        };
        #[cfg(feature = "wgpu")]
        let tree = &mut *atlas.tree;
        #[cfg(not(feature = "wgpu"))]
        let tree = &mut inner.tree;
        let mut runtime = UiSurfaceRuntime::new(
            SurfaceFrame {
                tree,
                store: &mut inner.data,
                text: &mut inner.text,
                paint_cache: &mut inner.paint,
                draw_list: &mut inner.scratch_draw_list,
            },
            &mut inner.controls,
        )
        .with_clock(inner.clock);
        runtime.advance(Duration::ZERO);
        let mount = inner.mount.as_mut().expect("live document mount");
        let mount = mount.mounted_mut();
        let settled = if metrics_changed {
            runtime.refresh_for_input(input, [&mut *mount]).map(|_| ())
        } else {
            runtime.set_frame_metrics(input);
            runtime.flush([&mut *mount])
        };
        super::mounting::settle_privacy(
            runtime.frame.tree,
            runtime.frame.store,
            mount,
            &mut inner.contract_revision,
        )?;
        settled?;
        let mut geometry_dirty = has_dirty_geometry(runtime.frame.tree);
        #[cfg(feature = "wgpu")]
        let original_atlas_nodes = &mut *atlas.scratch;
        #[cfg(feature = "wgpu")]
        let sprite_resources = &mut inner.sprite_resources;
        #[cfg(feature = "wgpu")]
        let atlas_regions = &inner.atlas_regions;
        let draw_list = &inner.draw_list;
        let scratch_synced = &mut inner.scratch_synced;
        let result = runtime.finish_with_layout_feedback(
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
                        atlas_regions,
                        sprite_resources,
                        original_atlas_nodes,
                    );
                }
            },
            |(), runtime| {
                let settled = runtime.flush([&mut *mount]);
                super::mounting::settle_privacy(
                    runtime.frame.tree,
                    runtime.frame.store,
                    mount,
                    &mut inner.contract_revision,
                )?;
                settled
            },
            |(), frame| {
                // Only sync the published draw list into scratch when an idle frame will
                // report it to an observer; active repaints overwrite scratch directly.
                let will_repaint = input.force_extract
                    || frame.tree.has_dirty_surface_visuals(input.root)
                    || frame.draw_list.font_scope() != frame.text.font_scope();
                if !will_repaint && frame.tree.observer().is_some() && !*scratch_synced {
                    *frame.draw_list = draw_list.clone();
                    *scratch_synced = true;
                }
                Ok(None)
            },
        )?;
        #[cfg(feature = "wgpu")]
        {
            let mapped = !atlas.scratch.originals.is_empty();
            drop(atlas);
            if mapped {
                inner.tree.clear_surface_visuals(input.root);
                inner.tree.clear_dirty();
            }
        }
        let geometry_changed = metrics_changed
            || fonts_changed
            || geometry_dirty
            || inner.tree.settled_layout_revision() != before;
        if result.repainted {
            // Hover can dirty paint without changing the commands passed to the renderer.
            let fingerprint = inner.scratch_draw_list.fingerprint();
            if inner.draw_fingerprint != fingerprint
                || inner.draw_list.font_scope() != inner.scratch_draw_list.font_scope()
            {
                mem::swap(&mut inner.draw_list, &mut inner.scratch_draw_list);
                inner.draw_fingerprint = fingerprint;
                inner.scratch_synced = false;
            } else {
                inner.scratch_synced = true;
            }
        }
        // Paint-only updates must preserve world-space captures. Rejoin the two
        // revision sequences on the next geometry publication.
        if result.repainted || geometry_changed {
            self.inner.prepared_revision = self.inner.prepared_revision.wrapping_add(1);
        }
        if geometry_changed {
            self.inner.layout_revision = self.inner.prepared_revision;
        }
        self.inner.prepared_inputs = (
            self.inner.contract_revision,
            self.inner.data.value_revision(),
        );
        self.inner.prepared = Some(input);
        Ok(())
    }

    /// Returns the last prepared commands and glyphs.
    pub fn draw_list(&self) -> &DrawList {
        &self.inner.draw_list
    }

    /// Advances when a new paint preparation processes dirty document state.
    pub const fn prepared_revision(&self) -> u64 {
        self.inner.prepared_revision
    }

    // Native world input keeps routing an IME or drag sequence against its
    // presented geometry until a replacement layout actually settles.
    #[cfg(feature = "wgpu")]
    pub(crate) const fn settled_layout_revision(&self) -> u64 {
        self.inner.layout_revision
    }

    /// Pending edits invalidate prior input receipts even before the next layout.
    pub fn layout_revision(&self) -> u64 {
        if self.has_pending_geometry_changes() {
            self.inner.prepared_revision.wrapping_add(1)
        } else {
            self.inner.layout_revision
        }
    }

    fn has_pending_geometry_changes(&self) -> bool {
        self.inner.prepared.is_some()
            && (self.inner.prepared_inputs
                != (
                    self.inner.contract_revision,
                    self.inner.data.value_revision(),
                )
                || has_dirty_geometry(&self.inner.tree)
                || self.inner.draw_list.font_scope() != self.inner.text.font_scope())
    }

    #[cfg(feature = "ui-inspect")]
    pub(crate) fn inspection_text_cache(&self) -> TextLayoutCache {
        // Keep inspection read-only even when the host holds a document borrow.
        let mut cache = TextLayoutCache::new();
        *cache.font_collection_mut() = self.inner.text.font_collection().clone();
        if let Some(profile) = &self.inner.language {
            super::language::apply_language_profile_to_cache(&mut cache, profile);
        }
        cache
    }

    #[cfg(feature = "ui-inspect")]
    pub(crate) fn geometry_unprepared(&self) -> bool {
        self.inner.prepared.is_none() || self.has_pending_geometry_changes()
    }

    #[cfg(feature = "wgpu")]
    pub(crate) fn fonts(&self) -> &TextLayoutCache {
        &self.inner.text
    }

    /// Shapes an explicit prewarm string (such as a common/rare CJK character set) through this
    /// document's active font stack, fallback chain, and CJK locale so prewarmed glyphs match
    /// live draw lookups exactly.
    #[cfg(feature = "wgpu")]
    pub(crate) fn shape_prewarm_glyphs(
        &mut self,
        text: &str,
        font_size: f32,
        font_family: Option<&str>,
        locale: Option<&str>,
        scale_factor: f32,
    ) -> (fret_render::FontScope, Vec<fret_render::PositionedGlyph>) {
        use fret_core::{
            layout::Length,
            text::{ParagraphShapeRequest, ShapedParagraph, TextStyle},
        };
        let mut style = TextStyle::default();
        style.font_size = Length::Px(if font_size.is_finite() && font_size > 0.0 {
            font_size
        } else {
            16.0
        });
        if let Some(family) = font_family.filter(|f| !f.trim().is_empty()) {
            style.font_family = family.into();
        } else if let Some(family) = self
            .inner
            .language
            .as_ref()
            .and_then(|profile| profile.font_family.as_deref())
            .filter(|f| !f.trim().is_empty())
        {
            style.font_family = family.into();
        }
        if let Some(locale) = locale.filter(|l| !l.trim().is_empty()) {
            style.locale = Some(locale.into());
        } else if let Some(profile) = &self.inner.language {
            style.locale = Some(profile.locale.as_str().into());
        }
        let scale = if scale_factor.is_finite() && scale_factor > 0.0 {
            scale_factor
        } else {
            1.0
        };
        let mut shaped = ShapedParagraph::default();
        let request = ParagraphShapeRequest::new(text, style).with_scale_factor(scale);
        self.inner.text.shape_paragraph(&request, &mut shaped);
        (shaped.font_scope(), shaped.glyphs().to_vec())
    }

    /// Resolves a glyph font ID from this document's draw list.
    pub fn font(&self, id: u32) -> Option<FontSource<'_>> {
        self.inner.text.resolve_font(id)
    }
}

fn has_dirty_geometry(tree: &UiTree) -> bool {
    tree.dirty_nodes().iter().any(|&id| {
        tree.dirty_flags(id)
            .intersects(DirtyFlags::LAYOUT | DirtyFlags::HIT)
    })
}
