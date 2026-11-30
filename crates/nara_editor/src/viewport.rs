use std::sync::Arc;
#[cfg(feature = "native-smoke")]
use std::time::Instant;

use nara_core::{Color, DocumentId, EntityUuid, Vec2};
use nara_editor_core::{
    EditorGesture, SelectionMode,
    actions::{ActionContext, EditorAction, EditorKeymap},
    play::PlayControl,
    viewport::{
        Gizmo2D, GizmoDrag2D, GizmoGeometry2D, GizmoHandle, GizmoSelection2D, GridSnap2D,
        PanelPoint, PanelSize, PickCandidate2D, ToolMode, ViewportCamera2D, WorldPoint,
    },
};
use nara_editor_gizmo::{OverlayFrame, OverlayGrid, OverlayPrimitive, OverlayStroke};
use nara_editor_viewport::{
    EditorViewport, RenderOutcome, RenderedViewport, ViewportError, ViewportStats,
};
use nara_project::workflow::ProjectTrust;
use open_gpui::{
    Bounds, Context, Div, Entity, FocusHandle, HitboxTag, ImagePresentation, IntoElement,
    KeyDownEvent, MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent, Pixels, Point,
    PointerCaptureHandle, PrepaintPublicationId, Render, Size, Subscription, TargetedEvent, Window,
    WindowId, canvas, div, prelude::*, px, rgb,
};

use crate::{
    panels::ImageDrag,
    theme,
    workspace::{JobStatus, Workspace},
};

pub struct ViewportPanel {
    workspace: Entity<Workspace>,
    preview: EditorViewport,
    stats: Entity<ViewportStats>,
    receiver: HitboxTag,
    focus: FocusHandle,
    focus_subscription: Option<Subscription>,
    capture: Option<(WindowId, PointerCaptureHandle)>,
    camera: Option<ViewportCamera2D>,
    geometry_publication: PrepaintPublicationId,
    geometry: Option<ViewportGeometry>,
    displayed: Option<ViewportFrame>,
    available_picks: Vec<PickCandidate2D>,
    presenting: Option<PendingPresentation>,
    camera_document: Option<DocumentId>,
    scene_revision: (u64, u64),
    scene_ready: bool,
    #[cfg(feature = "native-smoke")]
    presented_preview: Option<((u64, u64), Instant)>,
    selection: Vec<EntityUuid>,
    tool: ToolMode,
    keys: EditorKeymap,
    dirty: bool,
    render_in_flight: bool,
    renderer_error: Option<Arc<ViewportError>>,
    cursor: Option<PanelPoint>,
    hover: Hover,
    drag: Option<Drag>,
    drop_preview: Option<WorldPoint>,
    #[cfg(feature = "native-smoke")]
    requested_frames: u32,
    #[cfg(feature = "native-smoke")]
    capture_id: u64,
    #[cfg(feature = "native-smoke")]
    capture_error: Option<Arc<ViewportError>>,
    #[cfg(feature = "native-smoke")]
    performance: Option<PerformanceFrames>,
}

#[cfg(feature = "native-smoke")]
#[derive(Clone, Default)]
pub(crate) struct PerformanceFrames {
    pub(crate) first_submission: Option<Instant>,
    pub(crate) last_submission: Option<Instant>,
    pub(crate) submissions: u64,
    pub(crate) status_updates: u64,
    pub(crate) settled: Option<PerformanceBoundary>,
    pub(crate) foreground_samples: Vec<ViewportForegroundTiming>,
    publish_status: bool,
}

#[cfg(feature = "native-smoke")]
#[derive(Clone, Copy)]
pub(crate) struct ViewportForegroundTiming {
    pub(crate) preceding_gpui_submissions: u64,
    pub(crate) elapsed: std::time::Duration,
    pub(crate) deferred_preparation: std::time::Duration,
}

#[cfg(feature = "native-smoke")]
#[derive(Clone, Copy)]
pub(crate) struct PerformanceBoundary {
    pub(crate) at: Instant,
    pub(crate) gpui_submissions: u64,
}

#[cfg(feature = "native-smoke")]
impl PerformanceBoundary {
    pub(crate) fn from_window(window: &Window) -> Self {
        Self {
            at: Instant::now(),
            gpui_submissions: window.present_submission_count(),
        }
    }
}

enum Drag {
    Pan(PanelPoint),
    Gizmo {
        gesture: GizmoDrag2D,
        owner: EditorGesture,
        selection: GizmoSelection2D,
    },
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
struct Hover {
    entity: Option<EntityUuid>,
    gizmo: Option<GizmoHandle>,
}

#[derive(Clone, Copy, PartialEq)]
struct ViewportGeometry {
    window: WindowId,
    bounds: Bounds<Pixels>,
    window_size: Size<Pixels>,
    scale: f32,
}

impl ViewportGeometry {
    fn new(bounds: Bounds<Pixels>, window: &Window) -> Self {
        Self {
            window: window.window_handle().window_id(),
            bounds,
            window_size: window.viewport_size(),
            scale: window.scale_factor(),
        }
    }

