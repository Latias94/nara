pub mod assets;
pub mod gpu;
pub mod scene;

use std::{io, path::Path};

use fret_core::input::{CursorIcon, PointerCapture};
use fret_core::{
    InputEvent, InputResponse, KeyCode, Modifiers, NodeId, PointerButton, TextureResolution, UiTree,
};
use fret_host::SharedGpuContext;
use nara_app::{AddPluginsError, AppRunError, PluginError, RuntimeDriveError, RuntimeScopeError};
use nara_asset::{AssetError, AssetSourceKind, AssetStateError, image::ImageImportError};
use nara_core::{AssetId, Color, EntityUuid, Vec2, Vec3};
use nara_editor_core::{
    EditorGesture, EditorSession,
    viewport::{
        Gizmo2D, GizmoDrag2D, GizmoGeometry2D, GizmoSelection2D, GridSnap2D, PanelPoint, PanelSize,
        PickCandidate2D, ToolMode, ViewportCamera2D, WorldPoint,
    },
    viewport3d::{ViewportCamera3D, ViewportProjection3D},
};
use nara_editor_gizmo::{OverlayFrame, OverlayGrid, OverlayPrimitive, OverlayStroke};
use nara_render_2d::{material::SpriteMaterialAssetError, sprite_render::SpriteRenderStats};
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
    #[error("could not read preview PNG '{path}': {source}")]
    ReadImage {
        path: String,
        #[source]
        source: io::Error,
    },
    #[error(transparent)]
    DecodeImage(Box<ViewportImageDecodeError>),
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
    pub texture_cache: TextureCacheStats,
    pub extraction: SpriteRenderStats,
}

enum DragAction {
    Pan {
        last: Vec2,
    },
    Orbit3D {
        last: Vec2,
    },
    Gizmo {
        drag: GizmoDrag2D,
        selection: GizmoSelection2D,
        gesture: EditorGesture,
    },
}

