mod brush;
mod gpu;
mod spatial;

use std::{path::Path, rc::Rc};

use fret_core::input::{CaptureRequest, CursorIcon, InputDeviceId, PointerCapture, PointerId};
use fret_core::{
    InputEvent, InputResponse, KeyCode, NodeId, PointerButton, TextureResolution, UiTree,
};
use fret_host::SharedGpuContext;
use nara_core::{EntityUuid, Vec2, Vec3};
use nara_editor_core::{EditorSession, TileBrushMode, ToolMode};
use nara_editor_core::{
    viewport::{
        CameraFramingGuide2d, Gizmo2D, GizmoDrag2D, GizmoSelection2D, GizmoSnap, GridSnap,
        PanelPoint, PanelSize, Pick2dPolicy, PickEntry2D, TileBrushState, TileGrid, TileStroke,
        ViewportCamera2D, WorldPoint, selected_tilemap,
    },
    viewport3d::{GizmoSelection3d, ViewportCamera3D, ViewportProjection3D},
};
use nara_editor_gizmo::OverlayFrame;
use nara_editor_viewport_wgpu::ai_overlay::AiOverlaySnapshot;
use nara_editor_viewport_wgpu::{
    OverlaySettings2d, OverlayTool2d, PreviewAssets, PreviewError, PreviewScene, PreviewStamp,
    TileBrushOverlay, ViewportError, ViewportLayout, ViewportSnapshot, is_3d, physical_extent,
};
use nara_render_2d::sprite_render::SpriteRenderStats;
use nara_render_3d::CameraShading3d;
use nara_render_core::{
    Extent2d,
    gpu::{TextureCacheStats, WgpuNativeWorkStats},
};
use nara_scene::authoring::SceneDocument;

use crate::workspace::Workspace;
use gpu::HostedViewportGpu;
use spatial::SpatialDrag;
pub use spatial::read_layout;

pub use gpu::{SCENE_TEXTURE_ID, create_shared_gpu};
pub use nara_editor_viewport_wgpu::{DebugOverlays3d, ViewportMode};
pub use spatial::clearance_overlay_from_report;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ViewportStats {
    pub ledger: nara_telemetry::VramLedgerSnapshot,
    submission: Option<(
        nara_telemetry::SubmissionTicket,
        nara_telemetry::Measurement<u64>,
    )>,
    pub rendered_frames: u64,
    pub targets_busy: u64,
    pub image_imports: u64,
    pub image_updates: u64,
    pub retained_presentations: u64,
    pub created_texture_calls: u64,
    pub created_buffer_calls: u64,
    pub gpu_recoveries: u64,
    pub last_work: WgpuNativeWorkStats,
    pub draw_calls: usize,
    pub texture_cache: TextureCacheStats,
    pub extraction: SpriteRenderStats,
    pub residency: Option<nara_render_core::gpu::GpuResidencySnapshot>,
}

enum Start {
    Miss,
    Started(DragAction),
    Rejected,
}

enum DragAction {
    Tiles {
        stroke: Box<TileStroke>,
        grid: TileGrid,
        layout: ViewportLayout,
        camera: ViewportCamera2D,
    },
    Marquee {
        frame: Rc<ViewportSnapshot>,
        start: PanelPoint,
    },
    Fly {
        last: Vec2,
        keys: [bool; 4],
    },
    Spatial(Box<SpatialDrag>),
    Pan {
        last: Vec2,
    },
    Orbit3D {
        last: Vec2,
    },
    Gizmo {
        drag: GizmoDrag2D,
        selection: GizmoSelection2D,
    },
}

impl DragAction {
    fn sample_gizmo(
        &mut self,
        workspace: &mut Workspace,
        tree: &UiTree,
        node: NodeId,
        point: [f32; 2],
        snap: GizmoSnap,
    ) -> bool {
        match self {
            Self::Spatial(drag) => drag.sample(workspace, drag.layout.local(point), snap),
            Self::Gizmo { drag, selection } => {
                let Some(bounds) = tree.bounds(node) else {
                    return false;
                };
                let local = PanelPoint(Vec2::new(point[0] - bounds.x, point[1] - bounds.y));
                let Some(delta) = drag.update(local, snap) else {
                    return false;
                };
                let document = workspace.active_tab().id;
                match selection.apply_in_workspace(&mut workspace.documents, document, delta) {
                    Ok(changed) => changed,
                    Err(error) => {
                        workspace.warn(error.to_string());
                        false
                    }
                }
            }
            _ => false,
        }
    }

    fn finish(self, workspace: &mut Workspace, commit: bool) -> bool {
        let id = workspace.active_tab().id;
        let result = match self {
            Self::Tiles { stroke, .. } => {
                if let Err(error) = stroke.finish(&mut workspace.documents, commit) {
                    workspace.warn(error.to_string());
                }
                return true;
            }
            Self::Gizmo { selection, .. } => {
                selection.finish_in_workspace(&mut workspace.documents, id, commit)
            }
            Self::Spatial(spatial) => {
                spatial
                    .selection
                    .finish_in_workspace(&mut workspace.documents, id, commit)
            }
            _ => return false,
        };
        if let Err(error) = result {
            workspace.warn(error.to_string());
        }
        true
    }
}

