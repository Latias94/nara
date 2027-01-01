#[cfg(feature = "wgpu")]
use std::collections::{BTreeSet, HashMap};
use std::{
    collections::BTreeMap,
    sync::atomic::{AtomicU64, Ordering},
    sync::{Arc, RwLock, RwLockReadGuard, RwLockWriteGuard},
};

use fret_core::{Ray3, UiAction, WorldUiFace, WorldUiHit, WorldUiQuad};
use fret_render::UiSurface;
use nara_asset::Handle;
use nara_core::{Mat4, Ray3d, Vec2, Vec3};
use nara_ecs::{
    Entity,
    bevy_ecs::{self, message::Message},
};
use nara_render_core::{Extent2d, RenderImage2d, RenderTarget};
#[cfg(feature = "wgpu")]
use nara_render_core::{
    ExtractedView, RenderImageRegistration, RenderPresentationStamp, RenderViewId,
};
use nara_window::WindowId;

use crate::{FontFace, UiDocument};
#[cfg(feature = "world-ui")]
use crate::{UiAssetError, world_ui::MountedWorldSurface};

#[derive(Clone, Copy)]
pub(crate) struct WorldSurfaceSettings {
    pub(crate) visible: bool,
    #[cfg(feature = "wgpu")]
    pub(crate) interactive: bool,
    #[cfg(feature = "wgpu")]
    pub(crate) layers: Option<nara_render_data::RenderLayers>,
    #[cfg(all(feature = "wgpu", feature = "world-ui"))]
    pub(crate) billboard: crate::WorldUiBillboard,
}

impl Default for WorldSurfaceSettings {
    fn default() -> Self {
        Self {
            visible: true,
            #[cfg(feature = "wgpu")]
            interactive: true,
            #[cfg(feature = "wgpu")]
            layers: None,
            #[cfg(all(feature = "wgpu", feature = "world-ui"))]
            billboard: crate::WorldUiBillboard::None,
        }
    }
}

/// Identity of a mounted UI document in an app.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct UiId(pub(crate) u64);

impl UiId {
    /// Numeric identity used by inspection reports and input receipts.
    pub const fn raw(self) -> u64 {
        self.0
    }

    pub(crate) fn allocate() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        Self(NEXT.fetch_add(1, Ordering::Relaxed))
    }
}

/// The destination and coordinate space of an authored UI document.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum UiSurfaceMode {
    ScreenOverlay {
        target: RenderTarget,
    },
    Offscreen(Handle<RenderImage2d>),
    WorldSpace3d {
        transform: Mat4,
        size_meters: Vec2,
        resolution: Extent2d,
        double_sided: bool,
        depth_test: bool,
    },
}

/// Controls whether a surface's layout uses the window's safe-area insets.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum UiSafeAreaMode {
    #[default]
    ApplyInsets,
    IgnoreInsets,
}

pub(crate) fn resolve_target(target: RenderTarget, primary: Option<WindowId>) -> RenderTarget {
    target
        .window_id(primary)
        .map_or(target, RenderTarget::Window)
}

impl UiSurfaceMode {
    pub(crate) fn overlay_target(self, primary: Option<WindowId>) -> Option<RenderTarget> {
        match self {
            Self::ScreenOverlay { target } => Some(resolve_target(target, primary)),
            Self::Offscreen(image) => Some(RenderTarget::Image(image)),
            Self::WorldSpace3d { .. } => None,
        }
    }

    /// Intersects a world-space panel in the same coordinate space used for painting.
    /// The result contains the document's logical point and the distance along the ray.
    /// Use that distance to resolve occlusion against the scene's picking results.
    #[must_use]
    pub fn intersect_world_ray(self, ray: Ray3d) -> Option<WorldUiHit> {
        self.project_world_ray(ray, true)
    }

