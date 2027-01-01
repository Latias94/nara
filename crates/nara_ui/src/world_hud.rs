//! Shared, screen-aligned game HUD. Offsets and velocities are in world units.
//! A 2D view ignores Z. Anchors use window points or offscreen target pixels.
//! Element sizes are physical pixels, independent of the world canvas scale.
use fret_data::runtime::BundleError;
use nara_window::{PrimaryWindowId, Window};
use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
};

use nara_app::{App, CoreStage, FrameCleanup, FrameCleanupSet, PluginError, VirtualTime};
use nara_core::{Color, Vec2, Vec3, WindowId};
use nara_ecs::{
    Commands, Component, Entity, IntoScheduleConfigs, Local, ParamSet, Query, Res, ResMut,
    Resource, With, World, bevy_ecs::query::Or,
};
use nara_render_core::{
    ExtractedView, ExtractedViews, RenderTarget, RenderViewId, ViewMapping, WorldCanvasFrame,
    view::{RenderExtractSet, ViewEntityTransform2d},
};
use nara_scene::spatial::{
    GlobalTransform, InheritedVisibility, SpatialConsumerSet, SpatialExtractSet,
};

use crate::{
    FretBundle, RenderLayers, Ui, UiDocument, UiId, UiSafeAreaMode, UiSurfaceMode, UiValue,
    binding::{self, UiBindingSet, project_world_hud},
    surface::resolve_target,
};

#[derive(Component, Debug, Clone)]
pub struct WorldLabel {
    pub text: Arc<str>,
    pub offset: Vec3,
    pub max_distance: f32,
    pub screen_size: f32,
    pub color: Color,
    pub visible: bool,
}

impl WorldLabel {
    pub fn new(text: impl Into<Arc<str>>) -> Self {
        Self {
            text: text.into(),
            offset: Vec3::ZERO,
            max_distance: f32::INFINITY,
            screen_size: 16.0,
            color: Color::WHITE,
            visible: true,
        }
    }
}

#[derive(Component, Debug, Clone, Copy)]
pub struct WorldBar {
    pub value: f32,
    pub width: f32,
    pub height: f32,
    pub offset: Vec3,
    pub fill_color: Color,
    pub background_color: Color,
    pub max_distance: f32,
    pub visible: bool,
}

impl WorldBar {
    pub fn health() -> Self {
        Self {
            value: 1.0,
            width: 72.0,
            height: 6.0,
            offset: Vec3::ZERO,
            fill_color: Color::srgb(0.22, 0.85, 0.44),
            background_color: Color::BLACK.with_alpha(0.7),
            max_distance: f32::INFINITY,
            visible: true,
        }
    }

    pub fn fraction(&self) -> f32 {
        if self.value.is_nan() {
            0.0
        } else {
            self.value.clamp(0.0, 1.0)
        }
    }
}

/// Moves relative to the host transform. Expiration removes only this component.
#[derive(Component, Debug, Clone)]
pub struct FloatingText {
    pub text: Arc<str>,
    pub color: Color,
    /// Font size in physical pixels.
    pub font_size: f32,
    pub velocity: Vec3,
    pub lifetime_secs: f32,
    pub elapsed_secs: f32,
    pub fade_out: bool,
}