struct ActiveDragInput {
    device: InputDeviceId,
    pointer: PointerId,
    button: PointerButton,
}
struct ActiveDrag {
    device: InputDeviceId,
    pointer: PointerId,
    button: PointerButton,
    action: DragAction,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct PickCache2dKey {
    preview_revision: Option<PreviewStamp>,
    scene_revision: u64,
    filter_revision: u64,
}

/// Manages the Nara preview scene, 2D/3D editor cameras, picking, gizmo drags,
/// zero-copy `ExternalTextureDesc::with_owner` publication, and Device-Loss recovery.
pub struct EditorViewport {
    scene: PreviewScene,
    gpu: Option<HostedViewportGpu>,
    pub camera_2d: ViewportCamera2D,
    pub camera_3d: ViewportCamera3D,
    pub shading_3d: CameraShading3d,
    pub mode: ViewportMode,
    manual_mode: bool,
    manual_space: Option<nara_editor_core::viewport3d::GizmoSpace>,
    pending_frame: bool,
    initial_models: Vec<nara_asset::AssetProductRef>,
    initial_camera: Option<ViewportCamera3D>,
    layout: Option<ViewportLayout>,
    pending_snapshot: Option<Rc<ViewportSnapshot>>,
    presented_snapshot: Option<Rc<ViewportSnapshot>>,
    visible_spatial_count: usize,
    pub tool: ToolMode,
    pub(crate) brush: TileBrushState,
    pub(crate) brush_pointer: Option<PanelPoint>,
    quick_erase: bool,
    pub(crate) capture_tile_hover: bool,
    pub snap_enabled: bool,
    snap_grid_2d: f32,
    snap_grid_3d: f32,
    pub snap_angle_deg: f32,
    pub show_grid: bool,
    pub show_colliders: bool,
    pub framing_guide_2d: CameraFramingGuide2d,
    pub debug_overlays_3d: DebugOverlays3d,
    pub dirty: bool,
    requested_frames: u32,
    drop_preview: Option<nara_editor_core::viewport3d::PlacementPreview3D>,
    last_revision: Option<PreviewStamp>,
    last_extent: Option<Extent2d>,
    last_selection: Vec<EntityUuid>,
    filter_revision: u64,
    pub pick_policy_2d: Pick2dPolicy,
    pick_entries: Vec<PickEntry2D>,
    pick_entries_key: Option<PickCache2dKey>,
    drag: Option<ActiveDrag>,
    stats: ViewportStats,
    pub last_error: Option<String>,
}

impl EditorViewport {
    pub fn new() -> Result<Self, PreviewError> {
        let size = PanelSize::new(800.0, 520.0).ok_or(PreviewError::InvalidExtent)?;
        let camera_2d = ViewportCamera2D::new(size, WorldPoint(Vec2::ZERO), 1.0)
            .ok_or(PreviewError::InvalidCamera)?;
        let camera_3d = ViewportCamera3D::new(
            size,
            Vec3::new(6.0, 5.0, 8.0),
            Vec3::ZERO,
            ViewportProjection3D::default(),
        )
        .ok_or(PreviewError::InvalidCamera)?;
        Ok(Self {
            scene: PreviewScene::new()?,
            gpu: None,
            camera_2d,
            camera_3d,
            shading_3d: CameraShading3d::Lit,
            mode: ViewportMode::TwoD,
            manual_mode: false,
            manual_space: None,
            pending_frame: false,
            initial_models: Vec::new(),
            initial_camera: None,
            layout: None,
            pending_snapshot: None,
            presented_snapshot: None,
            visible_spatial_count: 0,
            tool: ToolMode::Move,
            brush: TileBrushState::default(),
            brush_pointer: None,
            quick_erase: false,
            capture_tile_hover: false,
            snap_enabled: false,
            snap_grid_2d: 16.,
            snap_grid_3d: 1.,
            snap_angle_deg: 15.,
            show_grid: true,
            show_colliders: true,
            framing_guide_2d: CameraFramingGuide2d::default(),
            debug_overlays_3d: DebugOverlays3d::default(),
            dirty: true,
            requested_frames: 0,
            drop_preview: None,
            last_revision: None,
            last_extent: None,
            last_selection: Vec::new(),
            filter_revision: 0,
            pick_policy_2d: Pick2dPolicy::default(),
            pick_entries: Vec::new(),
            pick_entries_key: None,
            drag: None,
            stats: ViewportStats::default(),
            last_error: None,
        })
    }

    pub(crate) fn gpu_timestamps_supported(&self) -> bool {
        self.gpu
            .as_ref()
            .is_some_and(|gpu| gpu.renderer.timestamps_supported())
    }

    pub(crate) fn sample_gpu(
        &mut self,
        sample: &mut nara_editor_core::ProfilerFrameSample,
        history: &mut nara_editor_core::ProfilerHistory,
    ) {
        let Some(gpu) = self.gpu.as_mut() else { return };
        let session = gpu.renderer.gpu_context().epoch().get();
        sample.evidence.key.session_epoch = session;
        sample.evidence.vram = self.stats.ledger;
        sample.gpu_timestamps_supported = gpu.renderer.timestamps_supported();
        if let Some((ticket, state)) = self.stats.submission.take() {
            sample.ticket = Some(ticket);
            sample.evidence.gpu_ns = state;
        }
        self.drain_gpu(Some(sample), history);
    }

    pub(crate) fn has_pending_timings(&self) -> bool {
        self.gpu
            .as_ref()
            .is_some_and(|gpu| gpu.renderer.has_pending_timings())
    }

    pub(crate) fn drain_gpu(
        &mut self,
        mut current: Option<&mut nara_editor_core::ProfilerFrameSample>,
        history: &mut nara_editor_core::ProfilerHistory,
    ) {
        use nara_telemetry::*;
        if history.is_paused() || !self.has_pending_timings() {
            return;
        }
        let Some(gpu) = self.gpu.as_mut() else { return };
        if let Err(error) = gpu.renderer.renderer_mut().poll_gpu() {
            self.last_error = Some(error.to_string());
            return;
        }
        while let Some((owner, id)) = gpu.renderer.take_failed_timing() {
            let ticket = SubmissionTicket {
                epoch: id.epoch.get(),
                serial: id.serial,
            };
            let state = gpu.renderer.renderer_mut().timing_status(id);
            if let Some(sample) = current
                .as_deref_mut()
                .filter(|s| s.ticket == Some(ticket) && s.evidence.key.session_epoch == owner)
            {
                sample.evidence.gpu_ns = state;
            } else {
                history.patch_gpu(owner, ticket, state, vec![]);
            }
        }
        while let Some(timing) = gpu.renderer.sample_gpu() {
            let ticket = SubmissionTicket {
                epoch: timing.epoch,
                serial: timing.serial,
            };
            let passes = timing
                .passes
                .into_iter()
                .map(|s| nara_editor_core::GpuPassTimingSample {
                    label: s.label,
                    gpu_ms: s.duration_us as f32 / 1000.,
                })
                .collect();
            let ns = Measurement::Measured(timing.duration_ns);
            if let Some(sample) = current.as_deref_mut().filter(|s| {
                s.ticket == Some(ticket) && s.evidence.key.session_epoch == timing.session_epoch
            }) {
                sample.evidence.gpu_ns = ns;
                sample.gpu_ms = timing.frame_ms;
                sample.gpu_passes = passes;
            } else {
                history.patch_gpu(timing.session_epoch, ticket, ns, passes);
            }
        }
    }
    pub fn preview_scene(&self) -> &PreviewScene {
        &self.scene
    }

