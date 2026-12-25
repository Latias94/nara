//! Extraction scratch shared by headless systems and the runtime frame host.
use crate::RenderViewId;
use nara_ecs::{Entity, Resource};

#[derive(Resource, Default)]
pub struct MergedCameraViews {
    pub generation: u64,
    pub cameras: Vec<(RenderViewId, Entity)>,
}
use nara_ecs::World;
use std::{
    any::{Any, TypeId},
    collections::HashMap,
    sync::Arc,
};

type Values<T> = Arc<HashMap<RenderViewId, Arc<T>>>;

/// Extraction writes to pending storage. Readers see only the last successful submission.
#[derive(Resource, Debug)]
pub struct ViewOverrides<T: Send + Sync + 'static> {
    pending_generation: Option<u64>,
    pending: Values<T>,
    committed_generation: u64,
    committed: Values<T>,
}
impl<T: Send + Sync + 'static> Default for ViewOverrides<T> {
    fn default() -> Self {
        Self {
            pending_generation: None,
            pending: Default::default(),
            committed_generation: 0,
            committed: Default::default(),
        }
    }
}
impl<T: Send + Sync + 'static> ViewOverrides<T> {
    pub fn begin(&mut self, generation: u64) {
        self.pending_generation = Some(generation);
        self.pending = Default::default();
    }
    pub fn generation(&self) -> u64 {
        self.committed_generation
    }
    pub fn pending_generation(&self) -> Option<u64> {
        self.pending_generation
    }
    pub fn insert(&mut self, id: RenderViewId, value: T) {
        Arc::make_mut(&mut self.pending).insert(id, Arc::new(value));
    }
    pub fn pending(&self, id: RenderViewId) -> Option<&T> {
        self.pending.get(&id).map(Arc::as_ref)
    }
    pub fn get(&self, id: RenderViewId) -> Option<&T> {
        self.committed.get(&id).map(Arc::as_ref)
    }
    pub fn get_at(&self, generation: u64, id: RenderViewId) -> Option<&T> {
        self.get(id).filter(|_| self.generation() == generation)
    }
    pub fn discard(&mut self, generation: u64) {
        if self.pending_generation == Some(generation) {
            self.pending_generation = None;
            self.pending = Default::default();
        }
    }
    pub fn commit(&mut self, generation: u64) -> bool {
        if self.pending_generation != Some(generation) || generation <= self.committed_generation {
            return false;
        }
        self.committed_generation = generation;
        self.committed = std::mem::take(&mut self.pending);
        self.pending_generation = None;
        true
    }
}

/// A type-erased set of immutable tables. Cloning a packet shares its exact capture.
#[derive(Resource, Clone, Default, Debug)]
pub struct OverrideSnapshot {
    generation: u64,
    tables: HashMap<TypeId, FrozenTable>,
    finished: Arc<std::sync::atomic::AtomicBool>,
}
#[derive(Clone, Debug)]
struct FrozenTable {
    values: Arc<dyn Any + Send + Sync>,
    finish: fn(&mut World, &FrozenTable, u64, bool),
}
impl PartialEq for OverrideSnapshot {
    fn eq(&self, other: &Self) -> bool {
        self.generation == other.generation
            && self.tables.len() == other.tables.len()
            && self.tables.iter().all(|(id, t)| {
                other
                    .tables
                    .get(id)
                    .is_some_and(|b| Arc::ptr_eq(&t.values, &b.values))
            })
    }
}
impl OverrideSnapshot {
    pub fn new(generation: u64) -> Self {
        Self {
            generation,
            ..Default::default()
        }
    }
    pub fn generation(&self) -> u64 {
        self.generation
    }
    pub fn capture<T: Send + Sync + 'static>(&mut self, table: &ViewOverrides<T>) {
        if table.pending_generation() != Some(self.generation) {
            return;
        }
        self.tables.insert(
            TypeId::of::<T>(),
            FrozenTable {
                values: table.pending.clone(),
                finish: |world, table, generation, success| {
                    let Some(mut live) = world.get_resource_mut::<ViewOverrides<T>>() else {
                        return;
                    };
                    if success && generation > live.generation() {
                        live.committed = table
                            .values
                            .clone()
                            .downcast()
                            .expect("captured override type");
                        live.committed_generation = generation;
                    }
                    live.discard(generation);
                },
            },
        );
    }
    pub fn get<T: Send + Sync + 'static>(&self, id: RenderViewId) -> Option<&T> {
        self.tables
            .get(&TypeId::of::<T>())?
            .values
            .downcast_ref::<HashMap<RenderViewId, Arc<T>>>()?
            .get(&id)
            .map(Arc::as_ref)
    }
    /// Share frozen values but start a fresh outcome for each frame build.
    #[cfg(feature = "runtime")]
    pub(crate) fn attempt(&self) -> Self {
        Self {
            finished: Default::default(),
            ..self.clone()
        }
    }
    pub fn finish(&self, world: &mut World, success: bool) -> bool {
        // Cloned packets share one outcome per submission attempt.
        if self
            .finished
            .swap(true, std::sync::atomic::Ordering::AcqRel)
        {
            return false;
        }
        for table in self.tables.values() {
            (table.finish)(world, table, self.generation, success);
        }
        true
    }
}