    pub(crate) fn project_world_ray(self, ray: Ray3d, clipped: bool) -> Option<WorldUiHit> {
        let (surface, double_sided) = self.world_surface()?;
        let quad = WorldUiQuad::from_surface(surface)?;
        let ray = Ray3 {
            origin: ray.origin().to_array(),
            dir: ray.direction().to_array(),
        };
        if clipped {
            quad.pick(ray, (!double_sided).then_some(WorldUiFace::Back))
        } else {
            quad.project_capture(ray)
        }
    }

    pub(crate) fn world_surface(self) -> Option<(UiSurface, bool)> {
        self.world_surface_with_raster_scale(1.0)
    }

    pub(crate) fn world_surface_with_raster_scale(
        self,
        raster_scale: f32,
    ) -> Option<(UiSurface, bool)> {
        let Self::WorldSpace3d {
            transform,
            size_meters,
            resolution,
            double_sided,
            ..
        } = self
        else {
            return None;
        };
        if !size_meters.is_finite() || size_meters.min_element() <= 0.0 || resolution.is_empty() {
            return None;
        }
        world_panel_normal(transform)?;
        let (width, height) = (resolution.width as f32, resolution.height as f32);
        let scale = Vec3::new(size_meters.x / width, size_meters.y / height, 1.0);
        let surface = UiSurface::WorldSpace3D {
            width,
            height,
            pixels_per_unit: 1.0,
            raster_scale,
            model_matrix: (transform * Mat4::from_scale(scale)).to_cols_array_2d(),
        };
        WorldUiQuad::from_surface(surface)?;
        Some((surface, double_sided))
    }
}

pub(crate) fn world_panel_normal(transform: Mat4) -> Option<Vec3> {
    if !transform.is_finite() {
        return None;
    }
    let right = transform.x_axis.truncate().as_dvec3();
    let up = transform.y_axis.truncate().as_dvec3();
    right
        .cross(up)
        .try_normalize()
        .map(|normal| normal.as_vec3())
}

/// The GPU work attributed to one UI surface.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct UiFrameWork {
    pub new_buffers: isize,
    pub new_textures: isize,
    pub instance_upload_bytes: u64,
    pub atlas_upload_bytes: u64,
    pub draw_calls: u32,
    pub glyphs: usize,
    pub atlas_rasterizations: u32,
    pub atlas_pages: usize,
    pub atlas_bytes: u64,
    pub glyph_evictions: u32,
    pub reclaimed_tiles: u32,
    pub deferred_glyph_rasters: u32,
    pub has_deferred_glyphs: bool,
    pub glyph_atlas_pressure: crate::UiGlyphAtlasPressure,
}

/// The window and frame that presented this surface's current input geometry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UiPresentation {
    pub window: WindowId,
    pub frame_index: u64,
    pub work: UiFrameWork,
}

/// An action emitted by a specific document. `name` identifies a trigger or host data path.
#[derive(Debug, Clone, Message)]
pub struct UiActionEvent {
    pub ui: UiId,
    pub name: Option<String>,
    pub action: UiAction,
}

#[cfg(feature = "wgpu")]
#[derive(Default)]
pub(crate) struct UiFlag(std::sync::atomic::AtomicBool);
#[cfg(feature = "wgpu")]
impl UiFlag {
    pub(crate) fn get(&self) -> bool {
        self.0.load(Ordering::Acquire)
    }
    pub(crate) fn set(&self, value: bool) {
        self.0.store(value, Ordering::Release);
    }
}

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
            include_bytes!("../tests/fixtures/control_reload.fretb"),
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
/// The game UI service, installed as a main-thread ECS resource by the UI plugin.
#[derive(Default)]
pub struct Ui {
    pub(crate) causal: crate::UiCausalState,
    pub(crate) active_scopes: crate::collection::ActiveScopes,
    pub(crate) surfaces: Arc<SurfaceStore>,
    #[cfg(feature = "world-ui")]
    pub(crate) world_mounts: BTreeMap<Entity, MountedWorldSurface>,
    pub(crate) overlay_mounts: BTreeMap<Entity, UiId>,
    fallback_fonts: Vec<FontFace>,
    #[cfg(feature = "wgpu")]
    pub(crate) default_text_settings: crate::UiTextRenderSettings,
    #[cfg(feature = "wgpu")]
    pub(crate) detached_routes: std::cell::RefCell<BTreeSet<WindowId>>,
    mount_order: u64,
    #[cfg(feature = "wgpu")]
    pub(crate) gpu_contract_changed: Arc<UiFlag>,
    #[cfg(all(feature = "wgpu", feature = "ui-inspect"))]
    pub(crate) overlays_installed: Arc<UiFlag>,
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

