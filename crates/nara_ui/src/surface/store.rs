use super::*;

type SurfaceMap = BTreeMap<UiId, Surface>;
#[derive(Default)]
pub(crate) struct SurfaceStore {
    mounts: RwLock<SurfaceMap>,
    #[cfg(feature = "wgpu")]
    retired_routes: std::sync::Mutex<BTreeSet<WindowId>>,
}
impl SurfaceStore {
    #[cfg(feature = "wgpu")]
    fn retired_routes(&self) -> std::sync::MutexGuard<'_, BTreeSet<WindowId>> {
        self.retired_routes
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    #[cfg(feature = "wgpu")]
    pub(crate) fn drain_retired_routes(&self, detached: &mut BTreeSet<WindowId>) {
        detached.append(&mut self.retired_routes());
    }

    #[cfg(test)]
    pub(crate) fn poison(&self) {
        assert!(
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let _writer = self.borrow_mut();
                panic!("injected document failure");
            }))
            .is_err()
        );
    }

    pub(crate) fn borrow(&self) -> RwLockReadGuard<'_, SurfaceMap> {
        loop {
            match self.mounts.read() {
                Ok(surfaces) => return surfaces,
                Err(error) => drop(error),
            }
            // Release the poisoned read guard before requesting exclusive repair.
            drop(self.borrow_mut());
        }
    }
    pub(crate) fn borrow_mut(&self) -> RwLockWriteGuard<'_, SurfaceMap> {
        loop {
            match self.mounts.write() {
                Ok(surfaces) => return surfaces,
                Err(error) => {
                    // A writer may have unwound in arbitrary document code. No
                    // partially updated input geometry can be served afterwards.
                    let mut guard = error.into_inner();
                    let retired = std::mem::take(&mut *guard);
                    // Publish detached owners before another thread sees the empty map.
                    // Routing consumes only window IDs, never retired documents.
                    #[cfg(feature = "wgpu")]
                    self.retired_routes().extend(
                        retired
                            .values()
                            .filter_map(|s| s.route_owner.map(|(window, _)| window)),
                    );
                    self.mounts.clear_poison();
                    drop(guard);
                    tracing::error!(
                        count = retired.len(),
                        "UI surface store poisoned, retiring all mounts"
                    );
                    drop(retired);
                }
            }
        }
    }
}

#[test]
fn poisoned_surface_store_retires_partial_mounts_and_accepts_fresh_documents() {
    let mut ui = Ui::default();
    let doc = || {
        UiDocument::from_fretb(
            include_bytes!("../../tests/fixtures/control_reload.fretb"),
            "Hud",
        )
        .unwrap()
    };
    for read_first in [true, false] {
        let id = ui.mount_overlay(doc());
        ui.surfaces.poison();
        if read_first {
            assert!(ui.document(id).is_none());
        } else {
            assert!(ui.document_mut(id).is_none());
        }
        assert!(!ui.surfaces.mounts.is_poisoned());
        let fresh = ui.mount_overlay(doc());
        assert!(ui.unmount(fresh).is_some());
    }
}

struct DocumentRead<'a>(RwLockReadGuard<'a, SurfaceMap>, UiId);
impl std::ops::Deref for DocumentRead<'_> {
    type Target = UiDocument;
    fn deref(&self) -> &UiDocument {
        &self.0[&self.1].document
    }
}
struct DocumentWrite<'a>(RwLockWriteGuard<'a, SurfaceMap>, UiId);
impl std::ops::Deref for DocumentWrite<'_> {
    type Target = UiDocument;
    fn deref(&self) -> &UiDocument {
        &self.0[&self.1].document
    }
}
impl std::ops::DerefMut for DocumentWrite<'_> {
    fn deref_mut(&mut self) -> &mut UiDocument {
        &mut self.0.get_mut(&self.1).unwrap().document
    }
}
struct ReloadError<'a>(RwLockReadGuard<'a, SurfaceMap>, UiId);
impl std::fmt::Display for ReloadError<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self)
    }
}
impl std::ops::Deref for ReloadError<'_> {
    type Target = str;
    fn deref(&self) -> &str {
        self.0[&self.1].reload_error.as_deref().unwrap()
    }
}

impl Ui {
    /// Returns the currently mounted surfaces in ascending identity order.
    pub fn surface_ids(&self) -> Vec<UiId> {
        self.surfaces.borrow().keys().copied().collect()
    }

    /// Registers a validated fallback font on every mounted document and all future mounts.
    pub fn register_fallback_font(&mut self, font: FontFace) {
        if self
            .fallback_fonts
            .iter()
            .any(|existing| existing.id() == font.id())
        {
            return;
        }
        for surface in self.surfaces.borrow_mut().values_mut() {
            surface.document.register_font_face(&font);
        }
        self.fallback_fonts.push(font);
    }

    /// Returns the global fallback fonts automatically attached to mounted documents.
    pub fn fallback_fonts(&self) -> &[FontFace] {
        &self.fallback_fonts
    }

    /// Mounting again preserves the document's font order and adds only missing fallbacks.
    pub fn mount(&mut self, document: UiDocument, mode: UiSurfaceMode) -> UiId {
        let id = UiId::allocate();
        self.mount_at(id, document, mode, None);
        id
    }

    /// Mounts a screen overlay on the primary window.
    pub fn mount_overlay(&mut self, document: UiDocument) -> UiId {
        self.mount(
            document,
            UiSurfaceMode::ScreenOverlay {
                target: RenderTarget::PrimaryWindow,
            },
        )
    }