    fn matches(self, window: &Window) -> bool {
        self == Self::new(self.bounds, window)
    }
}

struct ViewportFrame {
    geometry: ViewportGeometry,
    camera: ViewportCamera2D,
    revision: (u64, u64),
    selection: Vec<EntityUuid>,
    picks: Vec<PickCandidate2D>,
    tool: ToolMode,
    gizmo: Option<Gizmo2D>,
    hover: Hover,
    #[cfg(feature = "native-smoke")]
    capture_id: Option<u64>,
}

impl ViewportFrame {
    fn has_same_input_geometry(&self, other: &Self) -> bool {
        self.geometry == other.geometry
            && self.revision == other.revision
            && self.camera == other.camera
            && self.selection == other.selection
            && self.tool == other.tool
            && self.gizmo == other.gizmo
            && self.picks == other.picks
    }
}

struct PendingPresentation {
    changes_input_geometry: bool,
    _subscription: Subscription,
}

impl ViewportPanel {
    pub fn new(
        workspace: Entity<Workspace>,
        preview: EditorViewport,
        cx: &mut Context<Self>,
    ) -> Self {
        cx.observe(&workspace, |_, _, cx| cx.notify()).detach();
        Self {
            workspace,
            preview,
            stats: cx.new(|_| ViewportStats::default()),
            receiver: HitboxTag::new(),
            focus: cx.focus_handle(),
            focus_subscription: None,
            capture: None,
            camera: None,
            geometry_publication: PrepaintPublicationId::new(),
            geometry: None,
            displayed: None,
            available_picks: Vec::new(),
            presenting: None,
            camera_document: None,
            scene_revision: (0, 0),
            scene_ready: false,
            #[cfg(feature = "native-smoke")]
            presented_preview: None,
            selection: Vec::new(),
            tool: ToolMode::Select,
            keys: EditorKeymap::default(),
            dirty: true,
            render_in_flight: false,
            renderer_error: None,
            cursor: None,
            hover: Hover::default(),
            drag: None,
            drop_preview: None,
            #[cfg(feature = "native-smoke")]
            requested_frames: 0,
            #[cfg(feature = "native-smoke")]
            capture_id: 0,
            #[cfg(feature = "native-smoke")]
            capture_error: None,
            #[cfg(feature = "native-smoke")]
            performance: None,
        }
    }

    pub fn receiver(&self) -> HitboxTag {
        self.receiver
    }

    #[cfg(feature = "native-smoke")]
    pub(crate) fn request_frames(&mut self, frames: u32, cx: &mut Context<Self>) {
        self.performance = None;
        self.begin_capture(frames);
        self.dirty = true;
        cx.notify();
    }

    #[cfg(feature = "native-smoke")]
    pub(crate) fn stats(&self) -> ViewportStats {
        self.preview.stats()
    }

    #[cfg(feature = "native-smoke")]
    pub(crate) fn capture_pending(&self) -> bool {
        self.requested_frames != 0
    }

    #[cfg(feature = "native-smoke")]
    fn begin_capture(&mut self, count: u32) {
        self.capture_id += 1;
        self.requested_frames = count;
        self.capture_error = None;
    }

    #[cfg(feature = "native-smoke")]
    pub(crate) fn capture_failure(&self) -> Option<anyhow::Error> {
        self.renderer_error
            .as_ref()
            .or(self.capture_error.as_ref())
            .map(|error| anyhow::Error::new(Arc::clone(error)))
    }

    pub(crate) fn stats_entity(&self) -> &Entity<ViewportStats> {
        &self.stats
    }

    #[cfg(feature = "native-smoke")]
    pub(crate) fn presented_preview(&self) -> Option<((u64, u64), Instant)> {
        self.presented_preview
    }

    #[cfg(feature = "native-smoke")]
    pub(crate) fn request_probe_frame(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if self.render_in_flight {
            return false;
        }
        if let Some(geometry) = self.geometry {
            self.frame(geometry, window, cx);
        }
        self.render_in_flight
    }

    #[cfg(feature = "native-smoke")]
    pub(crate) fn presented_view(&self) -> Option<(WindowId, &[EntityUuid])> {
        let frame = self.displayed.as_ref()?;
        (self.geometry == Some(frame.geometry)).then_some((frame.geometry.window, &frame.selection))
    }

