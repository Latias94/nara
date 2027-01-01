//! World-space input through the last presented window geometry.

use std::{collections::BTreeMap, sync::Arc};

use nara_core::{Mat3, Ray3d, Vec2, Vec3};
use nara_ecs::{Entity, Query, Res, ResMut, Resource, SystemParam, World};
use nara_window::{
    Window, WindowEvent, WindowEvents, WindowId,
    backend::{BackendWindowHandles, WindowPresentationStamp},
};

use crate::{
    ExtractedView, RenderFramePacket, RenderFrameTarget, RenderPresentationStamp, RenderTarget,
    RenderViewId, RenderWindowPacket, ViewMapping2d, WorldCanvas, WorldCanvasFrame,
};

/// A frozen affine inverse from final-target physical pixels to original-target physical pixels.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct WorldInputMapping2d {
    final_to_source_physical: Mat3,
}

impl WorldInputMapping2d {
    #[must_use]
    pub const fn identity() -> Self {
        Self {
            final_to_source_physical: Mat3::IDENTITY,
        }
    }

    /// Accepts finite affine matrices with a finite inverse and a bottom row of `[0, 0, 1]`.
    #[must_use]
    pub fn affine(final_to_source_physical: Mat3) -> Option<Self> {
        if !final_to_source_physical.is_finite()
            || final_to_source_physical.x_axis.z != 0.0
            || final_to_source_physical.y_axis.z != 0.0
            || final_to_source_physical.z_axis.z != 1.0
        {
            return None;
        }
        let determinant = final_to_source_physical.determinant();
        if !determinant.is_finite() || determinant == 0.0 {
            return None;
        }
        final_to_source_physical.try_inverse().map(|_| Self {
            final_to_source_physical,
        })
    }

    #[must_use]
    pub const fn final_to_source_physical(self) -> Mat3 {
        self.final_to_source_physical
    }
}

/// Read-only world picking through the last successfully presented view.
///
/// Input coordinates are native-window logical points. Canvas bars and maximum edges are
/// excluded. Resizing or retiring the target clears the mapping until the next present.
#[derive(SystemParam)]
pub struct WorldPointer<'w, 's> {
    presented: Option<Res<'w, PresentedWorldFrames>>,
    windows: Query<'w, 's, &'static Window>,
    canvas: Option<Res<'w, WorldCanvas>>,
}

impl WorldPointer<'_, '_> {
    /// Picks the topmost presented subview of `camera` that contains the point.
    #[must_use]
    pub fn window_to_world(&self, camera: Entity, logical_position: Vec2) -> Option<Vec2> {
        self.presented()?
            .window_to_world(logical_position, |view| view.camera_entity == camera)
    }

    /// Picks through one exact view of the last presented frame if it contains the point.
    #[must_use]
    pub fn window_to_world_in_view(
        &self,
        view_id: RenderViewId,
        logical_position: Vec2,
    ) -> Option<Vec2> {
        self.presented()?
            .window_to_world(logical_position, |view| view.id == view_id)
    }

    /// Returns the current presentation and eligible views in front-to-back draw order.
    /// Use `next()` for exclusive ownership, `find()` for explicit passthrough, or iterate
    /// for multiple hits. Capture restricts the result to the named view, even outside its
    /// viewport. An erased or detached capture never falls through to another camera.
    pub fn arbitrate(
        &self,
        window: WindowId,
        logical_position: Vec2,
        capture: Option<RenderViewId>,
    ) -> Option<(
        RenderPresentationStamp,
        impl Iterator<Item = &ExtractedView>,
    )> {
        let frame = self.presented_in(window)?;
        let point = frame.raster_point_impl(logical_position, capture.is_none())?;
        Some((
            frame.presentation,
            frame.pickable_views().rev().filter(move |view| {
                capture.map_or_else(|| contains_raster(view, point), |id| view.id == id)
            }),
        ))
    }