/// Crosses the camera-data boundary without importing the native window host.
#[derive(Resource, Default)]
pub struct CameraCanvasInputs {
    pub declarations: Vec<(Entity, crate::RenderTarget, crate::PixelArtPreset2d)>,
    pub failed: bool,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, nara_ecs::SystemSet)]
pub enum CameraCanvasSet {
    Collect,
    Resolve,
    Merge,
    Freeze,
}

/// The base camera views are ready before controllers publish lens or pose overrides.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, nara_ecs::SystemSet)]
pub enum FlatViewSet {
    PrepareViews,
    PrepareOverrides,
}

/// Ordering seam for presentation-only camera producers.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, nara_ecs::SystemSet)]
pub enum PbrViewSet {
    PrepareOverrides,
    ExtractViews,
}

/// The eligible orthographic views for the current extraction, before shot overrides.
#[derive(Default, Resource)]
pub struct PreparedFlatViews {
    views: Vec<crate::ExtractedView>,
    without_parallax: Vec<RenderViewId>,
    ready: bool,
}

impl PreparedFlatViews {
    /// Clears the prepared views and marks this extraction incomplete until collection succeeds.
    pub fn reset(&mut self) {
        self.ready = false;
        self.without_parallax.clear();
        self.views.clear();
    }

    /// Appends a prepared orthographic view and records whether parallax is enabled.
    pub fn push(&mut self, view: crate::ExtractedView, parallax: bool) {
        if !parallax {
            self.without_parallax.push(view.id);
        }
        self.views.push(view);
    }

    /// Marks the collected views ready for downstream override and extraction systems.
    pub fn mark_ready(&mut self) {
        self.ready = true;
    }

    /// Returns whether view preparation succeeded for the current extraction.
    #[must_use]
    pub fn is_ready(&self) -> bool {
        self.ready
    }

    /// Parallax is enabled by default for manually supplied views.
    #[must_use]
    pub fn parallax_enabled(&self, id: RenderViewId) -> bool {
        !self.without_parallax.contains(&id)
    }

    /// IDs excluded from parallax in this extraction, for CPU presentation consumers.
    #[must_use]
    pub fn views_without_parallax(&self) -> &[RenderViewId] {
        &self.without_parallax
    }

    pub fn iter(&self) -> impl Iterator<Item = &crate::ExtractedView> {
        self.views.iter()
    }
}

/// Window and image target extents captured by the runtime canvas resolver.
///
/// Headless view producers read this resource when present and fall back to explicit camera
/// viewports when absent, keeping them free of `nara_window`.
#[derive(Debug, Default, Clone, Resource)]
pub struct ResolvedViewExtents {
    #[cfg_attr(not(feature = "runtime"), allow(dead_code))]
    pub(crate) primary_window: Option<nara_core::WindowId>,
    #[cfg_attr(not(feature = "runtime"), allow(dead_code))]
    pub(crate) window_extents: HashMap<nara_core::WindowId, Option<crate::Extent2d>>,
    #[cfg_attr(not(feature = "runtime"), allow(dead_code))]
    pub(crate) image_extents: HashMap<nara_asset_core::AssetHandleId, crate::Extent2d>,
    #[cfg_attr(not(feature = "runtime"), allow(dead_code))]
    pub(crate) canvas_extent: Option<crate::Extent2d>,
    #[cfg_attr(not(feature = "runtime"), allow(dead_code))]
    pub(crate) canvas_failed: bool,
}

impl ResolvedViewExtents {
    /// Returns whether canvas preparation or resolution failed for this extraction.
    #[must_use]
    pub const fn canvas_failed(&self) -> bool {
        self.canvas_failed
    }

    /// Resolves a camera's pixel or normalized viewport against the captured target extents.
    #[must_use]
    pub fn resolve_camera_viewport(
        &self,
        target: crate::RenderTarget,
        viewport: Option<crate::ViewportRect>,
        normalized: Option<crate::NormalizedViewport>,
    ) -> Option<crate::ViewportRect> {
        if normalized.is_some() && viewport.is_some() {
            return None;
        }
        let rect = self.resolve_viewport(target, viewport)?;
        match normalized {
            Some(edges) => edges.resolve(rect.extent()),
            None => Some(rect),
        }
    }

    #[must_use]
    fn resolve_viewport(
        &self,
        target: crate::RenderTarget,
        viewport: Option<crate::ViewportRect>,
    ) -> Option<crate::ViewportRect> {
        let extent = match target {
            crate::RenderTarget::Image(handle) => self.image_extents.get(&handle.id()).copied(),
            target => {
                let id = target.window_id(self.primary_window)?;
                match self.window_extents.get(&id).copied() {
                    Some(None) => return None,
                    Some(Some(window_extent)) => Some(self.canvas_extent.unwrap_or(window_extent)),
                    None => None,
                }
            }
        };
        match (extent, viewport) {
            (Some(extent), Some(rect)) => crate::ViewportRect::new(
                rect.physical_x,
                rect.physical_y,
                rect.physical_width
                    .min(extent.width.saturating_sub(rect.physical_x)),
                rect.physical_height
                    .min(extent.height.saturating_sub(rect.physical_y)),
            ),
            (Some(extent), None) => crate::ViewportRect::from_extent(extent),
            (None, viewport) => viewport.filter(|viewport| !viewport.extent().is_empty()),
        }
    }
}