    pub fn set_ai_overlay(&mut self, snapshot: &AiOverlaySnapshot) {
        self.scene.set_ai_overlay(snapshot);
        self.dirty = true;
    }

    pub fn clear_ai_overlay(&mut self) {
        self.scene.clear_ai_overlay();
        self.dirty = true;
    }

    pub const fn show_ai_overlay(&self) -> bool {
        self.scene.ai
    }

    pub fn set_show_ai_overlay(&mut self, show: bool) {
        if self.scene.ai != show {
            self.scene.ai = show;
            self.dirty = true;
        }
    }
    pub fn tile_brush(&self) -> &TileBrushState {
        &self.brush
    }
    pub fn tile_brush_mut(&mut self) -> &mut TileBrushState {
        &mut self.brush
    }

    pub fn stats(&self) -> ViewportStats {
        self.stats
    }

    pub fn preview_2d_support(&self) -> &nara_editor_core::viewport::Preview2dSupportReport {
        self.scene.support_2d()
    }

    pub fn preview_3d_parity(&self) -> &nara_editor_core::viewport::Preview3dParityReport {
        self.scene.parity_3d()
    }

    pub const fn view_mode_3d(&self) -> nara_editor_core::viewport::Preview3dViewMode {
        self.scene.view_mode_3d()
    }

    pub const fn is_3d_game_camera(&self) -> bool {
        matches!(self.mode, ViewportMode::ThreeD) && self.view_mode_3d().is_game_camera()
    }

    pub fn set_3d_view_mode(
        &mut self,
        mode: nara_editor_core::viewport::Preview3dViewMode,
    ) -> bool {
        if self.dragging() || self.scene.view_mode_3d() == mode {
            return false;
        }
        match self.scene.set_view_mode_3d(mode) {
            Ok(()) => {
                if mode.is_game_camera() {
                    self.drop_preview = None;
                }
                self.dirty = true;
                true
            }
            Err(error) => {
                self.last_error = Some(error.to_string());
                false
            }
        }
    }

    pub fn toggle_3d_view_mode(&mut self) -> bool {
        if self.mode != ViewportMode::ThreeD || self.dragging() {
            return false;
        }
        self.set_3d_view_mode(self.view_mode_3d().toggled())
    }

    pub const fn quality_3d(&self) -> nara_render_3d::RenderQualityTier {
        self.scene.quality_3d()
    }

    pub fn set_quality_3d(&mut self, tier: nara_render_3d::RenderQualityTier) -> bool {
        if self.dragging() || self.scene.quality_3d() == tier {
            return false;
        }
        match self.scene.set_quality_3d(tier) {
            Ok(()) => {
                self.dirty = true;
                true
            }
            Err(error) => {
                self.last_error = Some(error.to_string());
                false
            }
        }
    }

    pub fn set_framing_guide_2d(&mut self, guide: CameraFramingGuide2d) {
        if self.framing_guide_2d != guide {
            self.framing_guide_2d = guide;
            self.dirty = true;
        }
    }

    pub fn toggle_framing_guide_2d(&mut self) -> bool {
        self.framing_guide_2d.enabled = !self.framing_guide_2d.enabled;
        self.dirty = true;
        self.framing_guide_2d.enabled
    }

    pub fn pick_2d(&self, point: PanelPoint) -> Option<EntityUuid> {
        self.pick_2d_with_policy(point, self.pick_policy_2d)
    }

    pub fn pick_2d_with_policy(
        &self,
        point: PanelPoint,
        policy: Pick2dPolicy,
    ) -> Option<EntityUuid> {
        self.camera_2d
            .pick_with_policy(point, &self.pick_entries, policy)
    }

    pub(crate) fn refresh_pick_entries_2d(&mut self, session: &EditorSession) -> bool {
        let key = PickCache2dKey {
            preview_revision: self.last_revision,
            scene_revision: self.scene.pick_revision(),
            filter_revision: session.selection().filter_revision(),
        };
        if self.pick_entries_key == Some(key) {
            return false;
        }
        self.scene.collect_pick_entries(
            |id| session.selection().is_locked(id),
            &mut self.pick_entries,
        );
        self.pick_entries
            .retain(|entry| !session.selection().hidden().contains(&entry.entity()));
        self.pick_entries_key = Some(key);
        true
    }

    pub fn residency_snapshot(&self) -> Option<nara_render_core::gpu::GpuResidencySnapshot> {
        self.stats.residency
    }

    pub fn presented_selection(&self) -> &[EntityUuid] {
        self.presented_snapshot
            .as_ref()
            .map_or(&[], |s| s.selection.as_slice())
    }

    pub fn request_frames(&mut self, count: u32) {
        self.requested_frames = self.requested_frames.saturating_add(count);
        self.dirty = true;
    }

    pub fn has_requested_frames(&self) -> bool {
        self.requested_frames > 0
    }

    pub fn mark_dirty(&mut self) {
        self.dirty = true;
    }

    /// Releases all device-bound GPU objects while preserving document, camera, and selection.
    pub fn purge_gpu_resources(&mut self) {
        self.stats.residency = None;
        self.pending_snapshot = None;
        self.presented_snapshot = None;
        self.gpu = None;
        self.dirty = true;
    }

    pub fn on_gpu_recovered(&mut self) {
        self.stats.residency = None;
        self.pending_snapshot = None;
        self.presented_snapshot = None;
        self.gpu = None;
        self.stats.gpu_recoveries += 1;
        self.dirty = true;
    }

    pub fn snap_grid_step(&self) -> f32 {
        match self.mode {
            ViewportMode::TwoD => self.snap_grid_2d,
            ViewportMode::ThreeD => self.snap_grid_3d,
        }
    }

    pub fn cycle_grid_step(&mut self) {
        let step = match self.mode {
            ViewportMode::TwoD => &mut self.snap_grid_2d,
            ViewportMode::ThreeD => &mut self.snap_grid_3d,
        };
        *step = match *step {
            0.25 => 0.5,
            0.5 => 1.,
            1. => 2.,
            2. if self.mode == ViewportMode::TwoD => 16.,
            _ => 0.25,
        };
    }

    pub fn cycle_angle_step(&mut self) {
        self.snap_angle_deg = match self.snap_angle_deg {
            15. => 30.,
            30. => 45.,
            _ => 15.,
        };
    }