impl FloatingText {
    pub fn new(text: impl Into<Arc<str>>) -> Self {
        Self {
            text: text.into(),
            color: Color::WHITE,
            font_size: 16.0,
            velocity: Vec3::Y,
            lifetime_secs: 1.0,
            elapsed_secs: 0.0,
            fade_out: true,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum WorldHudContent {
    Label {
        text: Arc<str>,
        color: Color,
        screen_size: f32,
    },
    Bar {
        value: f32,
        size: Vec2,
        fill_color: Color,
        background_color: Color,
    },
    FloatingText {
        text: Arc<str>,
        font_size: f32,
        color: Color,
    },
}

#[derive(Debug, Clone, PartialEq)]
pub struct ProjectedWorldHudItem {
    pub entity: Entity,
    pub view: RenderViewId,
    /// Camera captured with this view, including any subviews it owns.
    pub camera: Entity,
    pub target: RenderTarget,
    /// Clamped center in logical window points (target pixels for offscreen views).
    pub position: Vec2,
    pixels_per_point: f32,
    pub content: WorldHudContent,
}

// These are derived from authoritative rows. A failed publication must
// invalidate all cached views, including any previously presented stamp.
pub(crate) fn hud_cache<T: Default>(cache: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    cache.lock().unwrap_or_else(|error| {
        let mut guard = error.into_inner();
        *guard = T::default();
        cache.clear_poison();
        guard
    })
}

fn hud_cache_mut<T: Default>(cache: &mut Mutex<T>) -> &mut T {
    if cache.is_poisoned() {
        *cache = Mutex::default();
    }
    cache
        .get_mut()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

#[test]
fn poisoned_hud_caches_rebuild_from_empty_on_shared_and_exclusive_access() {
    for exclusive in [false, true] {
        let mut cache = Mutex::new(vec![1]);
        assert!(
            std::panic::catch_unwind(|| {
                let mut rows = cache.lock().unwrap();
                rows.push(2);
                panic!("incomplete rows");
            })
            .is_err()
        );
        if exclusive {
            assert!(hud_cache_mut(&mut cache).is_empty());
        } else {
            assert!(hud_cache(&cache).is_empty());
        }
        hud_cache(&cache).push(3);
        assert_eq!(*cache.lock().unwrap(), [3]);
    }
}

/// Candidate projections for binding and successful presentations for input consumers.
#[derive(Resource, Debug, Default)]
pub struct ProjectedWorldHud {
    generation: u64,
    items: Vec<ProjectedWorldHudItem>,
    target_rows: Mutex<TargetRows>,
    ranges: HashMap<RenderViewId, ViewRange>,
    next_view_key: u64,
    rows: Mutex<HashMap<RenderViewId, CachedRows>>,
    #[cfg(feature = "wgpu")]
    presented: Mutex<HashMap<RenderTarget, HudPresentation>>,
}

#[cfg(feature = "wgpu")]
use nara_render_core::{RenderFramePacket, RenderImageRegistration, RenderPresentationStamp};

#[cfg(feature = "wgpu")]
#[derive(Debug)]
pub(crate) struct HudPresentation {
    stamp: RenderPresentationStamp,
    registration: Option<RenderImageRegistration>,
    views: HashMap<RenderViewId, Arc<[ProjectedWorldHudItem]>>,
}

#[cfg(feature = "wgpu")]
impl ProjectedWorldHud {
    /// The last successfully displayed rows for this physical target and exact view.
    /// An empty slice denotes a visible view without labels. A stale stamp returns None.
    pub fn presented_items(
        &self,
        target: RenderTarget,
        view: RenderViewId,
        stamp: RenderPresentationStamp,
    ) -> Option<Arc<[ProjectedWorldHudItem]>> {
        let presentations = hud_cache(&self.presented);
        let current = presentations.get(&target)?;
        if current.stamp != stamp
            || current
                .registration
                .as_ref()
                .is_some_and(|registration| !registration.is_live())
        {
            return None;
        }
        current.views.get(&view).cloned()
    }

    pub(crate) fn capture(&self, frame: &RenderFramePacket) -> HudPresentation {
        let target = frame.target().logical_id();
        let views = frame
            .composited_views()
            .iter()
            .map(|view| {
                let rows = self
                    .items_for_view(view.id)
                    .iter()
                    .cloned()
                    .map(|mut item| {
                        item.target = target;
                        item
                    })
                    .collect();
                (view.id, rows)
            })
            .collect();
        HudPresentation {
            stamp: frame.presentation_stamp(),
            registration: frame.image_registration().cloned(),
            views,
        }
    }

    pub(crate) fn present(&self, target: RenderTarget, snapshot: HudPresentation) {
        let mut presented = hud_cache(&self.presented);
        presented.retain(|_, current| {
            current
                .registration
                .as_ref()
                .is_none_or(RenderImageRegistration::is_live)
        });
        presented.insert(target, snapshot);
    }

    pub(crate) fn retire(&self, target: RenderTarget, stamp: Option<RenderPresentationStamp>) {
        let mut presented = hud_cache(&self.presented);
        if stamp.is_none_or(|stamp| {
            presented
                .get(&target)
                .is_some_and(|current| current.stamp == stamp)
        }) {
            presented.remove(&target);
        }
    }

    pub(crate) fn clear_presentations(&self) {
        hud_cache(&self.presented).clear();
    }
}

#[derive(Default, Debug)]
struct TargetRows {
    primary: Option<WindowId>,
    lists: HashMap<(RenderTarget, Option<Entity>), UiValue>,
}

#[derive(Debug)]
struct ViewRange {
    range: std::ops::Range<usize>,
    // RenderViewId is opaque. Intern the full identity (including subview) while visible.
    key: u64,
}

fn matching_views(
    items: &[ProjectedWorldHudItem],
    target: RenderTarget,
    primary: Option<WindowId>,
    camera: Option<Entity>,
) -> impl Iterator<Item = &[ProjectedWorldHudItem]> {
    items.chunk_by(|a, b| a.view == b.view).filter(move |run| {
        resolve_target(run[0].target, primary) == target
            && camera.is_none_or(|id| run[0].camera == id)
    })
}

#[derive(Debug)]
struct CachedRows {
    scale: f32,
    value: UiValue,
}

impl ProjectedWorldHud {
    /// Revision of the published projections. Cache reads never advance it.
    pub fn generation(&self) -> u64 {
        self.generation
    }

    /// Current extraction in view, entity, then component order. These candidates
    /// can still be discarded. Use presented_items to pair a read with world input.
    pub fn items(&self) -> &[ProjectedWorldHudItem] {
        &self.items
    }

    /// Projection emits a contiguous run for each view, in extraction order.
    pub fn items_for_view(&self, view: RenderViewId) -> &[ProjectedWorldHudItem] {
        self.ranges
            .get(&view)
            .map_or(&[], |view| &self.items[view.range.clone()])
    }

    fn publish(&mut self, next: &mut Vec<ProjectedWorldHudItem>) {
        self.generation += 1;
        let targets = hud_cache_mut(&mut self.target_rows);
        // Compare ordered runs, including view additions, removals and retargeting.
        let primary = targets.primary;
        targets.lists.retain(|&(target, camera), _| {
            matching_views(&self.items, target, primary, camera)
                .eq(matching_views(next, target, primary, camera))
        });
        let cache = hud_cache_mut(&mut self.rows);
        let mut start = 0;
        for run in next.chunk_by(|a, b| a.view == b.view) {
            let view = run[0].view;
            let entry = self.ranges.entry(view).or_insert_with(|| {
                self.next_view_key += 1;
                ViewRange {
                    range: 0..0,
                    key: self.next_view_key,
                }
            });
            if &self.items[entry.range.clone()] != run {
                cache.remove(&view);
            }
            entry.range = start..start + run.len();
            start += run.len();
        }
        self.ranges.retain(|id, entry| {
            next.get(entry.range.start)
                .is_some_and(|item| item.view == *id)
        });
        cache.retain(|view, _| self.ranges.contains_key(view));
        std::mem::swap(&mut self.items, next);
    }

    /// One keyed Fret list per view. Divide physical pixels by the overlay's scale.
    /// Declare the Fret struct in wire order: id and kind (String), x and y (Number),
    /// text (String), color (Color), font_size, width, height and value (Number),
    /// then background (Color). Compiled Fret rows use positional fields.
    pub fn overlay_rows(&self, view: RenderViewId, scale: f32) -> UiValue {
        let scale = if scale.is_finite() && scale > 0.0 {
            scale
        } else {
            1.0
        };
        // Keep only the most recent scale for each nonempty view.
        let mut cache = hud_cache(&self.rows);
        if let Some(row) = cache.get(&view).filter(|row| row.scale == scale) {
            return row.value.clone();
        }
        let rows = self
            .items_for_view(view)
            .iter()
            .map(|item| item.row(RowSpace::View { scale }))
            .collect();
        let value = UiValue::List(rows);
        if matches!(&value, UiValue::List(rows) if !rows.is_empty()) {
            cache.insert(
                view,
                CachedRows {
                    scale,
                    value: value.clone(),
                },
            );
        }
        value
    }

    /// A keyed list for all views of a target in extraction order, using the live
    /// window scale. Positions already include viewport and world-canvas mapping.
    /// The row schema is the same as [Self::overlay_rows].
    pub fn overlay_rows_for_target(
        &self,
        target: RenderTarget,
        primary: Option<WindowId>,
    ) -> UiValue {
        self.target_rows(target, primary, None)
    }

    pub(crate) fn target_rows(
        &self,
        target: RenderTarget,
        primary: Option<WindowId>,
        camera: Option<Entity>,
    ) -> UiValue {
        let target = resolve_target(target, primary);
        let mut cache = hud_cache(&self.target_rows);
        if cache.primary != primary {
            let old = resolve_target(RenderTarget::PrimaryWindow, cache.primary);
            let new = resolve_target(RenderTarget::PrimaryWindow, primary);
            cache
                .lists
                .retain(|&(target, _), _| target != old && target != new);
            cache.primary = primary;
        }
        if let Some(rows) = cache.lists.get(&(target, camera)) {
            return rows.clone();
        }
        let rows: Arc<[_]> = matching_views(&self.items, target, primary, camera)
            .flat_map(|run| {
                let key = self.ranges[&run[0].view].key;
                run.iter()
                    .map(move |item| item.row(RowSpace::Target { key }))
            })
            .collect();
        if !rows.is_empty() {
            cache
                .lists
                .insert((target, camera), UiValue::List(rows.clone()));
        }
        UiValue::List(rows)
    }
}

enum RowSpace {
    View { scale: f32 },
    Target { key: u64 },
}

impl ProjectedWorldHudItem {
    fn row(&self, space: RowSpace) -> UiValue {
        let scale = match space {
            RowSpace::View { scale } => scale,
            RowSpace::Target { .. } => self.pixels_per_point,
        };
        let pixels = |value: f32| UiValue::F64(f64::from(value) / f64::from(scale));
        let position = |point: f32| match space {
            RowSpace::View { .. } => pixels(point * self.pixels_per_point),
            RowSpace::Target { .. } => UiValue::F64(f64::from(point)),
        };
        let tint = |color: Color| {
            UiValue::Color(fret_render::Color::from_linear(
                color.r, color.g, color.b, color.a,
            ))
        };
        let (kind, text, color, font_size, size, value, background) = match &self.content {
            WorldHudContent::Label {
                text,
                color,
                screen_size,
            } => (
                "label",
                text.as_ref(),
                *color,
                *screen_size,
                Vec2::ZERO,
                0.0,
                Color::TRANSPARENT,
            ),
            WorldHudContent::FloatingText {
                text,
                color,
                font_size,
            } => (
                "floating",
                text.as_ref(),
                *color,
                *font_size,
                Vec2::ZERO,
                0.0,
                Color::TRANSPARENT,
            ),
            WorldHudContent::Bar {
                value,
                size,
                fill_color,
                background_color,
            } => (
                "bar",
                "",
                *fill_color,
                0.0,
                *size,
                *value,
                *background_color,
            ),
        };
        UiValue::List(
            [
                UiValue::Str(
                    match space {
                        RowSpace::Target { key } => {
                            format!("{key:x}-{:x}-{kind}", self.entity.to_bits())
                        }
                        RowSpace::View { .. } => format!("{}-{kind}", self.entity.to_bits()),
                    }
                    .into(),
                ),
                UiValue::Str(kind.into()),
                position(self.position.x),
                position(self.position.y),
                UiValue::Str(text.into()),
                tint(color),
                pixels(font_size),
                pixels(size.x),
                pixels(size.y),
                UiValue::F64(f64::from(value)),
                tint(background),
            ]
            .into(),
        )
    }
}

/// Controls the built-in world marker surface. Custom bindings work in either mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorldHudOverlayMode {
    Auto,
    Disabled,
}

#[derive(Resource, Debug, Clone, Copy, PartialEq, Eq)]
pub struct WorldHudOverlayConfig {
    pub mode: WorldHudOverlayMode,
    /// Screen paint order. Game overlays default to zero and paint above the markers.
    pub order: i32,
}

impl Default for WorldHudOverlayConfig {
    fn default() -> Self {
        Self {
            mode: WorldHudOverlayMode::Auto,
            order: -10_000,
        }
    }
}

// Changes on another target can advance the generation without changing this list.
// Fret reports an equal write as unchanged, which is not a projection rejection.
pub(crate) fn set_rows(
    store: &mut fret_data::DataStore,
    path: fret_core::PathId,
    rows: UiValue,
) -> bool {
    let current = store.get(path);
    if let (Some(UiValue::List(old)), UiValue::List(new)) = (current, &rows)
        && Arc::ptr_eq(old, new)
    {
        return true;
    }
    current == Some(&rows) || store.set(path, rows)
}

#[derive(Resource, Default)]
pub(crate) struct StockWorldHudOverlays {
    mounted: HashMap<RenderTarget, UiId>,
    published: Option<(u64, Option<WindowId>)>,
    bundle: Option<FretBundle>,
}

impl StockWorldHudOverlays {
    pub(crate) fn is_empty(&self) -> bool {
        self.mounted.is_empty()
    }

    fn document(&mut self) -> Result<UiDocument, BundleError> {
        let bundle = match &self.bundle {
            Some(bundle) => bundle,
            None => self.bundle.insert(FretBundle::from_fretb(
                include_bytes!("world_hud.fretb"),
                &Default::default(),
            )?),
        };
        UiDocument::from_bundle(bundle, "WorldHud")
    }

    pub(crate) fn sync(
        &mut self,
        ui: &mut Ui,
        targets: &[RenderTarget],
        hud: &ProjectedWorldHud,
        primary: Option<WindowId>,
        order: i32,
    ) -> Result<(), BundleError> {
        self.mounted.retain(|target, id| {
            if !targets.contains(target) {
                ui.unmount(*id);
                return false;
            }
            ui.surface_mode(*id).is_some()
        });
        let revision = (hud.generation(), primary);
        for &target in targets {
            let (id, changed) = if let Some(&id) = self.mounted.get(&target) {
                (id, self.published != Some(revision))
            } else {
                let mode = match target {
                    RenderTarget::Image(image) => UiSurfaceMode::Offscreen(image),
                    _ => UiSurfaceMode::ScreenOverlay { target },
                };
                let id = ui.mount_world_hud(self.document()?, mode);
                ui.set_safe_area_mode(id, UiSafeAreaMode::IgnoreInsets);
                ui.set_data_source(id, crate::UiDataSource::default().with_path("items"));
                self.mounted.insert(target, id);
                (id, true)
            };
            if ui.overlay_z_order(id) != order {
                ui.set_overlay_z_order(id, order);
            }
            if changed && let Some(mut document) = ui.document_mut(id) {
                let store = document.data_mut();
                let items = store.path("items");
                if !set_rows(store, items, hud.overlay_rows_for_target(target, primary)) {
                    tracing::warn!(?target, "Built-in world HUD rejected projected rows");
                }
            }
        }
        self.published = Some(revision);
        Ok(())
    }
}

/// Synchronizes world-marker surfaces after projection and before [UiBindingSet].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, nara_ecs::SystemSet)]
pub struct WorldHudSyncSet;

pub(crate) fn install(app: &mut App) -> Result<&mut App, PluginError> {
    app.init_resource::<ProjectedWorldHud>()?
        .init_resource::<WorldHudOverlayConfig>()?
        .init_resource::<StockWorldHudOverlays>()?
        .configure_sets(
            CoreStage::Extract,
            WorldHudSyncSet.after(queue_world_hud).before(UiBindingSet),
        )?
        .configure_sets(
            FrameCleanup,
            WorldHudSyncSet.after(queue_world_hud).before(UiBindingSet),
        )?
        .add_systems(
            CoreStage::PostUpdate,
            advance_floating_text.in_set(SpatialConsumerSet::FloatingText),
        )?
        .add_systems(
            CoreStage::Extract,
            queue_world_hud
                .in_set(crate::UiExtractSet::SyncOverlays)
                .in_set(SpatialExtractSet::PublishViews)
                .after(RenderExtractSet::Views),
        )?
        .add_systems(
            CoreStage::Extract,
            project_world_hud.in_set(WorldHudSyncSet),
        )?
        .add_systems(
            FrameCleanup,
            (
                queue_world_hud.run_if(binding::is_exact_step),
                project_world_hud
                    .in_set(WorldHudSyncSet)
                    .run_if(binding::needs_cleanup_projection),
            )
                .in_set(FrameCleanupSet::Prepare),
        )
}

fn queue_world_hud(mut commands: Commands) {
    commands.run_system_cached(collect_world_hud);
}

fn advance_floating_text(
    mut commands: Commands,
    time: Res<VirtualTime>,
    mut texts: Query<(Entity, &mut FloatingText)>,
) {
    for (entity, mut text) in &mut texts {
        text.elapsed_secs += time.delta_seconds();
        if !text.lifetime_secs.is_finite()
            || !(0.0..text.lifetime_secs).contains(&text.elapsed_secs)
        {
            commands.entity(entity).remove::<FloatingText>();
        }
    }
}

struct Projection<'a> {
    view: &'a ExtractedView,
    eye: Option<Vec3>,
    min: Vec2,
    max: Vec2,
    canvas: Option<WorldCanvasFrame>,
    pixels_per_point: f32,
}

impl<'a> Projection<'a> {
    fn new(
        view: &'a ExtractedView,
        canvas: Option<WorldCanvasFrame>,
        pixels_per_point: f32,
    ) -> Self {
        let eye = match view.mapping {
            ViewMapping::TwoD(mapping) => Some(mapping.clip_to_world(Vec2::ZERO).extend(0.0)),
            ViewMapping::ThreeD(mapping) => mapping.camera_world_position().or_else(|| {
                let origin = mapping.clip_to_world_matrix().z_axis;
                (origin.w != 0.0).then(|| origin.truncate() / origin.w)
            }),
        }
        .filter(|eye| eye.is_finite());
        let viewport = view.viewport;
        let min = Vec2::new(viewport.physical_x as f32, viewport.physical_y as f32);
        let max = min
            + Vec2::new(
                viewport.physical_width as f32,
                viewport.physical_height as f32,
            );
        Self {
            view,
            eye,
            min,
            max,
            canvas,
            pixels_per_point,
        }
    }

    fn project(&self, point: Vec3, max_distance: f32) -> Option<Vec2> {
        if max_distance.is_nan() || max_distance < 0.0 {
            return None;
        }
        let pixel = match self.view.mapping {
            ViewMapping::TwoD(_) => {
                let point = point.truncate();
                if !point.is_finite() || point.distance(self.eye?.truncate()) > max_distance {
                    return None;
                }
                self.view.world_to_viewport(point)?
            }
            ViewMapping::ThreeD(_) => {
                if !point.is_finite()
                    || (max_distance.is_finite() && point.distance(self.eye?) > max_distance)
                {
                    return None;
                }
                let pixel = self.view.world_to_viewport_3d(point)?;
                if !(-1e-5..=1.00001).contains(&pixel.z) {
                    return None;
                }
                pixel.truncate()
            }
        };
        if !pixel.is_finite() {
            return None;
        }
        let pixel = pixel.clamp(self.min, self.max);
        let Some(canvas) = self.canvas else {
            return Some(pixel / self.pixels_per_point);
        };
        let extent = canvas.extent();
        let uv = pixel / Vec2::new(extent.width as f32, extent.height as f32);
        let mapping = canvas.mapping();
        // HUD anchors can sit on the closed far edge. Input uses half-open UVs.
        let mut point = mapping.uv_to_panel(uv.min(Vec2::splat(1.0_f32.next_down())).to_array())?;
        for axis in 0..2 {
            if uv[axis] >= 1.0 {
                point[axis] = mapping.content_rect().max[axis];
            }
        }
        Some(Vec2::from_array(point))
    }
}

type HudSource<'a> = (
    Entity,
    &'a GlobalTransform,
    Option<&'a InheritedVisibility>,
    Option<&'a RenderLayers>,
    Option<&'a WorldLabel>,
    Option<&'a WorldBar>,
    Option<&'a FloatingText>,
);
type HasHud = Or<(With<WorldLabel>, With<WorldBar>, With<FloatingText>)>;

fn collect_world_hud(
    views: Option<Res<ExtractedViews>>,
    presentation: Option<Res<nara_render_data::CameraPresentationPoses>>,
    sources: Query<HudSource, HasHud>,
    (windows, primary): (Query<&Window>, Option<Res<PrimaryWindowId>>),
    mut scratch: Local<Vec<ProjectedWorldHudItem>>,
    mut access: ParamSet<(&World, ResMut<ProjectedWorldHud>)>,
) {
    let world = access.p0();
    let resolve = world.get_resource::<ViewEntityTransform2d>();
    let primary = primary.map(|primary| primary.0);
    let canvas = views.as_ref().and_then(|views| views.world_canvas());
    for view in views.iter().flat_map(|views| views.as_slice()) {
        if view.viewport.extent().is_empty() {
            continue;
        }
        let layers = RenderLayers::from(view.view_layers);
        let window = view.target.window_id(primary);
        let resolution = window
            .and_then(|id| windows.iter().find(|window| window.id == id))
            .map(|window| window.resolution);
        let frame = match (canvas, window) {
            (Some(canvas), Some(_)) => {
                let Some(frame) =
                    resolution.and_then(|resolution| WorldCanvasFrame::new(canvas, resolution))
                else {
                    continue;
                };
                Some(frame)
            }
            _ => None,
        };
        let pixels_per_point = resolution.map_or(1.0, |resolution| resolution.scale_factor as f32);
        if !pixels_per_point.is_finite() || pixels_per_point <= 0.0 {
            continue;
        }
        let projection = Projection::new(view, frame, pixels_per_point);
        let start = scratch.len();
        for (entity, transform, visibility, source_layers, label, bar, floating) in &sources {
            if visibility.is_some_and(|visible| !visible.get())
                || !layers.intersects(source_layers.copied().unwrap_or_default())
            {
                continue;
            }
            let origin = if view.mapping_2d().is_some()
                && let Some(resolve) = resolve
            {
                let Some(pose) = (resolve.0)(world, entity, view) else {
                    continue;
                };
                pose.translation.extend(0.0)
            } else {
                presentation
                    .as_deref()
                    .map_or_else(
                        || transform.affine(),
                        |poses| poses.resolve(entity, transform),
                    )
                    .translation
                    .into()
            };
            let mut push = |position, content| {
                scratch.push(ProjectedWorldHudItem {
                    pixels_per_point,
                    entity,
                    view: view.id,
                    camera: view.camera_entity,
                    target: view.target,
                    position,
                    content,
                })
            };
            if let Some(label) = label
                && label.visible
                && !label.text.is_empty()
                && label.screen_size.is_finite()
                && label.screen_size > 0.0
                && let Some(position) =
                    projection.project(origin + label.offset, label.max_distance)
            {
                push(
                    position,
                    WorldHudContent::Label {
                        text: label.text.clone(),
                        color: label.color,
                        screen_size: label.screen_size,
                    },
                );
            }
            if let Some(bar) = bar
                && bar.visible
                && bar.width.is_finite()
                && bar.height.is_finite()
                && bar.width > 0.0
                && bar.height > 0.0
                && let Some(position) = projection.project(origin + bar.offset, bar.max_distance)
            {
                push(
                    position,
                    WorldHudContent::Bar {
                        value: bar.fraction(),
                        size: Vec2::new(bar.width, bar.height),
                        fill_color: bar.fill_color,
                        background_color: bar.background_color,
                    },
                );
            }
            if let Some(text) = floating
                && !text.text.is_empty()
                && text.font_size.is_finite()
                && text.font_size > 0.0
                && (0.0..text.lifetime_secs).contains(&text.elapsed_secs)
                && let Some(position) =
                    projection.project(origin + text.velocity * text.elapsed_secs, f32::INFINITY)
            {
                let alpha = if text.fade_out {
                    1.0 - text.elapsed_secs / text.lifetime_secs
                } else {
                    1.0
                };
                push(
                    position,
                    WorldHudContent::FloatingText {
                        text: text.text.clone(),
                        font_size: text.font_size,
                        color: text.color.with_alpha(text.color.a * alpha),
                    },
                );
            }
        }
        scratch[start..].sort_unstable_by_key(|item| {
            (
                item.entity,
                match item.content {
                    WorldHudContent::Label { .. } => 0,
                    WorldHudContent::Bar { .. } => 1,
                    WorldHudContent::FloatingText { .. } => 2,
                },
            )
        });
    }
    let mut hud = access.p1();
    if hud.items != *scratch {
        hud.publish(&mut scratch);
    }
    scratch.clear();
}