    /// The topmost presented view covering a logical window position, across dimensions.
    #[must_use]
    pub fn view_at(&self, window: WindowId, logical_position: Vec2) -> Option<RenderViewId> {
        self.arbitrate(window, logical_position, None)?
            .1
            .next()
            .map(|view| view.id)
    }

    /// Whether this view still belongs to the window's current presentation.
    #[must_use]
    pub fn is_view_presented(&self, window: WindowId, view: RenderViewId) -> bool {
        self.presented_in(window)
            .is_some_and(|frame| frame.pickable_views().any(|candidate| candidate.id == view))
    }

    /// Projects a logical motion through the presented orthographic view, including canvas scaling.
    #[must_use]
    pub fn world_delta_2d(
        &self,
        window: WindowId,
        view: RenderViewId,
        delta: Vec2,
    ) -> Option<Vec2> {
        let frame = self.presented_in(window)?;
        let view = frame
            .pickable_views()
            .find(|candidate| candidate.id == view)?;
        let start = view.viewport_to_world(frame.raster_point_unclipped(Vec2::ZERO)?)?;
        let end = view.viewport_to_world(frame.raster_point_unclipped(delta)?)?;
        let motion = end - start;
        motion.is_finite().then_some(motion)
    }

    /// Projects a logical window point through the last drawn 2D view covering that point.
    #[must_use]
    pub fn point_2d(&self, window: WindowId, logical_position: Vec2) -> Option<PresentedPoint2d> {
        let frame = self.presented_in(window)?;
        let screen_position = frame.raster_point(logical_position)?;
        let view = self
            .arbitrate(window, logical_position, None)?
            .1
            .find(|view| view.mapping_2d().is_some())?;
        let world_position = view
            .viewport_to_world(screen_position)
            .filter(|point| point.is_finite())?;
        Some(PresentedPoint2d {
            window: frame.window.id,
            frame_index: frame.presentation.frame_index,
            presentation: frame.presentation,
            target: RenderTarget::Window(frame.window.id),
            camera: view.camera_entity,
            view_layers: view.view_layers,
            view: view.id,
            mapping: view.mapping_2d()?,
            screen_position,
            world_position,
        })
    }

    /// Projects a logical window point through the topmost presented view if and only if
    /// that view is 2D. Overlapping 3D views above a 2D view block 2D hit-testing.
    #[must_use]
    pub fn topmost_point_2d(
        &self,
        window: WindowId,
        logical_position: Vec2,
    ) -> Option<PresentedPoint2d> {
        let frame = self.presented_in(window)?;
        let screen_position = frame.raster_point(logical_position)?;
        let view = self.arbitrate(window, logical_position, None)?.1.next()?;
        let mapping = view.mapping_2d()?;
        let world_position = view
            .viewport_to_world(screen_position)
            .filter(|point| point.is_finite())?;
        Some(PresentedPoint2d {
            window,
            frame_index: frame.presentation.frame_index,
            presentation: frame.presentation,
            target: RenderTarget::Window(window),
            camera: view.camera_entity,
            view_layers: view.view_layers,
            view: view.id,
            screen_position,
            world_position,
            mapping,
        })
    }

    /// Projects a logical window point through the last drawn 3D view covering that point.
    #[must_use]
    pub fn ray_3d(&self, window: WindowId, logical_position: Vec2) -> Option<PresentedRay3d> {
        let frame = self.presented_in(window)?;
        let point = frame.raster_point(logical_position)?;
        let view = self
            .arbitrate(window, logical_position, None)?
            .1
            .find(|view| view.mapping_3d().is_some())?;
        frame.ray(view, point)
    }

    /// Projects a logical window point through the topmost presented view if and only if
    /// that view is 3D. Overlapping 2D views above a 3D view block 3D hit-testing.
    #[must_use]
    pub fn topmost_ray_3d(
        &self,
        window: WindowId,
        logical_position: Vec2,
    ) -> Option<PresentedRay3d> {
        let frame = self.presented_in(window)?;
        let point = frame.raster_point(logical_position)?;
        let view = self.arbitrate(window, logical_position, None)?.1.next()?;
        view.mapping_3d()?;
        frame.ray(view, point)
    }

