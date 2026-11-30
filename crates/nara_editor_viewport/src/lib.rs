//! Native editor viewport backed by Nara's scene renderer and Open-GPUI's imported images.

mod assets;
mod render_worker;
mod scene;
#[cfg(test)]
mod tests;

use std::{io, sync::Arc};

use nara_app::{AddPluginsError, AppRunError, PluginError, RuntimeDriveError, RuntimeScopeError};
use nara_asset::{
    AssetError, AssetSourceKind, AssetStateError, ProjectAssetDatabase, image::ImageImportError,
};
use nara_core::{Affine2, AssetId, EntityUuid, Vec2, vfs::DirAssetSource};
use nara_editor_core::viewport::{PickCandidate2D, ViewportCamera2D};
use nara_editor_gizmo::{OverlayFrame, OverlayStroke};
use nara_render_2d::{material::SpriteMaterialAssetError, sprite_render::SpriteRenderStats};
use nara_render_core::{
    Extent2d, RenderFramePacketError,
    gpu::{
        GpuDeviceErrors, TextureCacheStats, WgpuImageOutput, WgpuNativeWorkStats, WgpuRenderError,
    },
};
use nara_scene::authoring::{SceneComponentError, SceneDocument, SceneDocumentError};
use open_gpui::{
    Bounds, DevicePixels, ImageTexture, ImageTextureAlpha, ImageTextureSampling,
    ImageTextureTransfer, Pixels, Window, WindowId, point, size,
};
use open_gpui_wgpu::{DeviceErrorState, SharedWgpuContext, WgpuAtlas, WgpuImportedImageDescriptor};

use render_worker::RenderWorker;
use scene::PreviewScene;