    #[cfg(feature = "native-smoke")]
    pub(crate) fn request_performance_frames(
        &mut self,
        count: u32,
        publish_status: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> anyhow::Result<()> {
        use anyhow::Context as _;

        if let Some(error) = self.capture_failure() {
            return Err(error);
        }
        let geometry = self
            .geometry
            .context("The viewport has no painted bounds")?;
        anyhow::ensure!(
            geometry.matches(window),
            "The viewport is not in the capture window"
        );
        anyhow::ensure!(self.requested_frames == 0, "A viewport capture is active");
        self.begin_capture(count);
        self.performance = Some(PerformanceFrames {
            publish_status,
            ..Default::default()
        });
        self.schedule_frame(window, cx);
        Ok(())
    }

    #[cfg(feature = "native-smoke")]
    pub(crate) fn completed_performance_frames(&self) -> Option<&PerformanceFrames> {
        self.performance
            .as_ref()
            .filter(|measurement| measurement.settled.is_some())
    }

    fn frame(&mut self, geometry: ViewportGeometry, window: &mut Window, cx: &mut Context<Self>) {
        if self.geometry != Some(geometry)
            || !geometry.matches(window)
            || self.render_in_flight
            || self.presenting.is_some()
            || self.renderer_error.is_some()
        {
            return;
        }
        #[cfg(feature = "native-smoke")]
        let timing = (self.performance.is_some() && self.requested_frames != 0)
            .then(|| PerformanceBoundary::from_window(window));
        self.queue_frame(geometry, window, cx);
        #[cfg(feature = "native-smoke")]
        self.record_foreground(timing, Default::default());
    }

    #[cfg(feature = "native-smoke")]
    fn record_foreground(
        &mut self,
        timing: Option<PerformanceBoundary>,
        deferred_preparation: std::time::Duration,
    ) {
        if let Some(timing) = timing
            && let Some(measurement) = &mut self.performance
        {
            measurement
                .foreground_samples
                .push(ViewportForegroundTiming {
                    preceding_gpui_submissions: timing.gpui_submissions,
                    elapsed: timing.at.elapsed(),
                    deferred_preparation,
                });
        }
    }

    fn queue_frame(
        &mut self,
        geometry: ViewportGeometry,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(size) = PanelSize::new(
            geometry.bounds.size.width.to_f64() as f32,
            geometry.bounds.size.height.to_f64() as f32,
        ) else {
            return;
        };
        let workspace = self.workspace.read(cx);
        let revision = workspace.preview_revision();
        if self.scene_revision != revision {
            let scene = workspace.session.preview_scene();
            let result = self
                .preview
                .set_prepared_scene(scene, workspace.preview_assets());
            self.scene_revision = revision;
            self.scene_ready = result.is_ok();
            if let Err(error) = result {
                self.dirty = false;
                if matches!(error, ViewportError::UnpreparedAsset(_)) {
                    workspace.request_preview_assets();
                } else {
                    self.report(format!("{error:#}"), cx);
                }
                return;
            }
            if self.camera_document != Some(scene.id) {
                self.camera = None;
                self.camera_document = Some(scene.id);
            }
        }
        if !self.scene_ready {
            return;
        }
        self.selection.clear();
        self.selection
            .extend_from_slice(workspace.session.selection().entities());
        self.dirty = false;
        let camera = if let Some(camera) = &mut self.camera {
            camera.resize(size);
            *camera
        } else {
            let camera = self.fit(size, false);
            self.camera = Some(camera);
            camera
        };
        let gizmo = self.active_gizmo();
        let hover = self.hover_at(&camera, gizmo);
        let overlay = self.overlay(&camera, geometry.scale, gizmo, hover);
        let render = match self.preview.render(&camera, geometry.scale, overlay) {
            Ok(render) => render,
            Err(error) => {
                self.render_failed(error, cx);
                return;
            }
        };
        let mut picks = std::mem::take(&mut self.available_picks);
        self.preview.collect_picks(&mut picks);
        self.render_in_flight = true;
        let frame = ViewportFrame {
            geometry,
            camera,
            revision,
            selection: self.selection.clone(),
            picks,
            tool: self.tool,
            gizmo,
            hover,
            #[cfg(feature = "native-smoke")]
            capture_id: (self.requested_frames != 0).then_some(self.capture_id),
        };
        cx.spawn_in(window, async move |view, cx| {
            let result = render.await;
            if cx
                .update(|window, cx| {
                    let _ = view.update(cx, |view, cx| {
                        #[cfg(feature = "native-smoke")]
                        let timing = (view.performance.is_some() && view.is_capture_frame(&frame))
                            .then(|| PerformanceBoundary::from_window(window));
                        let published = view.publish_frame(frame, result, window, cx);
                        #[cfg(feature = "native-smoke")]
                        view.record_foreground(timing, Default::default());
                        if published {
                            window.request_presentation_after_update(cx);
                        }
                    });
                })
                .is_err()
            {
                let _ = view.update(cx, |view, cx| {
                    view.render_in_flight = false;
                    view.dirty = true;
                    cx.notify();
                });
            }
        })
        .detach();
    }

    fn publish_frame(
        &mut self,
        frame: ViewportFrame,
        result: Result<RenderedViewport, ViewportError>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        self.render_in_flight = false;
        let result = match result {
            Err(error) if error.requires_restart() => {
                self.render_failed(error, cx);
                return false;
            }
            result => result,
        };
        if !self.frame_geometry_is_current(&frame, window)
            || !self.frame_content_is_current(&frame, cx)
        {
            self.available_picks = frame.picks;
            self.dirty = true;
            cx.notify();
            return false;
        }
        let rendered = match result {
            Ok(rendered) => rendered,
            Err(ViewportError::TargetsBusy) => {
                self.preview.record_targets_busy();
                self.available_picks = frame.picks;
                self.schedule_frame(window, cx);
                return false;
            }
            Err(error) => {
                self.render_failed(error, cx);
                return false;
            }
        };
        #[cfg(feature = "native-smoke")]
        let submitted_at = rendered.submitted_at();
        let previous_revision = window.rendered_frame_revision();
        let (outcome, texture) = match self.preview.publish(window, rendered) {
            Ok(outcome) => outcome,
            Err(error) => {
                self.render_failed(error, cx);
                return false;
            }
        };
        let view = cx.weak_entity();
        let retained = (outcome == RenderOutcome::Updated).then_some(previous_revision);
        #[cfg(feature = "native-smoke")]
        let capture_frame = self.is_capture_frame(&frame);
        self.presenting = Some(PendingPresentation {
            changes_input_geometry: self
                .displayed
                .as_ref()
                .is_none_or(|displayed| !frame.has_same_input_geometry(displayed)),
            _subscription: window.on_next_image_presentation(
                &texture,
                move |receipt, window, cx| {
                    let _ = view.update(cx, |view, cx| {
                        view.frame_presented(frame, retained, receipt, window, cx);
                    });
                },
            ),
        });
        if outcome == RenderOutcome::Imported {
            cx.notify();
        }
        #[cfg(feature = "native-smoke")]
        if capture_frame {
            let publish_status = self.performance.as_mut().is_some_and(|sample| {
                sample.first_submission.get_or_insert(submitted_at);
                sample.last_submission = Some(submitted_at);
                sample.submissions += 1;
                sample.status_updates += u64::from(sample.publish_status);
                sample.publish_status
            });
            if publish_status {
                self.publish_stats(cx);
            }
        }
        true
    }

    fn frame_geometry_is_current(&self, frame: &ViewportFrame, window: &Window) -> bool {
        self.geometry == Some(frame.geometry) && frame.geometry.matches(window)
    }

    fn frame_content_is_current(&self, frame: &ViewportFrame, cx: &Context<Self>) -> bool {
        let workspace = self.workspace.read(cx);
        frame.revision == workspace.preview_revision()
            && frame.selection == workspace.session.selection().entities()
            && frame.tool == self.tool
    }

    fn frame_presented(
        &mut self,
        frame: ViewportFrame,
        retained_revision: Option<u64>,
        receipt: ImagePresentation,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        #[cfg(feature = "native-smoke")]
        let capture_frame = self.is_capture_frame(&frame);
        #[cfg(feature = "native-smoke")]
        let timing = (capture_frame && self.performance.is_some()).then(|| PerformanceBoundary {
            at: Instant::now(),
            gpui_submissions: receipt.submission_count - 1,
        });
        self.presenting = None;
        if !self.frame_geometry_is_current(&frame, window) {
            self.available_picks = frame.picks;
            self.dirty = true;
            cx.notify();
            return;
        }
        if retained_revision == Some(receipt.frame_revision) {
            self.preview.record_retained_presentation();
        }
        #[cfg(feature = "native-smoke")]
        {
            if self
                .presented_preview
                .is_none_or(|(previous, _)| previous != frame.revision)
            {
                self.presented_preview = Some((frame.revision, Instant::now()));
            }
            if capture_frame {
                self.requested_frames -= 1;
            }
        }
        let geometry = frame.geometry;
        let current = self.frame_content_is_current(&frame, cx);
        if !self.dirty {
            self.hover = frame.hover;
        }
        if let Some(previous) = self.displayed.replace(frame) {
            self.available_picks = previous.picks;
        }
        #[cfg(feature = "native-smoke")]
        let static_capture = capture_frame
            && self
                .performance
                .as_ref()
                .is_some_and(|sample| !sample.publish_status);
        #[cfg(not(feature = "native-smoke"))]
        let static_capture = false;
        if !static_capture {
            self.publish_stats(cx);
        }
        #[cfg(feature = "native-smoke")]
        {
            self.record_foreground(timing, receipt.deferred_preparation);
            if capture_frame
                && self.requested_frames == 0
                && let Some(sample) = &mut self.performance
            {
                sample.settled = Some(PerformanceBoundary::from_window(window));
            }
        }
        if self.dirty || !current || self.capture_needs_frame() {
            self.frame(geometry, window, cx);
        }
    }

    #[cfg(feature = "native-smoke")]
    fn is_capture_frame(&self, frame: &ViewportFrame) -> bool {
        self.requested_frames != 0 && frame.capture_id == Some(self.capture_id)
    }

    fn capture_needs_frame(&self) -> bool {
        #[cfg(feature = "native-smoke")]
        return self.requested_frames != 0;
        #[cfg(not(feature = "native-smoke"))]
        false
    }

    fn schedule_frame(&self, window: &mut Window, cx: &Context<Self>) {
        if let Some(geometry) = self.geometry.filter(|geometry| geometry.matches(window)) {
            cx.on_next_frame(window, move |view, window, cx| {
                view.frame(geometry, window, cx)
            });
        }
    }

    fn accept_geometry(
        &mut self,
        geometry: ViewportGeometry,
        capture: PointerCaptureHandle,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !geometry.matches(window) || !window.subtree_presentation().is_interactive() {
            return;
        }
        if self.capture != Some((geometry.window, capture)) {
            self.finish_drag(true, window, cx);
            self.capture = Some((geometry.window, capture));
            self.focus_subscription = Some(cx.on_blur(&self.focus, window, |view, window, cx| {
                view.finish_drag(true, window, cx);
            }));
        }
        if self.geometry.replace(geometry) != Some(geometry)
            || self.preview.texture(window).is_none()
        {
            self.clear_input_frame();
            self.dirty = true;
        }
        let workspace = self.workspace.read(cx);
        if !self.render_in_flight
            && self.presenting.is_none()
            && self.renderer_error.is_none()
            && (self.dirty
                || workspace.preview_revision() != self.scene_revision
                || workspace.session.selection().entities() != self.selection
                || self.capture_needs_frame())
        {
            self.schedule_frame(window, cx);
        }
    }

    fn detach_geometry(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self
            .geometry
            .is_some_and(|geometry| geometry.window == window.window_handle().window_id())
        {
            self.finish_drag(true, window, cx);
            self.geometry = None;
            self.capture = None;
            self.focus_subscription = None;
            self.clear_input_frame();
        }
    }

    fn clear_input_frame(&mut self) {
        self.presenting = None;
        if let Some(previous) = self.displayed.take() {
            self.available_picks = previous.picks;
        }
    }

    fn render_failed(&mut self, error: ViewportError, cx: &mut Context<Self>) {
        let error = Arc::new(error);
        if error.requires_restart() {
            self.report(
                format!("{error:#}. Restart the editor to restore the viewport."),
                cx,
            );
            self.renderer_error = Some(Arc::clone(&error));
        } else {
            self.report(format!("{error:#}"), cx);
        }
        #[cfg(feature = "native-smoke")]
        if self.requested_frames != 0 {
            self.requested_frames = 0;
            self.capture_error = Some(error);
        }
    }

    fn publish_stats(&self, cx: &mut Context<Self>) {
        let stats = self.preview.stats();
        self.stats.update(cx, |previous, cx| {
            if *previous != stats {
                *previous = stats;
                cx.notify();
            }
        });
    }

    fn fit(&self, size: PanelSize, selection_only: bool) -> ViewportCamera2D {
        let selection = if selection_only {
            &self.selection[..]
        } else {
            &[]
        };
        let bounds = self.preview.scene_bounds(selection).or_else(|| {
            if selection.is_empty() {
                None
            } else {
                self.preview.scene_bounds(&[])
            }
        });
        let (center, extent) = bounds.map_or(
            (Vec2::ZERO, Vec2::new(740.0, 400.0).as_dvec2()),
            |[min, max]| {
                let min = min.as_dvec2();
                let max = max.as_dvec2();
                (((min + max) * 0.5).as_vec2(), (max - min) + 64.0)
            },
        );
        let zoom = (size.as_vec2().as_dvec2() / extent).min_element() as f32;
        ViewportCamera2D::new(
            size,
            WorldPoint(center),
            zoom.max(ViewportCamera2D::MIN_ZOOM),
        )
        .expect("finite scene bounds and panel size")
    }

    fn report(&self, message: String, cx: &mut Context<Self>) {
        self.workspace
            .update(cx, |workspace, cx| workspace.warn(message, cx));
    }

    fn local(&self, position: Point<Pixels>) -> Option<PanelPoint> {
        let offset = position - self.geometry?.bounds.origin;
        Some(PanelPoint(Vec2::new(
            offset.x.to_f64() as f32,
            offset.y.to_f64() as f32,
        )))
    }

    fn active_gizmo(&self) -> Option<Gizmo2D> {
        let affine = self.preview.world_affine(*self.selection.last()?)?;
        let axis = affine.matrix2.x_axis;
        Gizmo2D::new(WorldPoint(affine.translation), axis.y.atan2(axis.x))
    }

    fn hover_at(&self, camera: &ViewportCamera2D, gizmo: Option<Gizmo2D>) -> Hover {
        let Some(cursor) = self.cursor.filter(|&cursor| camera.contains(cursor)) else {
            return Hover::default();
        };
        Hover {
            entity: self
                .displayed
                .as_ref()
                .filter(|frame| frame.revision == self.scene_revision)
                .and_then(|frame| camera.pick(cursor, &frame.picks))
                .filter(|entity| !self.selection.contains(entity)),
            gizmo: gizmo.and_then(|gizmo| gizmo.hit_test(camera, self.tool, cursor)),
        }
    }

    fn overlay(
        &self,
        camera: &ViewportCamera2D,
        scale: f32,
        gizmo: Option<Gizmo2D>,
        hover: Hover,
    ) -> OverlayFrame {
        let width = scale.clamp(1.0, 3.0);
        let mut overlay = OverlayFrame {
            grid: Some(OverlayGrid::default()),
            ..Default::default()
        };
        self.preview.append_colliders(
            &mut overlay,
            OverlayStroke::new(Color::rgba(0.22, 0.63, 0.49, 0.35), width),
        );
        if let Some(hovered) = hover.entity
            && let Some(quad) = self.preview.selection_quad(hovered)
        {
            overlay.primitives.push(OverlayPrimitive::Rect {
                corners: quad.world_corners().map(|corner| corner.0),
                stroke: OverlayStroke::new(Color::rgba(0.45, 0.66, 0.71, 0.6), width),
            });
        }
        for &selected in &self.selection {
            if let Some(quad) = self.preview.selection_quad(selected) {
                overlay.primitives.push(OverlayPrimitive::Rect {
                    corners: quad.world_corners().map(|corner| corner.0),
                    stroke: OverlayStroke::new(Color::rgba(0.12, 0.62, 0.54, 1.0), width * 2.0),
                });
            }
        }
        if let Some(geometry) = gizmo.and_then(|gizmo| gizmo.geometry(camera, self.tool)) {
            add_gizmo(&mut overlay.primitives, geometry, hover.gizmo, width);
        }
        if let Some(center) = self.drop_preview {
            let extent = Vec2::splat(16.0);
            overlay.primitives.push(OverlayPrimitive::rectangle(
                center.0 - extent,
                center.0 + extent,
                OverlayStroke::new(Color::rgba(0.12, 0.62, 0.54, 0.9), width * 2.0),
            ));
        }
        overlay
    }

    fn input_frame(&self, window: &Window) -> Option<&ViewportFrame> {
        // A native attempt prepared before an image update can still sample the new backing.
        // Pause picking until a submission ordered after the update confirms what it drew.
        if self
            .presenting
            .as_ref()
            .is_some_and(|pending| pending.changes_input_geometry)
            || self.renderer_error.is_some()
        {
            return None;
        }
        self.displayed
            .as_ref()
            .filter(|frame| self.frame_geometry_is_current(frame, window))
    }

    fn pressed(
        &mut self,
        targeted: &TargetedEvent<MouseDownEvent>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.drag.is_some() {
            return;
        }
        let Ok(position) = targeted.target_local_position() else {
            return;
        };
        let MouseDownEvent {
            button, modifiers, ..
        } = *targeted.window_event();
        let cursor = panel_point(position);
        let Some(frame) = self.input_frame(window) else {
            return;
        };
        let Some((_, capture)) = self.capture else {
            return;
        };
        window.focus(&self.focus, cx);
        if button == MouseButton::Middle || (button == MouseButton::Left && modifiers.alt) {
            if window.capture_pointer(&capture, button).is_ok() {
                self.drag = Some(Drag::Pan(cursor));
                cx.stop_propagation();
            }
            return;
        }
        let workspace = self.workspace.read(cx);
        if workspace.session.gesture_active() || !self.frame_content_is_current(frame, cx) {
            return;
        }
        let camera = frame.camera;
        if let Some(gizmo) = frame.gizmo
            && let Some(gesture) = gizmo.begin_drag(&camera, frame.tool, cursor)
        {
            let selection = match GizmoSelection2D::capture(&workspace.session, gizmo, |entity| {
                self.preview.parent_affine(entity)
            }) {
                Ok(Some(selection)) => selection,
                Ok(None) => {
                    self.report("The selection has an invalid parent transform".into(), cx);
                    return;
                }
                Err(error) => {
                    self.report(error.to_string(), cx);
                    return;
                }
            };
            if window.capture_pointer(&capture, button).is_err() {
                return;
            }
            if let Some(owner) = self.workspace.update(cx, Workspace::begin_gesture) {
                self.drag = Some(Drag::Gizmo {
                    gesture,
                    owner,
                    selection,
                });
                cx.stop_propagation();
            } else {
                let _ = window.release_pointer(&capture);
            }
            return;
        }
        if frame.tool == ToolMode::TileBrush
            && let Some(point) = camera.panel_to_world(cursor)
            && let Some(point) = GridSnap2D::new(32.0).and_then(|snap| snap.snap_point(point))
        {
            self.workspace.update(cx, |workspace, cx| {
                if let Some(path) = workspace.selected_asset.clone().filter(|path| {
                    nara_editor_core::AssetKind::of(path) == nara_editor_core::AssetKind::Image
                }) {
                    workspace.create(point.0, Some(path), None, cx);
                } else {
                    workspace.warn("Select a PNG in Assets before painting", cx);
                }
            });
            return;
        }
        let entity = camera.pick(cursor, &frame.picks);
        self.workspace.update(cx, |workspace, cx| {
            if let Some(entity) = entity {
                let mode = if modifiers.secondary(cx) || modifiers.shift {
                    SelectionMode::Toggle
                } else {
                    SelectionMode::Replace
                };
                workspace.session.selection_mut().select(entity, mode, &[]);
            } else if !modifiers.shift && !modifiers.secondary(cx) {
                workspace.session.selection_mut().clear();
            }
            cx.notify();
        });
    }

    fn moved(&mut self, point: PanelPoint, shift: bool, cx: &mut Context<Self>) {
        self.cursor = Some(point);
        let mut changed = false;
        if let Some(drag) = &mut self.drag {
            match drag {
                Drag::Pan(last) => {
                    if let Some(camera) = &mut self.camera
                        && point != *last
                    {
                        changed = camera.pan(point.0 - last.0).is_some();
                    }
                    *last = point;
                }
                Drag::Gizmo {
                    gesture,
                    owner,
                    selection,
                } => {
                    let delta = if shift {
                        gesture.update_snapped(point, GridSnap2D::new(32.0).unwrap())
                    } else {
                        gesture.update(point)
                    };
                    if let Some(delta) = delta {
                        changed = self.workspace.update(cx, |workspace, cx| {
                            match selection.command(delta) {
                                Ok(command) => workspace.apply_gesture(owner, command, cx),
                                Err(error) => {
                                    workspace.warn(error.to_string(), cx);
                                    false
                                }
                            }
                        });
                    }
                }
            }
        }
        let hover = self.displayed.as_ref().map_or(Hover::default(), |frame| {
            self.hover_at(&frame.camera, frame.gizmo)
        });
        if changed || hover != self.hover {
            self.hover = hover;
            self.dirty = true;
            cx.notify();
        }
    }

    fn finish_drag(&mut self, cancel: bool, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(drag) = self.drag.take() {
            if let Some((owner, capture)) = self.capture
                && owner == window.window_handle().window_id()
            {
                let _ = window.release_pointer(&capture);
            }
            if let Drag::Gizmo { owner, .. } = drag {
                self.workspace.update(cx, |workspace, cx| {
                    if cancel {
                        workspace.cancel_gesture(&owner, cx);
                    } else {
                        workspace.end_gesture(&owner, cx);
                    }
                });
            }
            self.dirty = true;
            cx.notify();
        }
    }

    fn keyboard(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let key = &event.keystroke;
        let Some(action) = self.keys.resolve(
            ActionContext::Viewport,
            &key.key,
            key.modifiers.secondary(cx),
            key.modifiers.shift,
        ) else {
            return;
        };
        cx.stop_propagation();
        match action {
            EditorAction::Cancel => self.finish_drag(true, window, cx),
            EditorAction::Tool(mode) => {
                self.finish_drag(true, window, cx);
                self.tool = mode;
            }
            EditorAction::FrameSelection => {
                if self.drag.is_none()
                    && let Some(camera) = self.camera
                {
                    self.camera = Some(self.fit(camera.panel_size(), true));
                }
            }
            EditorAction::Save => self.workspace.update(cx, Workspace::save),
            EditorAction::Undo => self.workspace.update(cx, Workspace::undo),
            EditorAction::Redo => self.workspace.update(cx, Workspace::redo),
            EditorAction::Delete => self.workspace.update(cx, Workspace::delete_selection),
        }
        self.dirty = true;
        cx.notify();
    }

    fn toolbar(&self, cx: &Context<Self>) -> Div {
        let workspace = self.workspace.read(cx);
        let status = workspace.status;
        let pending = workspace.control_pending();
        let editing = workspace.session.gesture_active();
        let trust = workspace.trust();
        let header = workspace
            .session
            .document()
            .path()
            .and_then(|path| path.file_name())
            .and_then(|name| name.to_str())
            .unwrap_or("Untitled Scene");
        let title = if workspace.session.is_dirty() {
            format!("{header} •")
        } else {
            header.to_owned()
        };
        let mode_label = match self.tool {
            ToolMode::Select => "Select",
            ToolMode::Move => "Move",
            ToolMode::Rotate => "Rotate",
            ToolMode::Scale => "Scale",
            ToolMode::TileBrush => "Tile Brush",
        };
        let modes = [
            ("select", "Q", ToolMode::Select),
            ("move", "W", ToolMode::Move),
            ("rotate", "E", ToolMode::Rotate),
            ("scale", "R", ToolMode::Scale),
            ("brush", "B", ToolMode::TileBrush),
        ];
        let doc = theme::toolbar()
            .child(div().flex_1().min_w_0().truncate().child(title))
            .child(
                theme::button("save", "Save").disabled(editing).on_click(
                    cx.listener(|view, _, _, cx| view.workspace.update(cx, Workspace::save)),
                ),
            )
            .child(
                theme::button("undo", "Undo")
                    .disabled(!workspace.session.can_undo())
                    .on_click(
                        cx.listener(|view, _, _, cx| view.workspace.update(cx, Workspace::undo)),
                    ),
            )
            .child(
                theme::button("redo", "Redo")
                    .disabled(!workspace.session.can_redo())
                    .on_click(
                        cx.listener(|view, _, _, cx| view.workspace.update(cx, Workspace::redo)),
                    ),
            )
            .when(trust == ProjectTrust::Untrusted, |div| {
                div.child(
                    theme::button("trust", "Trust Project").on_click(cx.listener(
                        |view, _, _, cx| view.workspace.update(cx, Workspace::trust_project),
                    )),
                )
            })
            .child(
                theme::button("schema", "Refresh Schema")
                    .disabled(status != JobStatus::Idle || trust != ProjectTrust::Trusted)
                    .on_click(cx.listener(|view, _, _, cx| {
                        view.workspace.update(cx, Workspace::refresh_schema)
                    })),
            );
        let transport = theme::toolbar()
            .children(modes.map(|(id, label, mode)| {
                theme::button(id, label)
                    .bg(rgb(if mode == self.tool {
                        theme::SELECTED
                    } else {
                        theme::HOVER
                    }))
                    .on_click(cx.listener(move |view, _, window, cx| {
                        view.finish_drag(true, window, cx);
                        view.tool = mode;
                        view.dirty = true;
                        cx.notify();
                    }))
            }))
            .child(div().text_color(rgb(theme::MUTED)).child(mode_label))
            .child(div().flex_1().min_w_0())
            .when(status != JobStatus::Idle, |div| {
                div.child(div_label(if workspace.steps == 0 {
                    status.label().to_owned()
                } else {
                    format!("{} · step {}", status.label(), workspace.steps)
                }))
            })
            .child(
                theme::button("play", "Play")
                    .disabled(
                        editing || status != JobStatus::Idle || trust != ProjectTrust::Trusted,
                    )
                    .on_click(
                        cx.listener(|view, _, _, cx| view.workspace.update(cx, Workspace::play)),
                    ),
            )
            .child(
                theme::button(
                    "pause",
                    if status == JobStatus::Paused {
                        "Resume"
                    } else {
                        "Pause"
                    },
                )
                .disabled(pending || !matches!(status, JobStatus::Running | JobStatus::Paused))
                .on_click(cx.listener(|view, _, _, cx| {
                    view.workspace.update(cx, |workspace, cx| {
                        workspace.control(
                            if workspace.status == JobStatus::Paused {
                                PlayControl::Resume
                            } else {
                                PlayControl::Pause
                            },
                            cx,
                        )
                    });
                })),
            )
            .child(
                theme::button("step", "Step")
                    .disabled(pending || status != JobStatus::Paused)
                    .on_click(cx.listener(|view, _, _, cx| {
                        view.workspace
                            .update(cx, |workspace, cx| workspace.control(PlayControl::Step, cx))
                    })),
            )
            .child(
                theme::button("stop", "Stop")
                    .disabled(matches!(status, JobStatus::Idle | JobStatus::Stopping))
                    .on_click(
                        cx.listener(|view, _, _, cx| view.workspace.update(cx, Workspace::stop)),
                    ),
            );
        div()
            .flex()
            .flex_col()
            .flex_shrink_0()
            .child(doc)
            .child(transport)
    }
}

impl Render for ViewportPanel {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let window_id = window.window_handle().window_id();
        let capture = self
            .capture
            .filter(|(owner, _)| *owner == window_id)
            .map_or_else(
                || window.new_pointer_capture_handle(),
                |(_, capture)| capture,
            );
        let publication = self.geometry_publication;
        let view = cx.weak_entity();
        let cancel = view.clone();
        let drawing = self.preview.texture(window).cloned();
        let painted = canvas(
            move |bounds, window, _| {
                let geometry = ViewportGeometry::new(bounds, window);
                let detach = view.clone();
                window.record_prepaint_window_transaction(
                    publication,
                    move |_, window, cx| {
                        let _ = view.update(cx, |view, cx| {
                            view.accept_geometry(geometry, capture, window, cx)
                        });
                    },
                    move |_, window, cx| {
                        let _ = detach.update(cx, |view, cx| view.detach_geometry(window, cx));
                    },
                );
            },
            move |bounds, (), window, _| {
                window.on_pointer_cancel(move |_, phase, window, cx| {
                    if phase == open_gpui::DispatchPhase::Bubble {
                        let _ = cancel.update(cx, |view, cx| view.finish_drag(true, window, cx));
                    }
                });
                if let Some(texture) = &drawing {
                    let _ = window.paint_image_texture(bounds, Default::default(), texture);
                }
            },
        )
        .absolute()
        .size_full();