    /// Projects through a specific presented view, even outside its viewport.
    /// Intended for a pointer already captured by that view, not for hit testing.
    #[must_use]
    pub fn captured_ray_3d(
        &self,
        window: WindowId,
        view: RenderViewId,
        logical_position: Vec2,
    ) -> Option<PresentedRay3d> {
        let frame = self.presented_in(window)?;
        let view = frame
            .pickable_views()
            .find(|candidate| candidate.id == view)?;
        frame.ray(view, frame.raster_point_unclipped(logical_position)?)
    }

    /// Absolute world coordinate of the origin in this ray's window presentation.
    #[must_use]
    pub fn world_origin_offset(&self, ray: PresentedRay3d) -> Option<[f64; 3]> {
        let frame = self.presented_in(ray.window)?;
        (ray.target == RenderTarget::Window(ray.window)
            && frame.presentation == ray.presentation
            && frame.pickable_views().any(|view| {
                view.id == ray.view
                    && view.camera_entity == ray.camera
                    && view.mapping_3d().is_some()
            }))
        .then_some(frame.world_origin_offset)
    }

    /// Whether the displayed target still contains the given 2D view.
    #[must_use]
    pub fn is_2d_view_presented(&self, window: WindowId, view: RenderViewId) -> bool {
        self.presented_in(window).is_some_and(|frame| {
            frame
                .pickable_views()
                .any(|candidate| candidate.id == view && candidate.mapping_2d().is_some())
        })
    }

    /// Whether the displayed target still contains the given 3D view.
    #[must_use]
    pub fn is_3d_view_presented(&self, window: WindowId, view: RenderViewId) -> bool {
        self.presented_in(window).is_some_and(|frame| {
            frame
                .pickable_views()
                .any(|candidate| candidate.id == view && candidate.mapping_3d().is_some())
        })
    }

    /// The frame index of the window's current world geometry, if still valid.
    #[must_use]
    pub fn frame_index(&self, window: WindowId) -> Option<u64> {
        Some(self.presentation_stamp(window)?.frame_index)
    }

    /// The producer generation and frame of the currently displayed world geometry.
    #[must_use]
    pub fn presentation_stamp(&self, window: WindowId) -> Option<RenderPresentationStamp> {
        Some(self.presented_in(window)?.presentation)
    }

    fn presented(&self) -> Option<&PresentedWorldFrame> {
        self.presented_in(self.presented.as_ref()?.latest?)
    }

    fn presented_in(&self, window: WindowId) -> Option<&PresentedWorldFrame> {
        let frame = self.presented.as_ref()?.windows.get(&window)?;
        frame
            .matches_geometry(&self.windows, self.canvas.as_deref().copied())
            .then_some(frame)
    }
}

/// A 2D world point projected through a particular successfully presented view.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PresentedPoint2d {
    pub view_layers: crate::RenderLayerMask,
    pub window: WindowId,
    pub frame_index: u64,
    pub presentation: RenderPresentationStamp,
    pub target: RenderTarget,
    pub camera: Entity,
    pub view: RenderViewId,
    pub mapping: ViewMapping2d,
    /// Target raster pixels inside the presented view's viewport.
    pub screen_position: Vec2,
    pub world_position: Vec2,
}

/// A ray starting at the near plane of a particular successfully presented view.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PresentedRay3d {
    pub view_layers: crate::RenderLayerMask,
    pub window: WindowId,
    pub frame_index: u64,
    pub presentation: RenderPresentationStamp,
    pub target: RenderTarget,
    pub camera: Entity,
    pub view: RenderViewId,
    pub ray: Ray3d,
    /// Scene raster position used for fragment coverage tests.
    pub raster_position: Vec2,
    /// Distance to the far clip plane along this ray. `None` denotes an infinite far plane.
    pub far_distance: Option<f32>,
}