    pub fn gizmo_snap(&self, shift: bool) -> GizmoSnap {
        use nara_editor_core::viewport3d::{AngleSnap, ScaleSnap};
        if !self.snap_enabled && !shift {
            return GizmoSnap::default();
        }
        GizmoSnap {
            grid: GridSnap::new(self.snap_grid_step()),
            angle: AngleSnap::from_degrees(self.snap_angle_deg),
            scale: ScaleSnap::new(0.1).filter(|_| self.mode == ViewportMode::ThreeD),
        }
    }

    pub fn detect_scene_mode(&mut self, document: &SceneDocument) {
        if self
            .last_revision
            .is_some_and(|old| old.document.id != document.id)
        {
            self.clear_ai_overlay();
        }
        if self.manual_mode
            && self
                .last_revision
                .is_some_and(|last| last.document.id == document.id)
        {
            return;
        }
        let previous = self.mode;
        self.mode = if document.entities.iter().any(is_3d) {
            ViewportMode::ThreeD
        } else {
            ViewportMode::TwoD
        };
        self.check_brush_mode();
        if previous != self.mode {
            self.pending_frame = self.mode == ViewportMode::ThreeD;
        }
        self.dirty = true;
    }

    #[cfg(test)]
    pub(crate) fn full_rebuilds(&self) -> u64 {
        self.scene.full_rebuilds()
    }

    pub fn has_active_3d_flipbooks(&self) -> bool {
        self.mode == ViewportMode::ThreeD && self.scene.has_active_3d_flipbooks()
    }

    pub fn tick_3d_flipbooks(&mut self, delta_seconds: f32) -> bool {
        let Ok(delta) = std::time::Duration::try_from_secs_f32(delta_seconds) else {
            return false;
        };
        if self.mode != ViewportMode::ThreeD {
            return false;
        }
        match self.scene.tick_3d_flipbooks(delta) {
            Ok(changed) => {
                self.dirty |= changed;
                changed
            }
            Err(error) => {
                self.last_error = Some(error.to_string());
                false
            }
        }
    }

    pub fn sync_flipbook_preview(
        &mut self,
        ws: &Workspace,
        inspector: &crate::inspector::InspectorPanel,
    ) {
        if self.last_revision != Some(ws.preview_revision()) {
            return;
        }
        let preview = (self.mode == ViewportMode::ThreeD)
            .then(|| inspector.flipbook_preview(ws))
            .flatten();
        match self.scene.preview_flipbook(preview) {
            Ok(changed) => self.dirty |= changed,
            Err(error) => self.last_error = Some(error.to_string()),
        }
    }

    pub fn sync_animation(&mut self, ws: &Workspace, inspector: &crate::inspector::InspectorPanel) {
        if self.last_revision != Some(ws.preview_revision()) {
            return;
        }
        match self.scene.preview_animation(
            ws.session().preview_scene(),
            ws.preview_revision(),
            inspector.animation_preview(ws),
        ) {
            Ok(changed) => self.dirty |= changed,
            Err(error) => self.last_error = Some(error.to_string()),
        }
    }

    pub fn sync_workspace(&mut self, ws: &Workspace) {
        let revision = ws.preview_revision();

        let session = ws.session();
        if self.filter_revision != session.selection().filter_revision()
            || self.last_revision != Some(revision)
        {
            match self.scene.sync_hidden(session.selection().hidden()) {
                Ok(true) => {
                    if let Err(error) = self
                        .scene
                        .install_document(session.preview_scene(), Some(ws.preview_assets()))
                    {
                        self.last_error = Some(error.to_string());
                        self.last_revision = None;
                        return;
                    }
                    self.finish_sync(revision, ws.preview_assets());
                }
                Ok(false) => {}
                Err(error) => {
                    self.last_error = Some(error.to_string());
                    return;
                }
            }
            self.filter_revision = session.selection().filter_revision();
            self.dirty = true;
        }
        if let Some(previous) = self.last_revision
            && previous != revision
            && previous.document.id == revision.document.id
            && previous.assets == revision.assets
        {
            let changes = session.changes_since(Some(previous.document.revision));
            if let Err(error) =
                self.scene
                    .install_changes(session.preview_scene(), ws.preview_assets(), &changes)
            {
                self.last_error = Some(error.to_string());
                return;
            }
            self.finish_sync(revision, ws.preview_assets());
        }
        self.sync_scene(
            session.preview_scene(),
            ws.preview_assets(),
            revision,
            session.selection().entities(),
        );
        if self.brushing() {
            self.brush.clamp(self.tile_count(ws));
        }
    }

    fn finish_sync(&mut self, revision: PreviewStamp, assets: &PreviewAssets) {
        let new_document = self
            .last_revision
            .is_none_or(|old| old.document.id != revision.document.id);
        if new_document {
            self.clear_ai_overlay();
            self.manual_mode = false;
        }
        let mode = self.mode;
        if !self.manual_mode {
            self.mode = if self.scene.has_3d() {
                ViewportMode::ThreeD
            } else {
                ViewportMode::TwoD
            };
        }
        self.check_brush_mode();
        self.last_revision = Some(revision);
        self.last_error = None;
        self.dirty = true;
        if new_document || mode != self.mode {
            self.cancel_initial_frame();
            self.pending_frame = self.mode == ViewportMode::ThreeD;
            if self.pending_frame {
                self.initial_models.extend(self.scene.missing_models());
            } else {
                self.frame_selection(&[]);
            }
        } else if !self.initial_models.is_empty()
            && self.initial_models.iter().any(|key| assets.has_model(*key))
        {
            self.pending_frame = self
                .initial_camera
                .is_none_or(|camera| camera == self.camera_3d);
            self.initial_models.clear();
            self.initial_camera = None;
        }
    }

    pub fn sync_scene(
        &mut self,
        document: &SceneDocument,
        assets: &PreviewAssets,
        revision: PreviewStamp,
        selection: &[EntityUuid],
    ) {
        if self.last_revision != Some(revision) {
            match self.scene.install_document(document, Some(assets)) {
                Ok(()) => self.finish_sync(revision, assets),
                Err(error) => {
                    self.last_error = Some(error.to_string());
                }
            }
        }
        if self.last_selection != selection {
            self.last_selection = selection.to_vec();
            self.dirty = true;
        }
    }

    fn cancel_initial_frame(&mut self) {
        self.initial_camera = None;
        self.initial_models.clear();
        self.pending_frame = false;
    }

