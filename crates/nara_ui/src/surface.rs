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

mod store;
pub(crate) use store::SurfaceStore;
#[cfg(feature = "wgpu")]
mod world_presentation;
#[cfg(feature = "wgpu")]
use world_presentation::WorldTargetPresentation;
#[cfg(feature = "wgpu")]
pub use world_presentation::WorldUiPresentation;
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

#[cfg(any(feature = "wgpu", feature = "a11y"))]
impl Surface {
    pub(crate) fn overlay_order(&self) -> (i32, u64) {
        (self.overlay_z_order, self.mount_order)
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
}

#[cfg(feature = "wgpu")]
impl Surface {
    pub(crate) fn notify_gpu_contract(&self, previous: u64) {
        if self.document.contract_revision() != previous {
            self.gpu_contract_changed.set(true);
        }
    }
}