impl PresentedRay3d {
    /// Projects final target pixels through a particular view of a submitted packet.
    /// The packet can come from an offscreen image or a presented window.
    #[must_use]
    pub fn from_target_pixel(
        packet: &RenderFramePacket,
        view: RenderViewId,
        pixel: Vec2,
    ) -> Option<Self> {
        let stamp = packet.presentation_stamp();
        stamp.submission_id?;
        let view = packet
            .composited_views()
            .iter()
            .find(|candidate| candidate.id == view)?;
        let raster_position = if let Some(canvas) = packet.world_canvas() {
            let mapping = canvas.mapping();
            Vec2::from_array(mapping.panel_to_target_physical(pixel.to_array().map(f64::from))?)
        } else {
            pixel
        };
        if !contains_raster(view, raster_position) {
            return None;
        }
        let window = packet.source_window().unwrap_or(WindowId::PRIMARY);
        Self::project(
            window,
            packet.presentation_target(),
            stamp,
            view,
            raster_position,
        )
    }

    /// Expresses the ray in another local world basis using the origin of its presentation.
    #[must_use]
    pub fn ray_in_world_origin(self, presented: [f64; 3], current: [f64; 3]) -> Option<Ray3d> {
        if presented == current {
            return Some(self.ray);
        }
        let origin = self.ray.origin().to_array();
        let shifted = Vec3::from_array(std::array::from_fn(|axis| {
            (f64::from(origin[axis]) + (presented[axis] - current[axis])) as f32
        }));
        Ray3d::new(shifted, self.ray.direction())
    }

    fn project(
        window: WindowId,
        target: RenderTarget,
        presentation: RenderPresentationStamp,
        view: &ExtractedView,
        raster_position: Vec2,
    ) -> Option<Self> {
        let (ray, far_distance) =
            view.mapping_3d()?
                .ray_range(crate::viewport_physical_to_clip(
                    view.viewport,
                    raster_position,
                )?)?;
        Some(Self {
            window,
            target,
            frame_index: presentation.frame_index,
            presentation,
            camera: view.camera_entity,
            view_layers: view.view_layers,
            view: view.id,
            ray,
            raster_position,
            far_distance,
        })
    }
}

/// A world-space scene intersection. Distances are measured from the ray origin.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct WorldRayHit3d {
    pub entity: Entity,
    pub point: Vec3,
    pub normal: Vec3,
    pub distance: f32,
}

/// Frame-local 3D pointer projections, gameplay hits, and panel occlusion distances by input edge.
#[derive(Default, Resource)]
pub struct WorldPointerHits3d {
    edges: Vec<Option<PointerHit>>,
}

#[derive(Clone, Copy)]
struct PointerHit {
    ray: PresentedRay3d,
    scene_hit: Option<WorldRayHit3d>,
    occluder_distance: Option<f32>,
}

impl WorldPointerHits3d {
    pub fn begin_batch(&mut self, edges: usize) {
        self.edges.clear();
        self.edges.resize(edges, None);
    }

    /// Publishes a gameplay hit when the producer has no panel depth query.
    pub fn set(&mut self, edge: usize, ray: PresentedRay3d, hit: Option<WorldRayHit3d>) {
        self.set_with_occluder(edge, ray, hit, None);
    }

    /// Publishes both queries against the same ray. Either query can independently miss.
    pub fn set_with_occluder(
        &mut self,
        edge: usize,
        ray: PresentedRay3d,
        scene_hit: Option<WorldRayHit3d>,
        occluder_distance: Option<f32>,
    ) {
        if let Some(entry) = self.edges.get_mut(edge) {
            *entry = Some(PointerHit {
                ray,
                scene_hit,
                occluder_distance: occluder_distance.filter(|d| d.is_finite() && *d >= 0.0),
            });
        }
    }

