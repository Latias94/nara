use std::{collections::BTreeMap, sync::Arc};

use fret_data::UiBlueprint;
use nara_app::{App, CoreStage, PluginError};
use nara_asset::{
    AssetError, AssetLoadContext, AssetLoadError, AssetLoader, AssetProductRef, AssetSlotRevision,
    AssetStates, Assets, Handle, LoadState, NpakEntryKind,
    fret::{FretAssetError, FretAtlasAsset, FretDocumentAsset, FretShaderAsset},
    image::{ImageAsset, ImageAssetLoader},
    load_asset_product_sync,
};
use nara_audio::{AudioClip, AudioClipLoader};
use nara_ecs::{IntoScheduleConfigs, NonSendMut, Res, World};

use crate::{FontFace, FontFaceError, Ui, UiDocument, UiId, UiSurfaceMode, load_fret_blueprint};

#[derive(Debug, Default, Clone)]
pub(crate) struct UiResources {
    pub(crate) images: BTreeMap<String, Arc<ImageAsset>>,
    pub(crate) atlases: BTreeMap<String, FretAtlasAsset>,
    pub(crate) pages: BTreeMap<AssetProductRef, Arc<ImageAsset>>,
    pub(crate) shaders: BTreeMap<String, FretShaderAsset>,
    pub(crate) sounds: BTreeMap<String, AudioClip>,
    pub(crate) fonts: BTreeMap<String, FontFace>,
}

#[cfg(feature = "wgpu")]
impl UiResources {
    fn has_gpu_resources(&self) -> bool {
        !self.images.is_empty() || !self.atlases.is_empty() || !self.shaders.is_empty()
    }
}

#[derive(Debug)]
pub(crate) struct LoadedUiBundle {
    document: FretDocumentAsset,
    resources: Arc<UiResources>,
}

pub(crate) struct BundleLoader;

impl AssetLoader for BundleLoader {
    type Asset = LoadedUiBundle;
    type Error = UiAssetError;

    fn cooked_kind(&self) -> Option<NpakEntryKind> {
        Some(NpakEntryKind::FretBundle)
    }

    fn load(
        &self,
        bytes: &[u8],
        context: &mut AssetLoadContext<'_>,
    ) -> Result<Self::Asset, Self::Error> {
        let document = FretDocumentAsset::from_cooked(bytes)?;
        load_fret_blueprint(&document)?;
        let mut resources = UiResources::default();
        for (path, link) in document.resources() {
            if context.reference() == link.product {
                return Err(UiAssetError::SelfReference);
            }
            let name = path.as_str().to_owned();
            match link.kind {
                NpakEntryKind::Image => {
                    let image =
                        context.decode_product_dependency(link.product, &ImageAssetLoader)?;
                    resources.images.insert(name, Arc::new(image));
                }
                NpakEntryKind::FretAtlas => {
                    let bytes = context.read_product_dependency(link.product, Some(link.kind))?;
                    let atlas = FretAtlasAsset::from_cooked(&bytes)?;
                    for page in atlas.pages() {
                        let image = match resources.pages.entry(page.image) {
                            std::collections::btree_map::Entry::Occupied(entry) => entry.into_mut(),
                            std::collections::btree_map::Entry::Vacant(entry) => {
                                let image = context
                                    .decode_product_dependency(page.image, &ImageAssetLoader)?;
                                entry.insert(Arc::new(image))
                            }
                        };
                        if image.extent() != page.size {
                            return Err(UiAssetError::AtlasPageSize {
                                name,
                                page: page.image,
                            });
                        }
                    }
                    resources.atlases.insert(name, atlas);
                }
                NpakEntryKind::FretShader => {
                    let bytes = context.read_product_dependency(link.product, Some(link.kind))?;
                    resources
                        .shaders
                        .insert(name, FretShaderAsset::from_cooked(&bytes)?);
                }
                NpakEntryKind::Audio => {
                    let clip = context.decode_product_dependency(link.product, &AudioClipLoader)?;
                    resources.sounds.insert(name, clip);
                }
                NpakEntryKind::Font => {
                    let bytes = context.read_product_dependency(link.product, Some(link.kind))?;
                    resources
                        .fonts
                        .insert(name, FontFace::from_bytes(bytes, 0)?);
                }
                kind => return Err(FretAssetError::UnsupportedLink(kind).into()),
            }
        }
        Ok(LoadedUiBundle {
            document,
            resources: Arc::new(resources),
        })
    }
}