    pub fn reset_camera(&mut self) {
        self.cancel_initial_frame();
        match self.mode {
            ViewportMode::ThreeD => {
                self.camera_3d = ViewportCamera3D::new(
                    self.camera_3d.panel_size(),
                    Vec3::new(6., 5., 8.),
                    Vec3::ZERO,
                    ViewportProjection3D::default(),
                )
                .expect("valid default camera")
            }
            ViewportMode::TwoD => {
                self.camera_2d =
                    ViewportCamera2D::new(self.camera_2d.panel_size(), WorldPoint(Vec2::ZERO), 1.)
                        .expect("valid default camera")
            }
        }
        self.frame_selection(&[]);
        self.dirty = true;
    }

    pub fn frame_selection(&mut self, selection: &[EntityUuid]) {
        if self.mode == ViewportMode::ThreeD {
            self.cancel_initial_frame();
            self.frame_3d(selection);
            return;
        }
        let bounds = self.scene.scene_bounds(selection).or_else(|| {
            if selection.is_empty() {
                return None;
            }
            let mut positions = selection
                .iter()
                .filter_map(|&id| self.scene.world_affine(id).map(|affine| affine.translation))
                .filter(|position| position.is_finite());
            let first = positions.next()?;
            Some(positions.fold([first, first], |[min, max], p| [min.min(p), max.max(p)]))
        });
        if let Some([min, max]) = bounds {
            let center = (min + max) * 0.5;
            let span = (max - min).max(Vec2::splat(64.0));
            let panel = self.camera_2d.panel_size().as_vec2();
            let zoom = (panel.x / (span.x * 1.25))
                .min(panel.y / (span.y * 1.25))
                .clamp(0.1, 8.0);
            if let Some(camera) =
                ViewportCamera2D::new(self.camera_2d.panel_size(), WorldPoint(center), zoom)
            {
                self.camera_2d = camera;
                self.dirty = true;
            }
        }
    }

    pub fn render_if_needed(
        &mut self,
        instance: &wgpu::Instance,
        shared: &mut SharedGpuContext,
        tree: &mut UiTree,
        viewport_node: NodeId,
        scale: f32,
        session: &EditorSession,
    ) -> bool {
        let Some(layout) = read_layout(tree, viewport_node, scale) else {
            return false;
        };
        self.apply_layout(layout);
        self.update_drop_preview(tree, viewport_node, layout);
        if self.capture_tile_hover
            && self.brushing()
            && let Some((entity, map)) = selected_tilemap(session)
            && let Some(affine) = self.scene.world_affine(entity)
            && let Some(grid) = TileGrid::new(&map, affine)
            && let Some(quad) = grid.quad((map.width / 3, map.height / 3))
        {
            self.brush_pointer = self
                .camera_2d
                .world_to_panel(WorldPoint((quad[0] + quad[2]) * 0.5));
        }
        let Ok(extent) = physical_extent(&self.camera_2d, scale) else {
            return false;
        };
        if self.last_extent != Some(extent) {
            self.last_extent = Some(extent);
            self.dirty = true;
        }

        let need_render = self.dirty || self.requested_frames > 0 || self.gpu.is_none();
        if !need_render {
            return false;
        }

        if self.gpu.is_none() {
            match HostedViewportGpu::new(instance.clone(), shared) {
                Ok(gpu) => self.gpu = Some(gpu),
                Err(error) => {
                    eprintln!("Nara viewport GPU init error: {error:#}");
                    self.last_error = Some(error.to_string());
                    return false;
                }
            }
        }

        let spatial = self.mode == ViewportMode::ThreeD;
        let game_camera = spatial && self.view_mode_3d().is_game_camera();
        let input = if spatial {
            self.scene.render_input_3d(
                self.camera_3d,
                extent,
                self.shading_3d,
                session.selection().entities(),
            )
        } else {
            self.scene.render_input(self.camera_2d, extent)
        };
        let input = match input {
            Ok(input) => input,
            Err(error) => {
                eprintln!("Nara viewport render_input error: {error:#}");
                self.last_error = Some(error.to_string());
                return false;
            }
        };
        let Some(snapshot) = self.snapshot(session, layout) else {
            return false;
        };
        let spatial_frame = if game_camera {
            self.visible_spatial_count = self.scene.visible_3d_count();
            None
        } else {
            spatial.then(|| self.overlay_3d(&snapshot))
        };
        let overlay = if spatial {
            OverlayFrame::default()
        } else {
            self.refresh_pick_entries_2d(session);
            self.build_overlay(session)
        };
        let extraction = self.scene.extraction();

        let Some(gpu) = self.gpu.as_mut() else {
            return false;
        };
        gpu.renderer.update_spatial_overlay(spatial_frame);
        gpu.renderer.update_overlay(overlay);
        match gpu.renderer.render(self.scene.world(), &input) {
            Ok(rendered) => {
                let imported = match gpu.publish(&mut shared.renderer, &rendered.output) {
                    Ok(imported) => imported,
                    Err(error) => {
                        eprintln!("Nara viewport publication error: {error:#}");
                        self.last_error = Some(format!("{error:#}"));
                        return false;
                    }
                };
                self.stats.rendered_frames += 1;
                self.stats.last_work = rendered.report.work;
                self.stats.draw_calls = rendered.report.draw_calls(input.packet().target());
                self.stats.created_texture_calls += rendered.report.work.created_texture_calls;
                self.stats.created_buffer_calls += rendered.report.work.created_buffer_calls;
                self.stats.texture_cache = rendered.texture_cache;
                self.stats.extraction = extraction;
                let id = rendered.report.ticket.ticket();
                let renderer = gpu.renderer.renderer_mut();
                self.stats.submission = Some((
                    nara_telemetry::SubmissionTicket {
                        epoch: id.epoch.get(),
                        serial: id.serial,
                    },
                    renderer.timing_status(id),
                ));
                self.stats.ledger = renderer
                    .vram_ledger_with_residency(rendered.residency, rendered.sample_age_frames);
                self.stats.residency = rendered.residency;
                gpu.renderer
                    .retain_report(input.packet().frame_index(), rendered.report);
                if imported {
                    self.stats.image_imports += 1;
                } else {
                    self.stats.image_updates += 1;
                    self.stats.retained_presentations += 1;
                }
                self.pending_snapshot = Some(Rc::new(snapshot));
                self.dirty = false;
                self.last_error = None;
                if self.requested_frames > 0 {
                    self.requested_frames -= 1;
                }
                let _ = tree.set_texture_resource(
                    viewport_node,
                    fret_core::TextureResource {
                        resolution: Some(TextureResolution::Ready(SCENE_TEXTURE_ID)),
                        ..Default::default()
                    },
                );
                if let Ok(mut node) = tree.node_mut(viewport_node) {
                    let _ = node.set_viewport_content_size(Some([
                        extent.width as f32,
                        extent.height as f32,
                    ]));
                }
                true
            }
            Err(ViewportError::TargetsBusy) => {
                self.targets_busy();
                true
            }
            Err(error) => {
                eprintln!("Nara viewport render error: {error:#}");
                self.last_error = Some(error.to_string());
                false
            }
        }
    }