    /// Returns the presented ray and the closest hit allowed by the camera's gameplay filters.
    #[must_use]
    pub fn get(&self, edge: usize) -> Option<(PresentedRay3d, Option<WorldRayHit3d>)> {
        let hit = self.edges.get(edge)?.as_ref()?;
        Some((hit.ray, hit.scene_hit))
    }

    /// Returns the closest solid physics or visible opaque-mesh hit for an input edge.
    #[must_use]
    pub fn occluder_distance(&self, edge: usize) -> Option<f32> {
        self.edges.get(edge)?.as_ref()?.occluder_distance
    }
}

/// The views that displayed at least one depth-tested world panel in a presented frame.
///
/// Each window's presentation hook replaces its view list after a successful present.
#[derive(Debug, Default, Resource)]
pub struct PresentedDepthPanels {
    windows: BTreeMap<WindowId, DepthPanelPresentation>,
}

#[derive(Debug)]
struct DepthPanelPresentation {
    stamp: RenderPresentationStamp,
    views: Vec<RenderViewId>,
}

impl PresentedDepthPanels {
    /// Publishes the depth-panel views for one successfully presented window frame.
    pub fn publish(
        world: &mut World,
        window: WindowId,
        stamp: RenderPresentationStamp,
        views: impl IntoIterator<Item = RenderViewId>,
    ) {
        let mut views = views.into_iter().peekable();
        if views.peek().is_none() {
            Self::clear(world, window);
            return;
        }
        let mut panels = world.get_resource_or_init::<Self>();
        let presentation = panels
            .windows
            .entry(window)
            .or_insert_with(|| DepthPanelPresentation {
                stamp,
                views: Vec::new(),
            });
        presentation.stamp = stamp;
        presentation.views.clear();
        presentation.views.extend(views);
        presentation.views.sort_unstable();
        presentation.views.dedup();
    }

    /// Clears all depth-panel registrations for one window.
    pub fn clear(world: &mut World, window: WindowId) {
        if let Some(mut panels) = world.get_resource_mut::<Self>() {
            panels.windows.remove(&window);
        }
    }

    /// Returns whether this exact presented view needs independent scene occlusion testing.
    #[must_use]
    pub fn contains(
        &self,
        window: WindowId,
        stamp: RenderPresentationStamp,
        view: RenderViewId,
    ) -> bool {
        self.windows.get(&window).is_some_and(|panels| {
            panels.stamp == stamp && panels.views.binary_search(&view).is_ok()
        })
    }
}

#[derive(Debug, Default, Resource)]
pub(crate) struct PresentedWorldFrames {
    latest: Option<WindowId>,
    windows: BTreeMap<WindowId, PresentedWorldFrame>,
}

impl PresentedWorldFrames {
    fn insert_window(&mut self, frame: PresentedWorldFrame) {
        let id = frame.window.id;
        self.windows.insert(id, frame);
        self.latest = Some(id);
    }

    fn remove_window(&mut self, window: WindowId) {
        self.windows.remove(&window);
        if self.latest == Some(window) {
            self.recompute_latest();
        }
    }

    fn retain_windows(&mut self, mut keep: impl FnMut(&PresentedWorldFrame) -> bool) {
        self.windows.retain(|_, frame| keep(frame));
        if self
            .latest
            .is_some_and(|id| !self.windows.contains_key(&id))
        {
            self.recompute_latest();
        }
    }

    fn recompute_latest(&mut self) {
        self.latest = self
            .windows
            .iter()
            .max_by_key(|(_, frame)| frame.presentation)
            .map(|(&id, _)| id);
    }
}

#[derive(Debug)]
struct PresentedWorldFrame {
    window: RenderWindowPacket,
    presentation: RenderPresentationStamp,
    canvas: Option<WorldCanvasFrame>,
    input_mapping: WorldInputMapping2d,
    views: Arc<[ExtractedView]>,
    world_origin_offset: [f64; 3],
    authority: Option<(BackendWindowHandles, WindowPresentationStamp)>,
}