        let surface = div()
            .id("scene-view-surface")
            .relative()
            .min_h_0()
            .min_w_0()
            .flex_1()
            .overflow_hidden()
            .bg(rgb(theme::CANVAS))
            .track_focus(&self.focus)
            .track_pointer_capture(&capture)
            .on_key_down(cx.listener(Self::keyboard))
            .on_mouse_down(MouseButton::Left, cx.listener(Self::pressed))
            .on_mouse_down(MouseButton::Middle, cx.listener(Self::pressed))
            .on_mouse_move(
                cx.listener(|view, event: &TargetedEvent<MouseMoveEvent>, _, cx| {
                    if let Ok(position) = event.target_local_position() {
                        view.moved(
                            panel_point(position),
                            event.window_event().modifiers.shift,
                            cx,
                        );
                    }
                }),
            )
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|view, event: &TargetedEvent<MouseUpEvent>, window, cx| {
                    if view.drag.is_some()
                        && let Ok(position) = event.target_local_position()
                    {
                        view.moved(
                            panel_point(position),
                            event.window_event().modifiers.shift,
                            cx,
                        );
                    }
                    view.finish_drag(false, window, cx);
                }),
            )
            .on_mouse_up(
                MouseButton::Middle,
                cx.listener(|view, _, window, cx| view.finish_drag(false, window, cx)),
            )
            .on_raw_scroll_wheel(
                cx.listener(|view, event: &open_gpui::ScrollEvent, window, cx| {
                    if view.drag.is_some()
                        || !view
                            .geometry
                            .is_some_and(|geometry| geometry.matches(window))
                    {
                        return;
                    }
                    let Some(point) = view.local(event.position) else {
                        return;
                    };
                    let zoom = (event.delta.pixel_delta(px(20.0)).y.to_f64() as f32 * 0.006)
                        .clamp(-1.0, 1.0)
                        .exp();
                    if let Some(camera) = &mut view.camera {
                        camera.zoom_at(point, zoom);
                    }
                    view.dirty = true;
                    cx.stop_propagation();
                    cx.notify();
                }),
            )
            .on_hover(cx.listener(|view, hovered: &bool, _, cx| {
                if !*hovered && view.drag.is_none() {
                    view.cursor = None;
                    let had_preview = view.drop_preview.take().is_some();
                    if view.hover != Hover::default() || had_preview {
                        view.hover = Hover::default();
                        view.dirty = true;
                        cx.notify();
                    }
                }
            }))
            .on_drag_move(cx.listener(
                |view, event: &open_gpui::DragMoveEvent<ImageDrag>, window, cx| {
                    view.drop_preview = event.target_local_position().ok().and_then(|point| {
                        view.input_frame(window)?
                            .camera
                            .panel_to_world(panel_point(point))
                    });
                    view.dirty = true;
                    cx.notify();
                },
            ))
            .on_drop(
                cx.listener(|view, drop: &open_gpui::DropEvent<ImageDrag>, window, cx| {
                    let revision = view.workspace.read(cx).preview_revision();
                    let frame = view
                        .input_frame(window)
                        .filter(|frame| frame.revision == revision);
                    let point = drop
                        .pointer()
                        .target_local_position()
                        .ok()
                        .and_then(|point| frame?.camera.panel_to_world(panel_point(point)));
                    if let Some(point) = point {
                        let id = drop.value().id;
                        view.workspace
                            .update(cx, |workspace, cx| workspace.create_image(point.0, id, cx));
                    }
                    view.drop_preview = None;
                    view.dirty = true;
                    cx.notify();
                }),
            )
            .child(painted);
        theme::panel()
            .hitbox_tag(self.receiver)
            .child(self.toolbar(cx))
            .child(surface)
    }
}