pub use assets::PreviewAssets;
pub use render_worker::RenderedViewport;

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
    #[error("could not start the viewport renderer: {0}")]
    StartRenderer(#[source] io::Error),
    #[error("a viewport render is already queued")]
    RenderAlreadyQueued,
    #[error("the viewport renderer closed")]
    RendererClosed,
    #[error("all viewport targets are still in use")]
    TargetsBusy,
    #[error("the window has no native WGPU atlas")]
    MissingAtlas,
    #[error("the renderer did not export a usable sRGB viewport texture")]
    InvalidOutput,
    #[error("Open-GPUI could not import or paint the viewport: {0:#}")]
    Gpui(#[source] anyhow::Error),
}

/// A preview PNG that could not be decoded.
#[derive(Debug, thiserror::Error)]
#[error("could not decode preview PNG '{path}': {source}")]
pub struct ViewportImageDecodeError {
    pub path: String,
    #[source]
    pub source: ImageImportError,
}

/// An authored preview material or shader that could not be prepared.
#[derive(Debug, thiserror::Error)]
#[error("could not prepare preview material or shader '{path}': {source}")]
pub struct ViewportMaterialError {
    pub path: String,
    #[source]
    pub source: SpriteMaterialAssetError,
}

impl ViewportError {
    /// Whether this renderer can no longer accept work on its shared device.
    pub fn requires_restart(&self) -> bool {
        matches!(
            self,
            Self::RendererClosed | Self::Render(WgpuRenderError::DeviceLost)
        )
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RenderOutcome {
    /// A new registration requests a GPUI draw so its scene can paint the handle.
    Imported,
    /// The existing registration requests a retained presentation.
    Updated,
}

/// Cumulative work for one viewport, plus facts from its last successful Nara submission.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ViewportStats {
    pub rendered_frames: u64,
    pub targets_busy: u64,
    pub image_imports: u64,
    pub image_updates: u64,
    pub retained_presentations: u64,
    pub created_texture_calls: u64,
    pub created_buffer_calls: u64,
    pub last_work: WgpuNativeWorkStats,
    pub texture_cache: TextureCacheStats,
    pub extraction: SpriteRenderStats,
}

/// One scene pane and its current window-local image registration.
///
/// Create every destination window with the same shared context used here. Queue work with
/// [`Self::render`] and publish the result to the owning window with [`Self::publish`].
pub struct EditorViewport {
    scene: PreviewScene,
    renderer: RenderWorker,
    image: Option<ImportedImage>,
    stats: ViewportStats,
}

impl EditorViewport {
    pub fn new(shared: &SharedWgpuContext) -> Result<Self, ViewportError> {
        Ok(Self {
            scene: PreviewScene::new()?,
            renderer: RenderWorker::new(shared.clone())?,
            image: None,
            stats: ViewportStats::default(),
        })
    }

    /// Applies an authored edit and updates world geometry for the shell's next overlay frame.
    /// Image IDs resolve through the database relative to the project directory source.
    /// Without the source and database, textured sprites preview as their solid tint.
    /// An invalid document or failed image load leaves the current preview in place.
    pub fn set_scene(
        &mut self,
        document: &SceneDocument,
        assets: Option<(&DirAssetSource, &ProjectAssetDatabase)>,
    ) -> Result<(), ViewportError> {
        self.scene.set_document(document, assets)
    }

    /// Applies a scene using assets prepared by a background job. This performs no source I/O.
    pub fn set_prepared_scene(
        &mut self,
        document: &SceneDocument,
        assets: &PreviewAssets,
    ) -> Result<(), ViewportError> {
        self.scene.install_document(document, Some(assets))
    }

    /// Queues the current immutable extraction and overlay for submission on the shared queue.
    pub fn render(
        &mut self,
        camera: &ViewportCamera2D,
        scale: f32,
        overlay: OverlayFrame,
    ) -> Result<impl Future<Output = Result<RenderedViewport, ViewportError>> + use<>, ViewportError>
    {
        let extent = physical_extent(camera, scale)?;
        let input = self.scene.render_input(*camera, extent)?;
        self.renderer.render(
            input,
            self.scene.sprite_batches(),
            overlay,
            self.scene.extraction(),
        )
    }

    /// Publishes a submitted image and returns its registration for the matching receipt.
    pub fn publish(
        &mut self,
        window: &mut Window,
        rendered: RenderedViewport,
    ) -> Result<(RenderOutcome, ImageTexture), ViewportError> {
        let atlas = WgpuAtlas::for_window(window).ok_or(ViewportError::MissingAtlas)?;
        let RenderedViewport {
            output,
            report,
            texture_cache,
            extraction,
            ..
        } = rendered;
        let extent = output.extent();
        let descriptor = import_descriptor(output)?;
        self.stats.rendered_frames += 1;
        self.stats.last_work = report.work;
        self.stats.created_texture_calls += report.work.created_texture_calls;
        self.stats.created_buffer_calls += report.work.created_buffer_calls;
        self.stats.texture_cache = texture_cache;
        self.stats.extraction = extraction;

        let window_id = window.window_handle().window_id();
        if let Some(image) = &mut self.image
            && image.matches(window_id, &atlas)
            && image.extent == extent
        {
            atlas
                .update_image(&image.texture, descriptor)
                .map_err(ViewportError::Gpui)?;
            self.stats.image_updates += 1;
            Ok((RenderOutcome::Updated, image.texture.clone()))
        } else {
            let texture = atlas
                .import_image(descriptor)
                .map_err(ViewportError::Gpui)?;
            self.image = Some(ImportedImage {
                texture: texture.clone(),
                atlas,
                window: window_id,
                extent,
            });
            window.refresh();
            self.stats.image_imports += 1;
            Ok((RenderOutcome::Imported, texture))
        }
    }

    pub fn record_targets_busy(&mut self) {
        self.stats.targets_busy += 1;
    }

    /// Returns the current handle for its owning window and atlas epoch.
    pub fn texture(&self, window: &Window) -> Option<&ImageTexture> {
        let image = self.image.as_ref()?;
        let atlas = WgpuAtlas::for_window(window)?;
        image
            .matches(window.window_handle().window_id(), &atlas)
            .then_some(&image.texture)
    }

    /// Paints the latest available image during the GPUI paint phase.
    pub fn paint(&self, bounds: Bounds<Pixels>, window: &mut Window) -> Result<(), ViewportError> {
        if let Some(image) = self.texture(window) {
            window
                .paint_image_texture(bounds, Default::default(), image)
                .map_err(ViewportError::Gpui)?;
        }
        Ok(())
    }

    /// Records a matching native presentation that replayed the existing window scene.
    pub fn record_retained_presentation(&mut self) {
        self.stats.retained_presentations += 1;
    }

    #[must_use]
    pub const fn stats(&self) -> ViewportStats {
        self.stats
    }

    /// Bounds of visible authored sprites, independent of camera culling or texture publication.
    /// An empty selection includes the whole scene.
    pub fn scene_bounds(&self, selection: &[EntityUuid]) -> Option<[Vec2; 2]> {
        self.scene.scene_bounds(selection)
    }

    /// Captures the last extraction's visible sprite quads in back-to-front draw order.
    pub fn collect_picks(&self, output: &mut Vec<PickCandidate2D>) {
        self.scene.collect_picks(output);
    }

    /// The current scene's visible sprite quad, including while its image awaits submission.
    pub fn selection_quad(&self, entity: EntityUuid) -> Option<PickCandidate2D> {
        self.scene.selection_quad(entity)
    }

    pub fn world_affine(&self, entity: EntityUuid) -> Option<Affine2> {
        self.scene.world_affine(entity)
    }

    /// Returns the parent frame, or identity for a known root entity.
    pub fn parent_affine(&self, entity: EntityUuid) -> Option<Affine2> {
        self.scene.parent_affine(entity)
    }

    /// Appends the visible authored collider outlines in world coordinates.
    pub fn append_colliders(&self, frame: &mut OverlayFrame, stroke: OverlayStroke) {
        self.scene.append_colliders(frame, stroke);
    }
}

struct ImportedImage {
    texture: ImageTexture,
    atlas: Arc<WgpuAtlas>,
    window: WindowId,
    extent: Extent2d,
}

impl ImportedImage {
    fn matches(&self, window: WindowId, atlas: &Arc<WgpuAtlas>) -> bool {
        self.window == window && Arc::ptr_eq(&self.atlas, atlas) && self.texture.validate().is_ok()
    }
}

struct NaraDeviceErrors(Arc<DeviceErrorState>);

impl GpuDeviceErrors for NaraDeviceErrors {
    fn observe_error(&self, cursor: &mut u64) -> Option<String> {
        self.0.observe_error(cursor)
    }

    fn on_device_lost(&self, observer: &Arc<dyn Fn() + Send + Sync>) {
        self.0.on_device_lost(observer);
    }
}

fn physical_extent(camera: &ViewportCamera2D, scale: f32) -> Result<Extent2d, ViewportError> {
    let physical = (camera.panel_size().as_vec2() * scale).round();
    if physical.min_element() < 1.0
        || !physical.is_finite()
        || f64::from(physical.max_element()) > f64::from(i32::MAX)
    {
        return Err(ViewportError::InvalidExtent);
    }
    Extent2d::new(physical.x as u32, physical.y as u32).ok_or(ViewportError::InvalidExtent)
}

fn import_descriptor(
    output: WgpuImageOutput,
) -> Result<WgpuImportedImageDescriptor, ViewportError> {
    let owner = Arc::new(output);
    let texture = owner.native_texture().ok_or(ViewportError::InvalidOutput)?;
    if texture.format() != WgpuImageOutput::FORMAT
        || !texture
            .usage()
            .contains(wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::TEXTURE_BINDING)
    {
        return Err(ViewportError::InvalidOutput);
    }
    let extent = owner.extent();
    let width = i32::try_from(extent.width).map_err(|_| ViewportError::InvalidOutput)?;
    let height = i32::try_from(extent.height).map_err(|_| ViewportError::InvalidOutput)?;
    Ok(WgpuImportedImageDescriptor {
        texture: texture.clone(),
        mip_level: 0,
        array_layer: 0,
        region: Bounds::new(
            point(DevicePixels(0), DevicePixels(0)),
            size(DevicePixels(width), DevicePixels(height)),
        ),
        transfer: ImageTextureTransfer::Srgb,
        alpha: ImageTextureAlpha::Premultiplied,
        sampling: ImageTextureSampling::Linear,
        owner: Some(owner),
    })
}