impl PresentedWorldFrame {
    fn pickable_views(&self) -> std::slice::Iter<'_, ExtractedView> {
        crate::composited_views(&self.views).iter()
    }

    fn matches_geometry(&self, windows: &Query<&Window>, canvas: Option<WorldCanvas>) -> bool {
        self.canvas.map(WorldCanvasFrame::canvas) == canvas
            && self.authority.as_ref().is_none_or(|(handles, stamp)| {
                handles.current_presentation(self.window.id) == Some(*stamp)
            })
            && windows.iter().any(|window| {
                window.id == self.window.id
                    && window.resolution == self.window.resolution
                    && !window.resolution.is_zero_sized()
            })
    }

    fn window_to_world(
        &self,
        position: Vec2,
        matches_view: impl Fn(&ExtractedView) -> bool,
    ) -> Option<Vec2> {
        let raster_point = self.raster_point(position)?;
        let view = self.pickable_views().rev().find(|view| {
            view.mapping_2d().is_some() && matches_view(view) && contains_raster(view, raster_point)
        })?;
        view.viewport_to_world(raster_point)
            .filter(|point| point.is_finite())
    }

    fn ray(&self, view: &ExtractedView, point: Vec2) -> Option<PresentedRay3d> {
        PresentedRay3d::project(
            self.window.id,
            RenderTarget::Window(self.window.id),
            self.presentation,
            view,
            point,
        )
    }

    fn raster_point(&self, position: Vec2) -> Option<Vec2> {
        self.raster_point_impl(position, true)
    }

    fn raster_point_unclipped(&self, position: Vec2) -> Option<Vec2> {
        self.raster_point_impl(position, false)
    }

    fn raster_point_impl(&self, position: Vec2, clipped: bool) -> Option<Vec2> {
        let resolution = self.window.resolution;
        let scale = resolution.scale_factor;
        if !position.is_finite() || !scale.is_finite() || scale <= 0.0 {
            return None;
        }
        let extent = [resolution.physical_width, resolution.physical_height].map(f64::from);
        let physical = position.to_array().map(|p| f64::from(p) * scale);
        let m = self.input_mapping.final_to_source_physical();
        let inside = |p: [f64; 2]| (0..2).all(|i| (0.0..extent[i]).contains(&p[i]));
        if clipped && m != Mat3::IDENTITY && !inside(physical) {
            return None;
        }
        let source = [0, 1].map(|i| {
            f64::from(m.x_axis[i]) * physical[0]
                + f64::from(m.y_axis[i]) * physical[1]
                + f64::from(m.z_axis[i])
        });
        let raster_point = if let Some(canvas) = self.canvas {
            let mapping = canvas.mapping();
            Vec2::from_array(if clipped {
                mapping.panel_to_target_physical(source)?
            } else {
                mapping.physical_to_target_unclipped(source)
            })
        } else {
            if clipped && !inside(source) {
                return None;
            }
            Vec2::from_array([0, 1].map(|i| {
                if clipped {
                    (source[i] as f32).min((extent[i] as f32).next_down())
                } else {
                    source[i] as f32
                }
            }))
        };
        raster_point.is_finite().then_some(raster_point)
    }
}

fn contains_raster(view: &ExtractedView, point: Vec2) -> bool {
    let viewport = view.viewport;
    let min = Vec2::new(viewport.physical_x as f32, viewport.physical_y as f32);
    let max = Vec2::new(
        (u64::from(viewport.physical_x) + u64::from(viewport.physical_width)) as f32,
        (u64::from(viewport.physical_y) + u64::from(viewport.physical_height)) as f32,
    );
    contains(point, min, max)
}

fn contains(point: Vec2, min: Vec2, max: Vec2) -> bool {
    point.cmpge(min).all() && point.cmplt(max).all()
}