    pub(crate) fn mount_at(
        &mut self,
        id: UiId,
        document: UiDocument,
        mode: UiSurfaceMode,
        asset: Option<crate::mounted_asset::MountedAsset>,
    ) {
        self.mount_surface(id, document, mode, SurfaceRole::Game, asset);
    }

    pub(crate) fn mount_world_hud(&mut self, document: UiDocument, mode: UiSurfaceMode) -> UiId {
        let id = UiId::allocate();
        self.mount_surface(id, document, mode, SurfaceRole::WorldHud, None);
        id
    }

    fn mount_surface(
        &mut self,
        id: UiId,
        mut document: UiDocument,
        mode: UiSurfaceMode,
        role: SurfaceRole,
        asset: Option<crate::mounted_asset::MountedAsset>,
    ) {
        for font in &self.fallback_fonts {
            document.register_font_face(font);
        }
        document.inner.collections.rebind(Some(id));
        document
            .inner
            .collections
            .scopes
            .clone_from(&self.active_scopes);
        self.mount_order = self.mount_order.wrapping_add(1);
        let replaced = self.surfaces.borrow_mut().insert(
            id,
            Surface {
                role,
                document,
                mode,
                source_contract: Default::default(),
                contract_revision: 0,
                missing_sources: Default::default(),
                #[cfg(feature = "wgpu")]
                gpu_contract_changed: self.gpu_contract_changed.clone(),
                overlay_z_order: 0,
                #[cfg(any(feature = "wgpu", feature = "a11y"))]
                mount_order: self.mount_order,
                safe_area_mode: UiSafeAreaMode::default(),
                bound_entity: None,
                binding_generation: 0,
                #[cfg(feature = "world-ui")]
                world_entity: None,
                world: WorldSurfaceSettings::default(),
                presented: None,
                #[cfg(feature = "wgpu")]
                screen_receipt: None,
                #[cfg(all(feature = "wgpu", feature = "ui-inspect"))]
                inspected_frame: None,
                #[cfg(all(feature = "wgpu", feature = "ui-inspect"))]
                overlays_installed: self.overlays_installed.clone(),
                #[cfg(feature = "wgpu")]
                world_presented: BTreeMap::new(),
                #[cfg(feature = "wgpu")]
                world_images: HashMap::new(),
                #[cfg(feature = "wgpu")]
                world_focus: None,
                #[cfg(feature = "wgpu")]
                world_input_revision: 0,
                work: UiFrameWork::default(),
                #[cfg(feature = "wgpu")]
                text_settings: self.default_text_settings,
                #[cfg(feature = "wgpu")]
                effective_atlas_budget: self.default_text_settings.atlas_budget,
                #[cfg(feature = "wgpu")]
                reclaim_glyph_atlas: false,
                #[cfg(feature = "wgpu")]
                prewarm_batch: None,
                asset,
                reload_error: None,
                #[cfg(feature = "wgpu")]
                pending_patch: None,
                #[cfg(feature = "wgpu")]
                routing: Default::default(),
                #[cfg(feature = "wgpu")]
                route_owner: None,
                #[cfg(feature = "wgpu")]
                screen_owner: None,
                #[cfg(feature = "wgpu")]
                ime_client: None,
            },
        );
        drop(replaced);
    }

    pub fn unmount(&mut self, id: UiId) -> Option<UiDocument> {
        let surface = self.surfaces.borrow_mut().remove(&id)?;
        #[cfg(feature = "wgpu")]
        let surface = {
            let mut surface = surface;
            if let Some((window, _)) = surface.route_owner {
                self.detached_routes.get_mut().insert(window);
                let _ = surface
                    .document
                    .dispatch(fret_core::InputEvent::WindowFocus(false));
            }
            surface.invalidate_world_input();
            #[cfg(feature = "debug-hud")]
            surface.document.clear_inspection();
            surface
        };
        let mut document = surface.document;
        document.inner.collections.rebind(None);
        Some(document)
    }

    pub fn document(&self, id: UiId) -> Option<impl std::ops::Deref<Target = UiDocument> + '_> {
        let surfaces = self.surfaces.borrow();
        surfaces.get(&id)?;
        Some(DocumentRead(surfaces, id))
    }
    pub fn document_mut(
        &mut self,
        id: UiId,
    ) -> Option<impl std::ops::DerefMut<Target = UiDocument> + '_> {
        let surfaces = self.surfaces.borrow_mut();
        surfaces.get(&id)?;
        Some(DocumentWrite(surfaces, id))
    }

    pub fn presentation(&self, id: UiId) -> Option<UiPresentation> {
        self.surfaces.borrow().get(&id)?.presented
    }

    /// Returns the current surface configuration. Entity panels use their authored world pose.
    pub fn surface_mode(&self, id: UiId) -> Option<UiSurfaceMode> {
        Some(self.surfaces.borrow().get(&id)?.mode)
    }

    /// Latest frame totals across prepared views. Atlas residency and glyph counts are peaks.
    pub fn work(&self, id: UiId) -> Option<UiFrameWork> {
        Some(self.surfaces.borrow().get(&id)?.work)
    }

    pub fn reload_error(
        &self,
        id: UiId,
    ) -> Option<impl std::ops::Deref<Target = str> + std::fmt::Display + '_> {
        let surfaces = self.surfaces.borrow();
        surfaces.get(&id)?.reload_error.as_ref()?;
        Some(ReloadError(surfaces, id))
    }
}