    /// Returns the rendered panel geometry for the exact target, view, and presentation.
    /// A window target uses its resolved `WindowId`. An RTT target uses its rendered image handle.
    #[cfg(feature = "wgpu")]
    #[must_use]
    pub fn world_presentation(
        &self,
        id: UiId,
        target: RenderTarget,
        view: RenderViewId,
        stamp: RenderPresentationStamp,
    ) -> Option<WorldUiPresentation> {
        self.surfaces
            .borrow()
            .get(&id)?
            .world_presentation(target, view, stamp)
            .copied()
    }

    /// Discards hit geometry when a host that owns its RTT targets retires an image.
    #[cfg(feature = "wgpu")]
    pub fn retire_world_image(&mut self, image: Handle<RenderImage2d>) {
        for surface in self.surfaces.borrow_mut().values_mut() {
            #[cfg(feature = "ui-inspect")]
            surface.retire_inspection(RenderTarget::Image(image), None);
            surface.world_images.remove(&image);
        }
    }

    #[cfg(all(
        feature = "wgpu",
        any(feature = "world-ui", all(test, feature = "ui-inspect"))
    ))]
    pub(crate) fn retire_expired_world_images(&mut self) {
        for surface in self.surfaces.borrow_mut().values_mut() {
            #[cfg(feature = "ui-inspect")]
            if surface
                .inspected_frame
                .as_ref()
                .and_then(|frame| frame.registration.as_ref())
                .is_some_and(|reg| !reg.is_live())
            {
                surface.inspected_frame = None;
            }
            surface.world_images.retain(|_, target| target.is_live());
        }
    }

    /// Returns the live mount of a synced world panel.
    #[cfg(feature = "world-ui")]
    pub fn world_ui_id(&self, entity: Entity) -> Option<UiId> {
        let id = self.world_mounts.get(&entity)?.id?;
        self.surfaces.borrow().contains_key(&id).then_some(id)
    }

    /// Returns the error from the most recent attempt to instantiate a world panel's asset.
    #[cfg(feature = "world-ui")]
    pub fn world_ui_mount_error(&self, entity: Entity) -> Option<&UiAssetError> {
        Some(&self.world_mounts.get(&entity)?.error.as_ref()?.1)
    }

    /// Higher screen overlays paint later and take pointer priority. Equal layers use mount order.
    pub fn set_overlay_z_order(&mut self, id: UiId, z_order: i32) -> bool {
        let mut surfaces = self.surfaces.borrow_mut();
        let Some(surface) = surfaces.get_mut(&id) else {
            return false;
        };
        surface.overlay_z_order = z_order;
        true
    }

    pub fn overlay_z_order(&self, id: UiId) -> i32 {
        self.surfaces
            .borrow()
            .get(&id)
            .map_or(0, |surface| surface.overlay_z_order)
    }

    pub fn set_safe_area_mode(&mut self, id: UiId, mode: UiSafeAreaMode) -> bool {
        let mut surfaces = self.surfaces.borrow_mut();
        let Some(surface) = surfaces.get_mut(&id) else {
            return false;
        };
        surface.safe_area_mode = mode;
        true
    }

    /// Overrides the initial target of this document's component bindings. `None` clears their
    /// projected fields and suspends edits. Resource bindings keep their original sources.
    pub fn set_bound_entity(&mut self, id: UiId, entity: Option<Entity>) -> bool {
        let mut surfaces = self.surfaces.borrow_mut();
        let Some(surface) = surfaces.get_mut(&id) else {
            return false;
        };
        if surface.bound_entity != Some(entity) {
            surface.document.inner.collections.generation = crate::collection::identity();
            surface.bound_entity = Some(entity);
            surface.binding_generation = surface.binding_generation.wrapping_add(1);
        }
        true
    }

    pub(crate) fn bound_entity(&self, id: UiId) -> Option<Option<Entity>> {
        self.surfaces.borrow().get(&id)?.bound_entity
    }

    pub(crate) fn binding_generation(&self, id: UiId) -> u64 {
        self.surfaces
            .borrow()
            .get(&id)
            .map_or(0, |surface| surface.binding_generation)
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

    pub fn set_surface(&mut self, id: UiId, mode: UiSurfaceMode) -> bool {
        let mut surfaces = self.surfaces.borrow_mut();
        let Some(surface) = surfaces.get_mut(&id) else {
            return false;
        };
        if mode != surface.mode {
            #[cfg(feature = "wgpu")]
            surface.invalidate_world_input();
            surface.document.inner.collections.generation = crate::collection::identity();
            surface.mode = mode;
            surface.presented = None;
            #[cfg(feature = "wgpu")]
            {
                surface.screen_owner = None;
            }
        }
        true
    }

    #[cfg(feature = "world-ui")]
    pub(crate) fn claim_world_surface(&mut self, id: UiId, entity: Entity) -> Option<UiId> {
        let mut surfaces = self.surfaces.borrow_mut();
        let surface = surfaces.get_mut(&id)?;
        if surface.world_entity.is_some_and(|owner| owner != entity) {
            return None;
        }
        surface.world_entity = Some(entity);
        Some(id)
    }

    #[cfg(feature = "world-ui")]
    pub(crate) fn unmount_if_unclaimed(&mut self, id: UiId) {
        let unclaimed = self
            .surfaces
            .borrow()
            .get(&id)
            .is_some_and(|surface| surface.world_entity.is_none());
        if unclaimed {
            self.unmount(id);
        }
    }

    #[cfg(any(feature = "world-ui", all(test, feature = "wgpu")))]
    pub(crate) fn sync_world_surface(
        &mut self,
        id: UiId,
        mode: UiSurfaceMode,
        settings: WorldSurfaceSettings,
    ) {
        if !matches!(
            self.surface_mode(id),
            Some(UiSurfaceMode::WorldSpace3d { .. })
        ) {
            self.set_surface(id, mode);
        }
        if let Some(surface) = self.surfaces.borrow_mut().get_mut(&id) {
            if !settings.visible {
                surface.presented = None;
            }
            #[cfg(feature = "wgpu")]
            if surface.world.visible && !settings.visible
                || surface.world.interactive && !settings.interactive
            {
                surface.invalidate_world_input();
            }
            // Pose and layer changes affect the next draw. Retain each target's
            // clickable geometry until its replacement is actually presented.
            surface.mode = mode;
            surface.world = settings;
        }
    }
}

