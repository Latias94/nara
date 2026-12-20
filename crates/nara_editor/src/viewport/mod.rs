pub mod assets;
mod brush;
pub mod gpu;
pub mod scene;
mod spatial;
use nara_editor_core::viewport::{
    TileBrushMode, TileBrushState, TileGrid, TileStroke, selected_tilemap,
};
use nara_editor_core::viewport3d::GizmoSelection3d;
pub use spatial::{DebugOverlays3d, clearance_overlay_from_report};
use spatial::{Layout, Snapshot, SpatialDrag, orientation_axis_at};
use std::rc::Rc;

use std::{io, path::Path};

use crate::workspace::{PreviewStamp, Workspace};
use fret_core::input::{CaptureRequest, CursorIcon, InputDeviceId, PointerCapture, PointerId};
use fret_core::{
    InputEvent, InputResponse, KeyCode, NodeId, PointerButton, TextureResolution, UiTree,
};
use fret_host::SharedGpuContext;
use nara_app::{AddPluginsError, AppRunError, PluginError, RuntimeDriveError, RuntimeScopeError};
use nara_asset::{AssetError, AssetSourceKind, AssetStateError, image::ImageImportError};
use nara_core::{AssetId, Color, EntityUuid, Vec2, Vec3};
use nara_editor_core::{
    EditorSession,
    viewport::{
        CameraFramingGuide2d, Gizmo2D, GizmoDrag2D, GizmoGeometry2D, GizmoSelection2D, GizmoSnap,
        GridSnap, PanelPoint, PanelSize, Pick2dPolicy, PickEntry2D, ToolMode, ViewportCamera2D,
        WorldPoint,
    },
    viewport3d::{ViewportCamera3D, ViewportProjection3D},
};
use nara_editor_gizmo::{OverlayFrame, OverlayGrid, OverlayPrimitive, OverlayStroke};
use nara_render_2d::{material::SpriteMaterialAssetError, sprite_render::SpriteRenderStats};
use nara_render_3d::CameraShading3d;
use nara_render_core::{
    Extent2d, RenderFramePacketError,
    gpu::{TextureCacheStats, WgpuNativeWorkStats, WgpuRenderError},
};
use nara_scene::authoring::{SceneComponentError, SceneDocument, SceneDocumentError};

pub use self::assets::PreviewAssets;
pub use self::gpu::{SCENE_TEXTURE_ID, ViewportGpu, create_shared_gpu};
use self::scene::PreviewScene;