/// Manages the Nara preview scene, 2D/3D editor cameras, picking, gizmo drags,
/// zero-copy `ExternalTextureDesc::with_owner` publication, and Device-Loss recovery.
pub struct EditorViewport {
    scene: PreviewScene,
    gpu: Option<ViewportGpu>,
    pub camera_2d: ViewportCamera2D,
    pub camera_3d: ViewportCamera3D,
    pub mode: ViewportMode,
    pub tool: ToolMode,
    pub show_grid: bool,
    pub show_colliders: bool,
    pub dirty: bool,
    requested_frames: u32,
    last_revision: Option<(u64, u64)>,
    last_extent: Option<Extent2d>,
    last_selection: Vec<EntityUuid>,
    presented_selection: Vec<EntityUuid>,
    picks: Vec<PickCandidate2D>,
    drag: Option<DragAction>,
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
            mode: ViewportMode::TwoD,
            tool: ToolMode::Move,
            show_grid: true,
            show_colliders: true,
            dirty: true,
            requested_frames: 0,
            last_revision: None,
            last_extent: None,
            last_selection: Vec::new(),
            presented_selection: Vec::new(),
            picks: Vec::new(),
            drag: None,
            stats: ViewportStats::default(),
            last_error: None,
        })
    }

    pub fn stats(&self) -> ViewportStats {
        self.stats
    }

    pub fn presented_selection(&self) -> &[EntityUuid] {
        &self.presented_selection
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
        self.gpu = None;
        self.dirty = true;
    }

    pub fn on_gpu_recovered(&mut self) {
        self.gpu = None;
        self.stats.gpu_recoveries += 1;
        self.dirty = true;
    }

    pub fn set_mode(&mut self, mode: ViewportMode) {
        if self.mode != mode {
            self.mode = mode;
            self.dirty = true;
        }
    }

    pub fn detect_scene_mode(&mut self, document: &SceneDocument) {
        let has_3d = document.entities.iter().any(|entity| {
            entity.components.keys().any(|id| {
                let name = id.as_str();
                name.contains("3d") || name.contains("ModelScene") || name.contains("Mesh3d")
            })
        });
        let has_2d = document.entities.iter().any(|entity| {
            entity.components.keys().any(|id| {
                id.as_str().contains("SpriteSource") || id.as_str().contains("Transform2d")
            })
        });
        self.mode = if has_3d && !has_2d {
            ViewportMode::ThreeD
        } else {
            ViewportMode::TwoD
        };
        self.dirty = true;
    }

    pub fn sync_scene(
        &mut self,
        document: &SceneDocument,
        assets: &PreviewAssets,
        revision: (u64, u64),
        selection: &[EntityUuid],
    ) {
        if self.last_revision != Some(revision) {
            match self.scene.install_document(document, Some(assets)) {
                Ok(()) => {
                    let first_sync = self.last_revision.is_none();
                    self.last_revision = Some(revision);
                    self.last_error = None;
                    self.dirty = true;
                    if first_sync {
                        self.frame_selection(&[]);
                    }
                }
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

    pub fn frame_selection(&mut self, selection: &[EntityUuid]) {
        if let Some([min, max]) = self.scene.scene_bounds(selection) {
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
        let Some(bounds) = tree.bounds(viewport_node) else {
            return false;
        };
        let logical_w = bounds.width.max(64.0);
        let logical_h = bounds.height.max(64.0);
        if let Some(panel_size) = PanelSize::new(logical_w, logical_h)
            && self.camera_2d.panel_size() != panel_size
        {
            self.camera_2d.resize(panel_size);
            let _ = self.camera_3d.resize(panel_size);
            self.dirty = true;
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

        let input = match self.scene.render_input(self.camera_2d, extent) {
            Ok(input) => input,
            Err(error) => {
                eprintln!("Nara viewport render_input error: {error:#}");
                self.last_error = Some(error.to_string());
                return false;
            }
        };
        self.scene.collect_picks(&mut self.picks);
        let overlay = self.build_overlay(session);
        let sprites = self.scene.sprite_batches();
        let extraction = self.scene.extraction();

        let Some(gpu) = self.gpu.as_mut() else {
            return false;
        };
        match gpu.render_and_publish(&input, sprites, overlay, extraction, &mut shared.renderer) {
            Ok((rendered, imported)) => {
                self.stats.rendered_frames += 1;
                self.stats.last_work = rendered.report.work;
                self.stats.created_texture_calls += rendered.report.work.created_texture_calls;
                self.stats.created_buffer_calls += rendered.report.work.created_buffer_calls;
                self.stats.texture_cache = rendered.texture_cache;
                self.stats.extraction = rendered.extraction;
                if imported {
                    self.stats.image_imports += 1;
                } else {
                    self.stats.image_updates += 1;
                    self.stats.retained_presentations += 1;
                }
                self.presented_selection = session.selection().entities().to_vec();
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
                shared.renderer.mark_texture_updated(SCENE_TEXTURE_ID);
                true
            }
            Err(ViewportError::TargetsBusy) => {
                self.stats.targets_busy += 1;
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
        match self.mode {
            ViewportMode::TwoD => {
                let c = self.camera_2d.center();
                format!(
                    "2D ({:.1}, {:.1}) {:.0}% · {} sprites",
                    c.0.x,
                    c.0.y,
                    self.camera_2d.zoom() * 100.0,
                    self.stats.extraction.extracted_sprites
                )
            }
            ViewportMode::ThreeD => {
                let p = self.camera_3d.position();
                format!(
                    "3D ({:.1}, {:.1}, {:.1}) · {} entities",
                    p.x,
                    p.y,
                    p.z,
                    self.picks.len()
                )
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
        if let Some(gizmo) = self.active_gizmo(session) {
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

    /// Handles pointer and keyboard interactions targeting the scene viewport node.
    /// Returns `(changed, optional_editor_command, optional_selection)`.
    pub fn handle_input(
        &mut self,
        tree: &mut UiTree,
        viewport_node: NodeId,
        event: &InputEvent,
        response: &mut InputResponse,
        session: &mut EditorSession,
    ) -> (bool, Option<Vec<EntityUuid>>) {
        let hit = response
            .viewport_hit
            .and_then(|(node, local)| (node == viewport_node).then_some(local));
        let mut changed = false;
        let mut new_selection = None;

        match event {
            InputEvent::Wheel { .. } | InputEvent::TrackpadScroll { .. } => {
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
                            let _ = self.camera_3d.zoom(factor);
                        }
                    }
                    self.dirty = true;
                    response.consumed = true;
                    changed = true;
                }
            }
            InputEvent::PointerDown {
                id,
                button: PointerButton::Middle,
                point,
            } if hit.is_some() => {
                self.drag = Some(DragAction::Pan {
                    last: Vec2::new(point[0], point[1]),
                });
                let _ = tree.capture_pointer_for_device(
                    response.pointer_device,
                    PointerCapture {
                        id: *id,
                        button: PointerButton::Middle,
                        target: viewport_node,
                        pointer_lock: false,
                        cancel_on_escape: true,
                    },
                );
                response.consumed = true;
            }
            InputEvent::PointerDown {
                id,
                button: PointerButton::Secondary,
                point,
            } if hit.is_some() => {
                self.drag = Some(if self.mode == ViewportMode::ThreeD {
                    DragAction::Orbit3D {
                        last: Vec2::new(point[0], point[1]),
                    }
                } else {
                    DragAction::Pan {
                        last: Vec2::new(point[0], point[1]),
                    }
                });
                let _ = tree.capture_pointer_for_device(
                    response.pointer_device,
                    PointerCapture {
                        id: *id,
                        button: PointerButton::Secondary,
                        target: viewport_node,
                        pointer_lock: false,
                        cancel_on_escape: true,
                    },
                );
                response.consumed = true;
            }
            InputEvent::PointerDown {
                id,
                button: PointerButton::Primary,
                ..
            } if !response.suppressed => {
                if let Some([lx, ly]) = hit {
                    let panel_pt = PanelPoint(Vec2::new(lx, ly));
                    let modifiers = tree.input_modifiers();
                    // Check gizmo hit first if selection exists
                    if let Some(gizmo) = self.active_gizmo(session)
                        && let Some(drag) = gizmo.begin_drag(&self.camera_2d, self.tool, panel_pt)
                        && let Ok(Some(selection)) =
                            GizmoSelection2D::capture(session, gizmo, |entity| {
                                self.scene.parent_affine(entity)
                            })
                        && let Ok(gesture) = session.begin_gesture()
                    {
                        self.drag = Some(DragAction::Gizmo {
                            drag,
                            selection,
                            gesture,
                        });
                        let _ = tree.capture_pointer_for_device(
                            response.pointer_device,
                            PointerCapture {
                                id: *id,
                                button: PointerButton::Primary,
                                target: viewport_node,
                                pointer_lock: false,
                                cancel_on_escape: true,
                            },
                        );
                        response.consumed = true;
                    } else {
                        // CPU picking in 2D scene
                        let picked = self.camera_2d.pick(panel_pt, &self.picks);
                        let next = if modifiers.shift {
                            let mut list = session.selection().entities().to_vec();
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
                match &mut self.drag {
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
                    Some(DragAction::Orbit3D { last }) => {
                        let delta = current - *last;
                        *last = current;
                        let _ = self.camera_3d.orbit(delta);
                        self.dirty = true;
                        response.consumed = true;
                        changed = true;
                    }
                    Some(DragAction::Gizmo {
                        drag,
                        selection,
                        gesture,
                    }) => {
                        if let Some(bounds) = tree.bounds(viewport_node) {
                            let local =
                                PanelPoint(Vec2::new(point[0] - bounds.x, point[1] - bounds.y));
                            let delta = if modifiers.shift {
                                GridSnap2D::new(16.0)
                                    .and_then(|grid| drag.update_snapped(local, grid))
                            } else {
                                drag.update(local)
                            };
                            if let Some(delta) = delta
                                && let Ok(cmd) = selection.command(delta)
                                && session.apply_gesture(gesture, cmd).is_ok()
                            {
                                self.dirty = true;
                                changed = true;
                            }
                        }
                        response.consumed = true;
                    }
                    None => {}
                }
            }
            InputEvent::PointerUp { id, .. } | InputEvent::PointerCancel { id } => {
                if let Some(action) = self.drag.take() {
                    let _ = tree.release_pointer_capture_for_device(
                        response.pointer_device,
                        *id,
                        viewport_node,
                    );
                    if let DragAction::Gizmo { gesture, .. } = action {
                        if matches!(event, InputEvent::PointerCancel { .. }) {
                            let _ = session.cancel_gesture(&gesture);
                        } else {
                            let _ = session.end_gesture(&gesture);
                        }
                        self.dirty = true;
                        changed = true;
                    }
                    response.consumed = true;
                }
            }
            InputEvent::KeyDown { stroke, .. }
                if stroke.key == KeyCode::Escape && self.drag.is_some() =>
            {
                if let Some(DragAction::Gizmo { gesture, .. }) = self.drag.take() {
                    let _ = session.cancel_gesture(&gesture);
                    self.dirty = true;
                    changed = true;
                }
                response.consumed = true;
            }
            InputEvent::KeyDown { stroke, .. }
                if stroke.modifiers == Modifiers::default() && !response.consumed =>
            {
                let tool = match &stroke.key {
                    KeyCode::Character(ch) if ch.eq_ignore_ascii_case("q") => {
                        Some(ToolMode::Select)
                    }
                    KeyCode::Character(ch) if ch.eq_ignore_ascii_case("w") => Some(ToolMode::Move),
                    KeyCode::Character(ch) if ch.eq_ignore_ascii_case("e") => {
                        Some(ToolMode::Rotate)
                    }
                    KeyCode::Character(ch) if ch.eq_ignore_ascii_case("r") => Some(ToolMode::Scale),
                    KeyCode::Character(ch) if ch.eq_ignore_ascii_case("b") => {
                        Some(ToolMode::TileBrush)
                    }
                    KeyCode::Character(ch) if ch.eq_ignore_ascii_case("f") => {
                        self.frame_selection(session.selection().entities());
                        response.consumed = true;
                        changed = true;
                        None
                    }
                    _ => None,
                };
                if let Some(tool) = tool {
                    self.tool = tool;
                    self.dirty = true;
                    response.consumed = true;
                    changed = true;
                }
            }
            _ => {}
        }

        if let Ok(mut node) = tree.node_mut(viewport_node) {
            let cursor = match self.drag {
                Some(DragAction::Pan { .. } | DragAction::Orbit3D { .. }) => CursorIcon::Grabbing,
                Some(DragAction::Gizmo { .. }) => CursorIcon::Move,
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
