use std::io;

use nara_app::{AddPluginsError, AppRunError, PluginError, RuntimeDriveError, RuntimeScopeError};
use nara_asset::{AssetError, AssetSourceKind, AssetStateError, image::ImageImportError};
use nara_core::{AssetId, EntityUuid};
use nara_render_2d::material::SpriteMaterialAssetError;
use nara_render_core::RenderFramePacketError;
use nara_scene::authoring::{SceneComponentError, SceneDocumentError};

use crate::assets;

#[derive(Debug, thiserror::Error)]
pub enum PreviewError {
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
    #[cfg(feature = "scene-preview")]
    #[error(transparent)]
    Animation(#[from] nara_editor_core::animation_timeline::PropertyAnimationError),
    #[error("Could not preview tilemap: {0}")]
    Tilemap(String),
    #[error("the preview scene did not extract its camera")]
    MissingCamera,
    #[error(transparent)]
    Packet(#[from] RenderFramePacketError),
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