#[derive(Debug, thiserror::Error)]
pub enum ViewportError {
    #[error("invalid preview asset root: {0}")]
    AssetRoot(String),
    #[error("Could not preview model {model:?}: {source:#}")]
    Model {
        model: nara_asset::AssetProductRef,
        #[source]
        source: anyhow::Error,
    },
    #[error(transparent)]
    Geometry(#[from] nara_render_data::geometry::MeshBuilderError),
    #[error("Unsupported image preview for {0}. Supported formats: PNG, KTX2.")]
    UnsupportedImage(String),
    #[error(transparent)]
    Document(#[from] SceneDocumentError),
    #[error("entity {entity} has an invalid {component} component: {source}")]
    Component {
        entity: EntityUuid,
        component: &'static str,
        #[source]
        source: SceneComponentError,
    },
    #[error("preview image {id} is not registered in the project asset database")]
    MissingImageAsset { id: AssetId },
    #[error("preview image {id} at '{path}' is registered as {kind}, expected an image")]
    InvalidImageAssetKind {
        id: AssetId,
        path: String,
        kind: AssetSourceKind,
    },
    #[error("preview source '{path}' exceeds its {limit}-byte size limit")]
    SourceTooLarge { path: String, limit: u64 },
    #[error("could not read preview image '{path}': {source}")]
    ReadImage {
        path: String,
        #[source]
        source: io::Error,
    },
    #[error(transparent)]
    DecodeImage(Box<ViewportImageDecodeError>),
    #[error(transparent)]
    DecodeKtx2(Box<ViewportKtx2DecodeError>),
    #[error("preview {importer} asset {id} is missing or has the wrong importer")]
    MaterialSource { id: AssetId, importer: &'static str },
    #[error("could not read preview source '{path}': {source}")]
    ReadMaterial {
        path: String,
        #[source]
        source: io::Error,
    },
    #[error(transparent)]
    Material(Box<ViewportMaterialError>),
    #[error("preview asset {0} has not been prepared")]
    UnpreparedAsset(AssetId),
    #[error(transparent)]
    Asset(#[from] AssetError),
    #[error(transparent)]
    AssetState(#[from] AssetStateError),
    #[error(transparent)]
    AddPlugins(#[from] AddPluginsError),
    #[error(transparent)]
    Plugin(#[from] PluginError),
    #[error(transparent)]
    Start(#[from] AppRunError),
    #[error(transparent)]
    Scope(#[from] RuntimeScopeError),
    #[error("preview extraction failed: {:?}", .0.fault())]
    Drive(#[from] RuntimeDriveError),
    #[error("the logical panel and display scale do not yield a valid physical extent")]
    InvalidExtent,
    #[error("the viewport camera cannot be projected into the physical target")]
    InvalidCamera,
    #[error("Could not preview tilemap: {0}")]
    Tilemap(String),
    #[error("the preview scene did not extract its camera")]
    MissingCamera,
    #[error(transparent)]
    Packet(#[from] RenderFramePacketError),
    #[error(transparent)]
    Render(#[from] WgpuRenderError),
    #[error("all viewport targets are still in use")]
    TargetsBusy,
    #[error("the renderer did not export a usable sRGB viewport texture")]
    InvalidOutput,
    #[error("Fret could not register or update the external viewport texture: {0}")]
    FretTexture(String),
}

#[derive(Debug, thiserror::Error)]
#[error("could not decode preview PNG '{path}': {source}")]
pub struct ViewportImageDecodeError {
    pub path: String,
    #[source]
    pub source: ImageImportError,
}

#[derive(Debug, thiserror::Error)]
#[error("could not decode preview KTX2 '{path}': {source}")]
pub struct ViewportKtx2DecodeError {
    pub path: String,
    #[source]
    pub source: assets::Ktx2DecodeError,
}

#[derive(Debug, thiserror::Error)]
#[error("could not prepare preview material or shader '{path}': {source}")]
pub struct ViewportMaterialError {
    pub path: String,
    #[source]
    pub source: SpriteMaterialAssetError,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ViewportMode {
    TwoD,
    ThreeD,
}

impl ViewportMode {
    pub fn label(self) -> &'static str {
        match self {
            Self::TwoD => "2D",
            Self::ThreeD => "3D",
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ViewportStats {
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
        layout: Layout,
        camera: ViewportCamera2D,
    },
    Marquee {
        frame: Rc<Snapshot>,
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
    gpu: Option<ViewportGpu>,
    pub camera_2d: ViewportCamera2D,
    pub camera_3d: ViewportCamera3D,
    pub shading_3d: CameraShading3d,
    pub mode: ViewportMode,
    manual_mode: bool,
    manual_space: Option<nara_editor_core::viewport3d::GizmoSpace>,
    pending_frame: bool,
    initial_models: Vec<nara_asset::AssetProductRef>,
    initial_camera: Option<ViewportCamera3D>,
    layout: Option<Layout>,
    pending_snapshot: Option<Rc<Snapshot>>,
    presented_snapshot: Option<Rc<Snapshot>>,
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
    pub fn new() -> Result<Self, ViewportError> {
        let size = PanelSize::new(800.0, 520.0).ok_or(ViewportError::InvalidExtent)?;
        let camera_2d = ViewportCamera2D::new(size, WorldPoint(Vec2::ZERO), 1.0)
            .ok_or(ViewportError::InvalidCamera)?;
        let camera_3d = ViewportCamera3D::new(
            size,
            Vec3::new(6.0, 5.0, 8.0),
            Vec3::ZERO,
            ViewportProjection3D::default(),
        )
        .ok_or(ViewportError::InvalidCamera)?;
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
            .is_some_and(ViewportGpu::timestamps_supported)
    }

    pub(crate) fn sample_gpu(&mut self, sample: &mut nara_editor_core::ProfilerFrameSample) {
        if let Some(gpu) = &mut self.gpu {
            gpu.sample_gpu(sample);
        }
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
        if self.manual_mode
            && self
                .last_revision
                .is_some_and(|last| last.document.id == document.id)
        {
            return;
        }
        let previous = self.mode;
        self.mode = if document.entities.iter().any(scene::is_3d) {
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
        self.scene.full_rebuilds
    }

    pub(crate) fn sync_animation(
        &mut self,
        ws: &Workspace,
        inspector: &crate::inspector::InspectorPanel,
    ) {
        if self.last_revision != Some(ws.preview_revision()) {
            return;
        }
        match self.scene.preview_animation(
            ws.session(),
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
            && self
                .initial_models
                .iter()
                .any(|key| assets.models.contains_key(key))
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
        let Some(layout) = Layout::read(tree, viewport_node, scale) else {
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
            match ViewportGpu::new(instance.clone(), shared) {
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
            self.visible_spatial_count = self.scene.visible_3d().count();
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
        gpu.update_spatial_overlay(spatial_frame);
        match gpu.render_and_publish(
            self.scene.world(),
            &input,
            overlay,
            extraction,
            &mut shared.renderer,
        ) {
            Ok((rendered, imported)) => {
                self.stats.rendered_frames += 1;
                self.stats.last_work = rendered.report.work;
                self.stats.draw_calls = rendered.report.draw_calls(input.packet().target());
                self.stats.created_texture_calls += rendered.report.work.created_texture_calls;
                self.stats.created_buffer_calls += rendered.report.work.created_buffer_calls;
                self.stats.texture_cache = rendered.texture_cache;
                self.stats.extraction = rendered.extraction;
                self.stats.residency = rendered.residency;
                gpu.retain_report(input.packet().frame_index(), rendered.report);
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
                eprintln!("Nara viewport render_and_publish error: {error:#}");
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
        self.gpu.as_ref().map(ViewportGpu::gpu_context)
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
        let mut frame = OverlayFrame {
            view: None,
            grid: self.show_grid.then(OverlayGrid::default),
            primitives: Vec::new(),
        };
        if self.show_colliders {
            self.scene.append_colliders(
                &mut frame,
                OverlayStroke::new(Color::rgba(0.28, 0.85, 0.56, 0.72), 1.5),
            );
        }
        if let Some(corners) = self.framing_guide_2d.world_corners() {
            frame.primitives.push(OverlayPrimitive::Rect {
                corners,
                stroke: OverlayStroke::new(Color::rgba(1.0, 0.78, 0.24, 0.90), 1.5),
            });
            if let Some(safe) = self.framing_guide_2d.safe_corners() {
                frame.primitives.push(OverlayPrimitive::Rect {
                    corners: safe,
                    stroke: OverlayStroke::new(Color::rgba(1.0, 0.78, 0.24, 0.45), 1.0),
                });
            }
        }
        let selection_stroke = OverlayStroke::new(Color::rgba(0.32, 0.74, 1.0, 0.95), 2.0);
        for &entity in session.selection().entities() {
            if let Some(quad) = self.scene.selection_quad(entity) {
                let corners = quad.world_corners().map(|pt| pt.0);
                frame.primitives.push(OverlayPrimitive::Rect {
                    corners,
                    stroke: selection_stroke,
                });
            }
        }
        if self.brushing() {
            self.brush_overlay(session, &mut frame);
        } else if let Some(gizmo) = self.active_gizmo(session) {
            append_gizmo_2d(&mut frame, gizmo, self.camera_2d, self.tool);
        }
        frame
    }

    fn active_gizmo(&self, session: &EditorSession) -> Option<Gizmo2D> {
        let active = *session.selection().entities().last()?;
        let affine = self.scene.world_affine(active)?;
        let angle = affine.matrix2.x_axis.y.atan2(affine.matrix2.x_axis.x);
        Gizmo2D::new(WorldPoint(affine.translation), angle)
    }

    fn targets_busy(&mut self) {
        self.stats.targets_busy += 1;
        self.requested_frames = self.requested_frames.max(1);
        self.dirty = true;
    }

    fn apply_layout(&mut self, layout: Layout) {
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
        if Layout::read(tree, node, scale) == Some(captured) {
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
        let Some(gizmo) = self.active_gizmo(workspace.session()) else {
            return Start::Miss;
        };
        let Some(drag) = gizmo.begin_drag(&self.camera_2d, self.tool, point) else {
            return Start::Miss;
        };
        let id = workspace.active_tab().id;
        match GizmoSelection2D::begin_in_workspace(&mut workspace.documents, id, gizmo, |p| {
            self.scene.world_affine(p)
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
                if let Some(layout) = Layout::read(tree, viewport_node, scale) {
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
                if let Some([lx, ly]) = hit {
                    if self.mode == ViewportMode::ThreeD
                        && let Some(frame) = self
                            .presented_snapshot
                            .as_ref()
                            .filter(|s| Some(s.layout) == Layout::read(tree, viewport_node, scale))
                        && let Some(axis) = orientation_axis_at(frame, *point)
                    {
                        let changed = self.snap_orientation_axis(axis);
                        response.consumed = true;
                        return (changed, None);
                    }
                    let panel_pt =
                        if self.mode == ViewportMode::ThreeD {
                            let Some(frame) = self.presented_snapshot.as_ref().filter(|s| {
                                Some(s.layout) == Layout::read(tree, viewport_node, scale)
                            }) else {
                                self.request_frames(1);
                                response.consumed = true;
                                return (true, None);
                            };
                            frame.layout.local(*point)
                        } else {
                            PanelPoint(Vec2::new(lx, ly))
                        };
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

fn append_gizmo_2d(
    frame: &mut OverlayFrame,
    gizmo: Gizmo2D,
    camera: ViewportCamera2D,
    tool: ToolMode,
) {
    let x_stroke = OverlayStroke::new(Color::rgba(0.95, 0.36, 0.36, 0.95), 2.5);
    let y_stroke = OverlayStroke::new(Color::rgba(0.36, 0.88, 0.44, 0.95), 2.5);
    let ring_stroke = OverlayStroke::new(Color::rgba(0.45, 0.72, 1.0, 0.90), 2.0);
    match gizmo.geometry(&camera, tool) {
        Some(GizmoGeometry2D::Move(axes) | GizmoGeometry2D::Scale(axes)) => {
            frame.primitives.push(OverlayPrimitive::Line {
                from: axes.pivot.0,
                to: axes.x_end.0,
                stroke: x_stroke,
            });
            frame.primitives.push(OverlayPrimitive::Line {
                from: axes.pivot.0,
                to: axes.y_end.0,
                stroke: y_stroke,
            });
            frame.primitives.push(OverlayPrimitive::Circle {
                center: axes.pivot.0,
                radius: axes.center_radius,
                stroke: ring_stroke,
            });
        }
        Some(GizmoGeometry2D::Rotate(ring)) => {
            frame.primitives.push(OverlayPrimitive::Circle {
                center: ring.pivot.0,
                radius: ring.radius,
                stroke: ring_stroke,
            });
        }
        None => {
            frame.primitives.push(OverlayPrimitive::Circle {
                center: gizmo.pivot().0,
                radius: 8.0 / camera.zoom().max(0.01),
                stroke: ring_stroke,
            });
        }
    }
}

#[cfg(test)]
mod tests;

pub(crate) fn physical_extent(
    camera: &ViewportCamera2D,
    scale: f32,
) -> Result<Extent2d, ViewportError> {
    let physical = (camera.panel_size().as_vec2() * scale).round();
    if physical.min_element() < 1.0
        || !physical.is_finite()
        || f64::from(physical.max_element()) > f64::from(i32::MAX)
    {
        return Err(ViewportError::InvalidExtent);
    }
    Extent2d::new(physical.x as u32, physical.y as u32).ok_or(ViewportError::InvalidExtent)
}