#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum UiAssetError {
    #[error("UiPlugin must be installed before mounting a Fret asset")]
    MissingUi,
    #[error("the loaded Fret bundle is unavailable")]
    MissingBundle,
    #[error("a Fret document bundle links to itself")]
    SelfReference,
    #[error("Fret atlas '{name}' declares a different extent for page {page}")]
    AtlasPageSize { name: String, page: AssetProductRef },
    #[error(transparent)]
    Asset(#[from] AssetError),
    #[error(transparent)]
    Load(#[from] AssetLoadError),
    #[error(transparent)]
    Format(#[from] FretAssetError),
    #[error(transparent)]
    Parse(#[from] crate::FretBundleParseError),
    #[error(transparent)]
    Blueprint(#[from] fret_data::BlueprintError),
    #[error(transparent)]
    Font(#[from] FontFaceError),
}

/// Loads a document and its resource snapshot, then mounts the requested template.
/// Development reloads use the same registered handle and patch the live tree in place.
pub fn mount_ui_asset(
    world: &mut World,
    reference: AssetProductRef,
    template: &str,
    mode: UiSurfaceMode,
) -> Result<UiId, UiAssetError> {
    if world.get_non_send::<Ui>().is_none() {
        return Err(UiAssetError::MissingUi);
    }
    let handle = load_asset_product_sync::<LoadedUiBundle>(world, reference)?;
    let assets = world.resource::<Assets<LoadedUiBundle>>();
    let bundle = assets.get(handle).ok_or(UiAssetError::MissingBundle)?;
    let mut document = UiDocument::new(load_fret_blueprint(&bundle.document)?, template)?;
    document.replace_resources(Arc::clone(&bundle.resources));
    let slot = MountedAsset {
        handle,
        attempted: assets.slot_revision(handle),
    };
    let mut ui = world.non_send_mut::<Ui>();
    let id = ui.mount(document, mode);
    if let Some(surface) = ui.surfaces.borrow_mut().get_mut(&id) {
        surface.asset = Some(slot);
    }
    Ok(id)
}

pub(crate) struct MountedAsset {
    handle: Handle<LoadedUiBundle>,
    attempted: AssetSlotRevision,
}

pub(crate) struct UiBundlePatch {
    blueprint: UiBlueprint,
    pub(crate) resources: Arc<UiResources>,
}

impl UiBundlePatch {
    pub(crate) fn apply(self, document: &mut UiDocument) -> Result<(), fret_data::BlueprintError> {
        document.patch(self.blueprint)?;
        document.replace_resources(self.resources);
        Ok(())
    }
}

pub(crate) fn install(app: &mut App) -> Result<&mut App, PluginError> {
    app.add_systems(
        CoreStage::Extract,
        patch_bundles.before(crate::binding::UiBindingSet),
    )
}

fn patch_bundles(
    ui: NonSendMut<Ui>,
    assets: Res<Assets<LoadedUiBundle>>,
    states: Res<AssetStates>,
) {
    for surface in ui.surfaces.borrow_mut().values_mut() {
        let Some(asset) = &mut surface.asset else {
            continue;
        };
        if let Some(LoadState::Failed { message }) = states
            .state(asset.handle.id())
            .map(|state| state.load_state())
        {
            #[cfg(feature = "wgpu")]
            {
                surface.pending_patch = None;
            }
            if surface.reload_error.as_ref() != Some(message) {
                surface.reload_error = Some(message.clone());
            }
            continue;
        }
        let current = assets.slot_revision(asset.handle);
        if current == asset.attempted {
            continue;
        }
        asset.attempted = current;
        let Some(bundle) = assets.get(asset.handle) else {
            continue;
        };
        let blueprint = match load_fret_blueprint(&bundle.document) {
            Ok(blueprint) => blueprint,
            Err(error) => {
                surface.reload_error = Some(error.to_string());
                continue;
            }
        };
        let patch = UiBundlePatch {
            blueprint,
            resources: Arc::clone(&bundle.resources),
        };
        #[cfg(feature = "wgpu")]
        if patch.resources.has_gpu_resources() || surface.document.resources().has_gpu_resources() {
            surface.pending_patch = Some(patch);
            continue;
        }
        surface.reload_error = patch
            .apply(&mut surface.document)
            .err()
            .map(|error| error.to_string());
    }
}