#[cfg(feature = "wgpu")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ScreenReceipt {
    pub stamp: RenderPresentationStamp,
    pub binding: u64,
    pub layout: u64,
    pub native: Option<nara_window::backend::WindowPresentationStamp>,
}

#[cfg(all(test, feature = "wgpu"))]
impl ScreenReceipt {
    pub(crate) fn fixture(frame_index: u64, binding: u64, layout: u64) -> Self {
        static GENERATION: std::sync::OnceLock<nara_render_core::RenderFrameSourceGeneration> =
            std::sync::OnceLock::new();
        Self {
            stamp: RenderPresentationStamp {
                source_generation: *GENERATION.get_or_init(|| {
                    nara_render_core::RenderFrameSourceGeneration::try_acquire().unwrap()
                }),
                frame_index,
                submission_id: None,
            },
            binding,
            layout,
            native: None,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SurfaceRole {
    Game,
    WorldHud,
}

impl Surface {
    /// Decorative markers have no interaction, diagnostic, or accessibility tree.
    pub(crate) fn is_internal_world_hud(&self) -> bool {
        self.role == SurfaceRole::WorldHud
    }
}

pub(crate) struct Surface {
    role: SurfaceRole,
    pub(crate) document: UiDocument,
    pub(crate) mode: UiSurfaceMode,
    pub(crate) source_contract: crate::UiDataSource,
    pub(crate) contract_revision: u64,
    pub(crate) missing_sources: std::collections::BTreeSet<std::sync::Arc<str>>,
    #[cfg(feature = "wgpu")]
    pub(crate) gpu_contract_changed: Arc<UiFlag>,
    #[cfg(all(feature = "wgpu", feature = "ui-inspect"))]
    pub(crate) overlays_installed: Arc<UiFlag>,
    pub(crate) overlay_z_order: i32,
    #[cfg(any(feature = "wgpu", feature = "a11y"))]
    mount_order: u64,
    pub(crate) safe_area_mode: UiSafeAreaMode,
    bound_entity: Option<Option<Entity>>,
    pub(crate) binding_generation: u64,
    #[cfg(feature = "world-ui")]
    world_entity: Option<Entity>,
    pub(crate) world: WorldSurfaceSettings,
    pub(crate) presented: Option<UiPresentation>,
    #[cfg(feature = "wgpu")]
    pub(crate) screen_receipt: Option<ScreenReceipt>,
    #[cfg(all(feature = "wgpu", feature = "ui-inspect"))]
    pub(crate) inspected_frame: Option<InspectedFrame>,
    #[cfg(feature = "wgpu")]
    pub(crate) world_presented: BTreeMap<WindowId, WorldTargetPresentation>,
    #[cfg(feature = "wgpu")]
    pub(crate) world_images: HashMap<Handle<RenderImage2d>, WorldTargetPresentation>,
    #[cfg(feature = "wgpu")]
    pub(crate) world_focus: Option<(WindowId, RenderViewId)>,
    #[cfg(feature = "wgpu")]
    pub(crate) world_input_revision: u64,
    pub(crate) work: UiFrameWork,
    #[cfg(feature = "wgpu")]
    pub(crate) text_settings: crate::UiTextRenderSettings,
    #[cfg(feature = "wgpu")]
    pub(crate) effective_atlas_budget: crate::GlyphAtlasBudget,
    #[cfg(feature = "wgpu")]
    pub(crate) reclaim_glyph_atlas: bool,
    #[cfg(feature = "wgpu")]
    pub(crate) prewarm_batch: Option<std::num::NonZeroU32>,
    pub(crate) asset: Option<crate::mounted_asset::MountedAsset>,
    pub(crate) reload_error: Option<String>,
    #[cfg(feature = "wgpu")]
    pub(crate) pending_patch: Option<crate::mounted_asset::UiBundlePatch>,
    #[cfg(feature = "wgpu")]
    pub(crate) routing: crate::input_route::RouteState,
    #[cfg(feature = "wgpu")]
    pub(crate) route_owner: Option<(WindowId, nara_input::InputSeatId)>,
    #[cfg(feature = "wgpu")]
    pub(crate) screen_owner: Option<WindowId>,
    #[cfg(feature = "wgpu")]
    pub(crate) ime_client: Option<(
        fret_core::OccupantId,
        fret_core::NodeId,
        nara_window::WindowImeClient,
    )>,
}

#[cfg(all(feature = "wgpu", feature = "ui-inspect"))]
pub(crate) struct InspectedFrame {
    pub target: RenderTarget,
    pub stamp: RenderPresentationStamp,
    pub layout_revision: u64,
    pub registration: Option<RenderImageRegistration>,
}

#[cfg(all(feature = "wgpu", feature = "ui-inspect"))]
impl Surface {
    pub(crate) fn retire_inspection(
        &mut self,
        target: RenderTarget,
        stamp: Option<RenderPresentationStamp>,
    ) {
        if self
            .inspected_frame
            .as_ref()
            .is_some_and(|frame| frame.target == target && stamp.is_none_or(|s| s == frame.stamp))
        {
            self.inspected_frame = None;
        }
    }
}

#[cfg(feature = "ui-inspect")]
impl Surface {
    pub(crate) fn inspection_geometry(&self) -> (Option<u64>, bool) {
        let pending = self.document.geometry_unprepared();
        #[cfg(feature = "wgpu")]
        if self.overlays_installed.get() || self.document.has_consumed_extraction() {
            let frame = self
                .inspected_frame
                .as_ref()
                .filter(|frame| match frame.target {
                    RenderTarget::Image(image) => {
                        frame
                            .registration
                            .as_ref()
                            .is_none_or(RenderImageRegistration::is_live)
                            && (!matches!(self.mode, UiSurfaceMode::WorldSpace3d { .. })
                                || !self.world.interactive
                                || self.world_images.get(&image).is_some_and(|entry| {
                                    entry.stamp == frame.stamp
                                        && entry.is_live()
                                        && !entry.views.is_empty()
                                }))
                    }
                    RenderTarget::Window(window) => self.presented.is_some_and(|p| {
                        p.window == window && p.frame_index == frame.stamp.frame_index
                    }),
                    RenderTarget::PrimaryWindow => false,
                });
            return (
                frame.map(|f| f.stamp.frame_index),
                pending
                    || frame.is_none_or(|f| f.layout_revision != self.document.layout_revision()),
            );
        }
        (None, pending)
    }
}

#[cfg(feature = "wgpu")]
/// A world panel's quad and projection for a successfully presented view.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct WorldUiPresentation {
    /// The projection and viewport used to render the panel.
    pub view: ExtractedView,
    /// The panel mode used by both painting and world-ray intersection.
    pub mode: UiSurfaceMode,
    /// GPU work attributed to this view's draw of the panel.
    pub work: UiFrameWork,
    pub(crate) layout_revision: u64,
    /// Frozen sort key used by the painter for panels without depth testing.
    pub(crate) painter_depth: f64,
}

#[cfg(feature = "wgpu")]
pub(crate) struct WorldTargetPresentation {
    pub(crate) stamp: RenderPresentationStamp,
    pub(crate) views: Vec<WorldUiPresentation>,
    registration: Option<RenderImageRegistration>,
}

#[cfg(feature = "wgpu")]
impl WorldTargetPresentation {
    fn is_live(&self) -> bool {
        self.registration
            .as_ref()
            .is_none_or(RenderImageRegistration::is_live)
    }
}

#[cfg(any(feature = "wgpu", feature = "a11y"))]
impl Surface {
    pub(crate) fn overlay_order(&self) -> (i32, u64) {
        (self.overlay_z_order, self.mount_order)
    }
}

#[cfg(feature = "wgpu")]
impl Surface {
    pub(crate) fn notify_gpu_contract(&self, previous: u64) {
        if self.document.contract_revision() != previous {
            self.gpu_contract_changed.set(true);
        }
    }

    pub(crate) fn has_interactive_modal(&self) -> bool {
        let tree = self.document.tree();
        let root = self.document.root();
        tree.surface_layers(root).any(|layer| {
            matches!(
                layer.kind,
                fret_core::behaviors::LayerKind::Modal | fret_core::behaviors::LayerKind::Menu
            ) && tree.eligibility(layer.root).is_focus_eligible()
        })
    }

    pub(crate) fn invalidate_world_input(&mut self) {
        #[cfg(feature = "ui-inspect")]
        {
            self.inspected_frame = None;
        }
        self.world_input_revision = self.world_input_revision.wrapping_add(1);
        self.world_focus = None;
        self.world_images.clear();
        if !self.world_presented.is_empty() {
            self.world_presented.clear();
            self.document.blur_world_input();
        }
    }

    pub(crate) fn retire_world_window(&mut self, window: WindowId) {
        #[cfg(feature = "ui-inspect")]
        self.retire_inspection(RenderTarget::Window(window), None);
        if self.world_presented.remove(&window).is_some()
            && (self.world_presented.is_empty()
                || self.world_focus.is_some_and(|(owner, _)| owner == window))
        {
            self.world_focus = None;
            self.document.blur_world_input();
        }
    }

    pub(crate) fn clear_world_target_views(&mut self, target: RenderTarget) {
        let entry = match target {
            RenderTarget::Window(window) => self.world_presented.get_mut(&window),
            RenderTarget::Image(image) => self.world_images.get_mut(&image),
            RenderTarget::PrimaryWindow => None,
        };
        if let Some(entry) = entry {
            entry.views.clear();
        }
    }

    pub(crate) fn publish_world_view(
        &mut self,
        target: RenderTarget,
        stamp: RenderPresentationStamp,
        view: WorldUiPresentation,
        registration: Option<&RenderImageRegistration>,
    ) {
        let empty = || WorldTargetPresentation {
            stamp,
            views: Vec::new(),
            registration: registration.cloned(),
        };
        let current = match target {
            RenderTarget::Window(window) => {
                self.world_presented.entry(window).or_insert_with(empty)
            }
            RenderTarget::Image(image) => {
                self.world_images.retain(|_, target| target.is_live());
                self.world_images.entry(image).or_insert_with(empty)
            }
            RenderTarget::PrimaryWindow => return,
        };
        if current.stamp != stamp {
            current.views.clear();
            current.stamp = stamp;
            current.registration = registration.cloned();
        }
        current.views.push(view);
    }

    pub(crate) fn retire_empty_world_target(&mut self, target: RenderTarget) {
        match target {
            RenderTarget::Window(window) => {
                if self
                    .world_presented
                    .get(&window)
                    .is_some_and(|current| current.views.is_empty())
                {
                    self.retire_world_window(window);
                } else if let Some((owner, view)) = self.world_focus
                    && owner == window
                    && self.world_presented.get(&window).is_some_and(|current| {
                        !current.views.iter().any(|item| item.view.id == view)
                    })
                {
                    self.world_focus = None;
                    self.document.blur_world_input();
                }
            }
            RenderTarget::Image(image) => {
                if self
                    .world_images
                    .get(&image)
                    .is_some_and(|current| current.views.is_empty())
                {
                    self.world_images.remove(&image);
                }
            }
            RenderTarget::PrimaryWindow => {}
        }
    }

    pub(crate) fn routes_world_window(&self, window: WindowId) -> bool {
        self.world_presented.contains_key(&window)
            && self.world_focus.is_none_or(|(owner, _)| owner == window)
    }

    pub(crate) fn world_focus_presentation(
        &self,
        window: WindowId,
        stamp: RenderPresentationStamp,
    ) -> Option<&WorldUiPresentation> {
        let presented = self.world_presented.get(&window)?;
        if presented.stamp != stamp || !self.routes_world_window(window) {
            return None;
        }
        let mut views = presented
            .views
            .iter()
            .filter(|view| view.layout_revision == self.document.settled_layout_revision());
        self.world_focus
            .and_then(|(_, id)| views.clone().find(|view| view.view.id == id))
            .or_else(|| views.next())
    }

    pub(crate) fn world_presentation(
        &self,
        target: RenderTarget,
        view: RenderViewId,
        stamp: RenderPresentationStamp,
    ) -> Option<&WorldUiPresentation> {
        let presented = match target {
            RenderTarget::Window(window) => self.world_presented.get(&window),
            RenderTarget::Image(image) => self.world_images.get(&image),
            RenderTarget::PrimaryWindow => None,
        }?;
        if presented.stamp != stamp || !presented.is_live() {
            return None;
        }
        presented.views.iter().find(|candidate| {
            candidate.view.id == view
                && candidate.layout_revision == self.document.settled_layout_revision()
        })
    }
}