fn div_label(text: String) -> Div {
    div()
        .text_size(px(12.0))
        .text_color(rgb(theme::MUTED))
        .truncate()
        .child(text)
}

fn panel_point(position: Point<Pixels>) -> PanelPoint {
    PanelPoint(Vec2::new(
        position.x.to_f64() as f32,
        position.y.to_f64() as f32,
    ))
}

fn add_gizmo(
    primitives: &mut Vec<OverlayPrimitive>,
    geometry: GizmoGeometry2D,
    hover: Option<GizmoHandle>,
    width: f32,
) {
    let ink = |handle, color| {
        OverlayStroke::new(color, width * if hover == Some(handle) { 3.0 } else { 2.0 })
    };
    match geometry {
        GizmoGeometry2D::Rotate(ring) => primitives.push(OverlayPrimitive::Circle {
            center: ring.pivot.0,
            radius: ring.radius,
            stroke: ink(GizmoHandle::Rotation, Color::rgba(0.19, 0.65, 0.57, 1.0)),
        }),
        GizmoGeometry2D::Move(axes) | GizmoGeometry2D::Scale(axes) => {
            let axis = [
                (
                    axes.x_end.0,
                    ink(GizmoHandle::X, Color::rgba(0.82, 0.24, 0.28, 1.0)),
                ),
                (
                    axes.y_end.0,
                    ink(GizmoHandle::Y, Color::rgba(0.31, 0.70, 0.29, 1.0)),
                ),
            ];
            for (end, stroke) in axis {
                primitives.push(OverlayPrimitive::Line {
                    from: axes.pivot.0,
                    to: end,
                    stroke,
                });
                match geometry {
                    GizmoGeometry2D::Move(_) => primitives.push(OverlayPrimitive::Circle {
                        center: end,
                        radius: axes.handle_radius,
                        stroke,
                    }),
                    _ => primitives.push(OverlayPrimitive::rectangle(
                        end - Vec2::splat(axes.handle_radius),
                        end + Vec2::splat(axes.handle_radius),
                        stroke,
                    )),
                }
            }
            primitives.push(OverlayPrimitive::Circle {
                center: axes.pivot.0,
                radius: axes.center_radius,
                stroke: ink(GizmoHandle::Free, Color::rgba(0.79, 0.87, 0.91, 0.95)),
            });
        }
    }
}