/// Publishes the camera mapping after the host successfully presents this window packet.
///
/// Pass `None` when the rendered output has no declared inverse mapping. This and a successful
/// overlay with no world views clear picking for this window. Image packets without a logical
/// window backing leave window picking alone.
pub fn publish_presented_world_frame(
    world: &mut World,
    packet: &RenderFramePacket,
    mapping: Option<WorldInputMapping2d>,
) {
    publish_world_frame(world, packet, mapping, None);
}

/// Publishes a camera mapping tied to a window backend presentation stamp.
pub fn publish_managed_world_frame(
    world: &mut World,
    packet: &RenderFramePacket,
    mapping: Option<WorldInputMapping2d>,
    handles: &BackendWindowHandles,
    stamp: WindowPresentationStamp,
) {
    if handles.current_presentation(stamp.surface.window) == Some(stamp)
        && matches!(packet.target(), RenderFrameTarget::Window(window) if window.id == stamp.surface.window)
    {
        publish_world_frame(world, packet, mapping, Some((handles.clone(), stamp)));
    }
}

fn publish_world_frame(
    world: &mut World,
    packet: &RenderFramePacket,
    mapping: Option<WorldInputMapping2d>,
    authority: Option<(BackendWindowHandles, WindowPresentationStamp)>,
) {
    let Some(window) = packet.presentation_window() else {
        return;
    };
    if authority.is_none() {
        packet.finish_submission(world, true);
    }
    if !packet.views().is_empty() {
        crate::canvas::publish_canvas(world, packet.world_canvas().map(WorldCanvasFrame::canvas));
    }
    let world_origin_offset = packet.resolve_world_origin(world);
    let mut presented = world.get_resource_or_init::<PresentedWorldFrames>();
    if let Some(input_mapping) = mapping.filter(|_| !packet.views().is_empty()) {
        presented.insert_window(PresentedWorldFrame {
            window,
            presentation: packet.presentation_stamp(),
            canvas: packet.world_canvas(),
            input_mapping,
            views: packet.shared_views(),
            world_origin_offset,
            authority,
        });
    } else {
        presented.remove_window(window.id);
        PresentedDepthPanels::clear(world, window.id);
    }
}

/// Clears picking when the host suspends, closes, or otherwise retires the displayed target.
pub fn clear_presented_world_frame(world: &mut World) {
    world.remove_resource::<PresentedWorldFrames>();
    world.remove_resource::<PresentedDepthPanels>();
}

/// Retires the displayed geometry for a single window.
pub fn clear_presented_window_frame(world: &mut World, window: WindowId) {
    if let Some(mut presented) = world.get_resource_mut::<PresentedWorldFrames>() {
        presented.remove_window(window);
    }
    PresentedDepthPanels::clear(world, window);
}

pub(crate) fn invalidate_window_presentation(
    events: Option<Res<WindowEvents>>,
    presented: Option<ResMut<PresentedWorldFrames>>,
    panels: Option<ResMut<PresentedDepthPanels>>,
    windows: Query<&Window>,
    canvas: Option<Res<WorldCanvas>>,
) {
    if let Some(mut presented) = presented {
        presented.retain_windows(|frame| {
            frame.matches_geometry(&windows, canvas.as_deref().copied())
                && !events.as_ref().is_some_and(|events| {
                    events.as_slice().iter().any(|event| {
                        event.window_id() == frame.window.id
                            && matches!(
                                event,
                                WindowEvent::Resized { .. }
                                    | WindowEvent::ScaleFactorChanged { .. }
                                    | WindowEvent::Occluded { occluded: true, .. }
                                    | WindowEvent::SurfaceDetached { .. }
                                    | WindowEvent::Closed { .. }
                            )
                    })
                })
        });
        if let Some(mut panels) = panels {
            panels.windows.retain(|window, panel| {
                presented
                    .windows
                    .get(window)
                    .is_some_and(|frame| frame.presentation == panel.stamp)
            });
        }
    }
}

#[cfg(test)]
#[path = "../tests/unit/world_pointer.rs"]
mod tests;