    pub fn save_viewport_png(&self, path: &Path) -> anyhow::Result<()> {
        let gpu = self
            .gpu
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("Viewport GPU is not initialized"))?;
        gpu.save_last_viewport_png(path)
    }

    pub fn gpu_context(&self) -> Option<&nara_render_core::gpu::GpuContext> {
        self.gpu.as_ref().map(|gpu| gpu.renderer.gpu_context())
    }

    pub fn camera_summary(&self) -> String {
        let mode = self.mode.label();
        match self.mode {
            ViewportMode::TwoD => {
                let c = self.camera_2d.center();
                format!(
                    "{mode} ({:.1}, {:.1}) {:.0}% · {} sprites",
                    c.0.x,
                    c.0.y,
                    self.camera_2d.zoom() * 100.0,
                    self.stats.extraction.extracted_sprites
                )
            }
            ViewportMode::ThreeD => {
                if self.view_mode_3d().is_game_camera() {
                    let parity = self.preview_3d_parity();
                    format!(
                        "{mode} · {} ({}) · {}",
                        self.view_mode_3d().label(),
                        parity.quality_tier.as_str(),
                        parity.camera.summary()
                    )
                } else {
                    let p = self.camera_3d.position();
                    format!(
                        "{mode} · {} · ({:.1}, {:.1}, {:.1}) · {} visible",
                        self.shading_label(),
                        p.x,
                        p.y,
                        p.z,
                        self.visible_spatial_count
                    )
                }
            }
        }
    }

    fn build_overlay(&self, session: &EditorSession) -> OverlayFrame {
        let tool = if self.brushing() {
            OverlayTool2d::TileBrush {
                hover: self.tile_brush_overlay(session),
            }
        } else {
            OverlayTool2d::Gizmo(self.tool)
        };
        self.scene.overlay_2d(
            self.camera_2d,
            session.selection().entities(),
            OverlaySettings2d {
                show_grid: self.show_grid,
                show_colliders: self.show_colliders,
                framing_guide: self.framing_guide_2d,
                tool,
            },
        )
    }

    fn active_gizmo(&self, session: &EditorSession) -> Option<Gizmo2D> {
        self.scene.active_gizmo_2d(session.selection().entities())
    }

    fn targets_busy(&mut self) {
        self.stats.targets_busy += 1;
        self.requested_frames = self.requested_frames.max(1);
        self.dirty = true;
    }

    pub fn apply_layout(&mut self, layout: ViewportLayout) {
        if self.layout != Some(layout) {
            self.camera_2d.resize(layout.size);
            let untouched = self.initial_camera == Some(self.camera_3d);
            let _ = self.camera_3d.resize(layout.size);
            if untouched {
                self.initial_camera = Some(self.camera_3d);
            }
            self.layout = Some(layout);
            self.dirty = true;
        }
        if self.pending_frame && self.mode == ViewportMode::ThreeD {
            self.pending_frame = false;
            self.frame_3d(&[]);
            if !self.initial_models.is_empty() {
                self.initial_camera = Some(self.camera_3d);
            }
        }
    }

    pub fn cancel_if_resized(
        &mut self,
        tree: &mut UiTree,
        node: NodeId,
        scale: f32,
        ws: &mut Workspace,
    ) -> bool {
        let captured = match self.drag.as_ref().map(|d| &d.action) {
            Some(DragAction::Tiles { layout, .. }) => *layout,
            Some(DragAction::Spatial(drag)) => drag.layout,
            Some(DragAction::Marquee { frame, .. }) => frame.layout,
            _ => return false,
        };
        if read_layout(tree, node, scale) == Some(captured) {
            return false;
        }
        let active = self.drag.take().expect("captured drag");
        let _ = tree.release_pointer_capture_for_device(active.device, active.pointer, node);
        active.action.finish(ws, false);
        self.dirty = true;
        true
    }

    pub fn dragging(&self) -> bool {
        self.drag.is_some()
    }

    pub fn flying(&self) -> bool {
        matches!(self.drag.as_ref().map(|d| &d.action), Some(DragAction::Fly { keys, .. }) if keys.contains(&true))
    }

    pub fn tick_fly(&mut self, seconds: f32) {
        if let Some(DragAction::Fly {
            keys: [w, a, s, d], ..
        }) = self.drag.as_ref().map(|d| &d.action)
        {
            let velocity = Vec3::new(
                f32::from(*d) - f32::from(*a),
                0.,
                f32::from(*s) - f32::from(*w),
            );
            if velocity != Vec3::ZERO
                && self
                    .camera_3d
                    .fly_move(velocity.normalize() * 6., seconds.min(0.1))
                    .is_some()
            {
                self.dirty = true;
            }
        }
    }

    fn begin_transform(&mut self, workspace: &mut Workspace, point: PanelPoint) -> Start {
        if self
            .presented_snapshot
            .as_ref()
            .is_some_and(|frame| frame.mode != self.mode)
        {
            self.request_frames(1);
            return Start::Rejected;
        }
        if self.mode == ViewportMode::ThreeD {
            return self.spatial_start(workspace, point);
        }
        if self.presented_snapshot.as_ref().is_none_or(|frame| {
            frame.stamp != workspace.preview_revision()
                || Some(frame.stamp) != self.last_revision
                || frame.selection != workspace.session().selection().entities()
                || frame.tool != self.tool
        }) {
            self.request_frames(1);
            return Start::Rejected;
        }
        let Some(gizmo) = self.active_gizmo(workspace.session()) else {
            return Start::Miss;
        };
        let Some(drag) = gizmo.begin_drag(&self.camera_2d, self.tool, point) else {
            return Start::Miss;
        };
        let id = workspace.active_tab().id;
        match GizmoSelection2D::begin_in_workspace(&mut workspace.documents, id, gizmo, |p| {
            self.scene.world_3d(p)
        }) {
            Ok(Some(selection)) => Start::Started(DragAction::Gizmo { drag, selection }),
            Ok(None) => Start::Miss,
            Err(error) => {
                workspace.warn(error.to_string());
                Start::Rejected
            }
        }
    }

    /// Handles pointer and keyboard interactions targeting the scene viewport node.
    /// Returns `(changed, optional_selection)`.
    pub fn handle_input(
        &mut self,
        tree: &mut UiTree,
        viewport_node: NodeId,
        event: &InputEvent,
        response: &mut InputResponse,
        workspace: &mut Workspace,
    ) -> (bool, Option<Vec<EntityUuid>>) {
        let device = response.pointer_device;
        let scale = self.layout.map_or(1., |l| l.scale);
        if self.cancel_if_resized(tree, viewport_node, scale, workspace) {
            response.consumed = true;
            return (true, None);
        }
        if let Some(DragAction::Fly { keys, .. }) = self.drag.as_mut().map(|d| &mut d.action)
            && let InputEvent::KeyDown { stroke, .. } | InputEvent::KeyUp { stroke } = event
            && let KeyCode::Character(c) = &stroke.key
            && let Some(index) = ["w", "a", "s", "d"]
                .iter()
                .position(|key| c.eq_ignore_ascii_case(key))
        {
            let down = matches!(event, InputEvent::KeyDown { .. });
            if down
                && (response.consumed
                    || response.suppressed
                    || response.accepts_text
                    || response.ime_owned
                    || stroke.modifiers.ctrl
                    || stroke.modifiers.meta
                    || stroke.modifiers.alt)
            {
                return (false, None);
            }
            keys[index] = down;
            response.consumed = true;
            return (true, None);
        }
        if let Some(active) = &self.drag {
            match event {
                InputEvent::PointerDown { .. } => return (false, None),
                InputEvent::PointerMove { id, .. }
                | InputEvent::PointerUp { id, .. }
                | InputEvent::PointerCancel { id }
                    if device != active.device || *id != active.pointer =>
                {
                    return (false, None);
                }
                InputEvent::PointerUp { button, .. } if *button != active.button => {
                    return (false, None);
                }
                _ => {}
            }
        }
        let hit = response
            .viewport_hit
            .and_then(|(node, local)| (node == viewport_node).then_some(local));
        let mut changed = false;
        let mut new_selection = None;
        if self.brushing() {
            let pointer = match event {
                InputEvent::PointerMove { .. }
                | InputEvent::PointerDown { .. }
                | InputEvent::PointerUp { .. } => hit.map(|p| PanelPoint(Vec2::from_array(p))),
                InputEvent::PointerCancel { .. } | InputEvent::WindowFocus(false) => None,
                _ => self.brush_pointer,
            };
            let alt = tree.input_modifiers().alt;
            if self.brush_pointer != pointer || self.quick_erase != alt {
                self.brush_pointer = pointer;
                self.quick_erase = alt;
                changed = true;
                self.dirty = true;
            }
        }

        if self.is_3d_game_camera() {
            return (false, None);
        }

        match event {
            InputEvent::Wheel { .. } | InputEvent::TrackpadScroll { .. } => {
                if self.drag.as_ref().is_some_and(|d| {
                    matches!(
                        d.action,
                        DragAction::Tiles { .. }
                            | DragAction::Spatial(_)
                            | DragAction::Marquee { .. }
                    )
                }) {
                    response.consumed = true;
                    return (false, None);
                }
                if let Some([lx, ly]) = hit
                    && let Some([_, dy]) = event.scroll_delta()
                    && dy != 0.0
                {
                    let factor = (-dy * 0.002).exp().clamp(0.5, 2.0);
                    match self.mode {
                        ViewportMode::TwoD => {
                            let _ = self
                                .camera_2d
                                .zoom_at(PanelPoint(Vec2::new(lx, ly)), factor);
                        }
                        ViewportMode::ThreeD => {
                            self.cancel_initial_frame();
                            let _ = self.camera_3d.zoom(factor);
                        }
                    }
                    self.dirty = true;
                    response.consumed = true;
                    changed = true;
                }
            }
            InputEvent::PointerDown { id, button, .. }
                if self.brushing()
                    && !response.suppressed
                    && hit.is_some()
                    && matches!(button, PointerButton::Primary | PointerButton::Secondary)
                    && selected_tilemap(workspace.session()).is_some() =>
            {
                response.consumed = true;
                if let Some(layout) = read_layout(tree, viewport_node, scale) {
                    self.start_brush(
                        workspace,
                        layout,
                        tree.input_modifiers().shift,
                        ActiveDragInput {
                            device,
                            pointer: *id,
                            button: *button,
                        },
                        tree,
                        viewport_node,
                    );
                }
                self.dirty = true;
                changed = true;
            }
            InputEvent::PointerDown { id, button, point }
                if hit.is_some()
                    && !response.suppressed
                    && (matches!(button, PointerButton::Middle | PointerButton::Secondary)
                        || (*button == PointerButton::Primary
                            && self.mode == ViewportMode::ThreeD
                            && tree.input_modifiers().alt)) =>
            {
                if tree.capture_pointer(
                    CaptureRequest::pointer(PointerCapture {
                        id: *id,
                        button: *button,
                        target: viewport_node,
                        pointer_lock: false,
                        cancel_on_escape: true,
                    })
                    .with_device(device),
                ) {
                    if self.mode == ViewportMode::ThreeD {
                        self.cancel_initial_frame();
                    }
                    let last = Vec2::from_array(*point);
                    let action = if *button == PointerButton::Secondary
                        && self.mode == ViewportMode::ThreeD
                    {
                        DragAction::Fly {
                            last,
                            keys: [false; 4],
                        }
                    } else if *button == PointerButton::Primary {
                        DragAction::Orbit3D { last }
                    } else {
                        DragAction::Pan { last }
                    };
                    self.drag = Some(ActiveDrag {
                        device,
                        pointer: *id,
                        button: *button,
                        action,
                    });
                    response.consumed = true;
                }
            }
            InputEvent::PointerDown {
                id,
                button: PointerButton::Primary,
                point,
            } if !response.suppressed => {
                if hit.is_some() {
                    if self.mode == ViewportMode::ThreeD
                        && let Some(frame) = self
                            .presented_snapshot
                            .as_ref()
                            .filter(|s| Some(s.layout) == read_layout(tree, viewport_node, scale))
                        && let Some(axis) = frame.orientation_axis_at(*point)
                    {
                        let changed = self.snap_orientation_axis(axis);
                        response.consumed = true;
                        return (changed, None);
                    }
                    let Some(frame) = self
                        .presented_snapshot
                        .as_ref()
                        .filter(|s| Some(s.layout) == read_layout(tree, viewport_node, scale))
                    else {
                        self.request_frames(1);
                        response.consumed = true;
                        return (true, None);
                    };
                    let panel_pt = frame.layout.local(*point);
                    let modifiers = tree.input_modifiers();
                    let action = match self.begin_transform(workspace, panel_pt) {
                        Start::Rejected => {
                            response.consumed = true;
                            return (true, None);
                        }
                        Start::Started(action) => Some(action),
                        Start::Miss
                            if self.mode == ViewportMode::ThreeD
                                && self.tool == ToolMode::Select =>
                        {
                            self.presented_snapshot
                                .clone()
                                .map(|frame| DragAction::Marquee {
                                    frame,
                                    start: panel_pt,
                                })
                        }
                        Start::Miss => None,
                    };
                    if let Some(action) = action {
                        if tree.capture_pointer(
                            CaptureRequest::pointer(PointerCapture {
                                id: *id,
                                button: PointerButton::Primary,
                                target: viewport_node,
                                pointer_lock: false,
                                cancel_on_escape: true,
                            })
                            .with_device(response.pointer_device),
                        ) {
                            self.drag = Some(ActiveDrag {
                                device,
                                pointer: *id,
                                button: PointerButton::Primary,
                                action,
                            });
                        } else {
                            action.finish(workspace, false);
                        }
                        response.consumed = true;
                    } else {
                        let picked = match self.mode {
                            ViewportMode::TwoD => self.pick_2d(panel_pt),
                            ViewportMode::ThreeD => self.pick_3d(panel_pt),
                        };
                        let next = if modifiers.shift {
                            let mut list = workspace.session().selection().entities().to_vec();
                            if let Some(entity) = picked {
                                if let Some(pos) = list.iter().position(|e| *e == entity) {
                                    list.remove(pos);
                                } else {
                                    list.push(entity);
                                }
                            }
                            list
                        } else {
                            picked.into_iter().collect()
                        };
                        new_selection = Some(next);
                        response.consumed = true;
                        changed = true;
                    }
                }
            }
            InputEvent::PointerMove { point, .. } => {
                let current = Vec2::new(point[0], point[1]);
                let modifiers = tree.input_modifiers();
                let snap = self.gizmo_snap(modifiers.shift);
                match self.drag.as_mut().map(|drag| &mut drag.action) {
                    Some(action @ DragAction::Tiles { .. }) => {
                        action.sample_tiles(workspace, *point);
                        self.dirty = true;
                        changed = true;
                        response.consumed = true;
                    }
                    Some(DragAction::Pan { last }) => {
                        let delta = current - *last;
                        *last = current;
                        match self.mode {
                            ViewportMode::TwoD => {
                                let _ = self.camera_2d.pan(delta);
                            }
                            ViewportMode::ThreeD => {
                                let _ = self.camera_3d.pan(delta);
                            }
                        }
                        self.dirty = true;
                        response.consumed = true;
                        changed = true;
                    }
                    Some(DragAction::Fly { last, .. }) => {
                        let _ = self.camera_3d.fly_look(current - *last);
                        *last = current;
                        self.dirty = true;
                        changed = true;
                        response.consumed = true;
                    }
                    Some(DragAction::Marquee { .. }) => {
                        response.consumed = true;
                    }
                    Some(DragAction::Orbit3D { last }) => {
                        let delta = current - *last;
                        *last = current;
                        let _ = self.camera_3d.orbit(delta);
                        self.dirty = true;
                        response.consumed = true;
                        changed = true;
                    }
                    Some(action @ (DragAction::Spatial(_) | DragAction::Gizmo { .. })) => {
                        changed = action.sample_gizmo(workspace, tree, viewport_node, *point, snap);
                        self.dirty |= changed;
                        response.consumed = true;
                    }
                    None => {}
                }
            }
            InputEvent::PointerUp { .. }
            | InputEvent::PointerCancel { .. }
            | InputEvent::WindowFocus(false)
            | InputEvent::KeyDown { .. }
                if self.drag.is_some()
                    && !matches!(event, InputEvent::KeyDown{stroke,..} if stroke.key != KeyCode::Escape) =>
            {
                let mut active = self.drag.take().expect("active pointer");
                if let InputEvent::PointerUp { point, .. } = event {
                    let shift = tree.input_modifiers().shift;
                    match &mut active.action {
                        action @ DragAction::Tiles { .. } => action.sample_tiles(workspace, *point),
                        action @ (DragAction::Spatial(_) | DragAction::Gizmo { .. }) => {
                            action.sample_gizmo(
                                workspace,
                                tree,
                                viewport_node,
                                *point,
                                self.gizmo_snap(shift),
                            );
                        }
                        DragAction::Marquee { frame, start }
                            if frame.stamp == workspace.preview_revision() =>
                        {
                            new_selection =
                                Some(frame.select(*start, frame.layout.local(*point), shift));
                            changed = true;
                        }
                        _ => {}
                    }
                }
                let _ = tree.release_pointer_capture_for_device(
                    active.device,
                    active.pointer,
                    viewport_node,
                );
                if active
                    .action
                    .finish(workspace, matches!(event, InputEvent::PointerUp { .. }))
                {
                    self.dirty = true;
                    changed = true;
                }
                response.consumed = true;
            }
            _ => {}
        }

        if let Ok(mut node) = tree.node_mut(viewport_node) {
            let cursor = match self.drag.as_ref().map(|drag| &drag.action) {
                Some(
                    DragAction::Pan { .. } | DragAction::Fly { .. } | DragAction::Orbit3D { .. },
                ) => CursorIcon::Grabbing,
                Some(DragAction::Gizmo { .. } | DragAction::Spatial(_)) => CursorIcon::Move,
                Some(DragAction::Tiles { .. } | DragAction::Marquee { .. }) => {
                    CursorIcon::Crosshair
                }
                None if hit.is_some() => CursorIcon::Crosshair,
                None => CursorIcon::Default,
            };
            let _ = node.set_cursor(Some(cursor));
        }

        (changed, new_selection)
    }
}

#[cfg(test)]
mod tests;
