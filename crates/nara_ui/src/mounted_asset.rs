use std::{collections::BTreeMap, sync::Arc};

use fret_data::runtime::BundleError;
use nara_app::{App, CoreStage, PluginError};
use nara_asset::{
    AssetError, AssetLoadContext, AssetLoadError, AssetLoader, AssetProductRef, AssetSlotRevision,
    AssetStates, Assets, Handle, LoadState, NpakEntryKind,
    fret::{FretAssetError, FretAtlasAsset, FretDocumentAsset, FretShaderAsset},
    image::{ImageAsset, ImageAssetLoader},
    load_asset_product_sync,
};
use nara_audio::{AudioClip, AudioClipError, AudioClipLoader};
use nara_ecs::{IntoScheduleConfigs, NonSendMut, Res, World};

use crate::{
    FontFace, FontFaceError, Ui, UiDocument, UiId, UiSurfaceMode, document::BundleProgram,
    load_fret_bundle,
};

#[derive(Debug, Default, Clone)]
pub(crate) struct UiResources {
    pub(crate) images: BTreeMap<String, Arc<ImageAsset>>,
    pub(crate) atlases: BTreeMap<String, FretAtlasAsset>,
    pub(crate) pages: BTreeMap<AssetProductRef, Arc<ImageAsset>>,
    pub(crate) shaders: BTreeMap<String, FretShaderAsset>,
    pub(crate) sounds: BTreeMap<String, AudioClip>,
    pub(crate) fonts: BTreeMap<String, FontFace>,
    pub(crate) icons: Vec<([u8; 16], fret_render::Icon)>,
}

#[cfg(feature = "wgpu")]
impl UiResources {
    fn has_gpu_resources(&self) -> bool {
        !self.images.is_empty() || !self.atlases.is_empty() || !self.shaders.is_empty()
    }
}

/// A cooked Fret document and its linked resources. Load it by product reference with
/// [`nara_asset::load_asset_product_sync`] after installing [`crate::UiPlugin`].
#[derive(Debug)]
pub struct UiDocumentAsset {
    program: BundleProgram,
    resources: Arc<UiResources>,
}

pub(crate) struct BundleLoader;

impl AssetLoader for BundleLoader {
    type Asset = UiDocumentAsset;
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
        let program = BundleProgram {
            image: load_fret_bundle(&document)?,
            bindings: Arc::new(document.bindings().clone()),
            internal_row_entries: Arc::from(document.internal_row_entries()),
        };
        program.validate_host_bindings()?;
        let mut resources = UiResources::default();
        for (path, bytes) in document.embedded() {
            if let Some(name) = path.as_str().strip_prefix("@fret_ui/app/") {
                if name.starts_with("fonts/") {
                    resources
                        .fonts
                        .insert(name.to_owned(), FontFace::from_bytes(bytes.to_vec(), 0)?);
                } else if name.starts_with("cues/") {
                    resources.sounds.insert(
                        cue_name(name).to_owned(),
                        AudioClip::from_bytes(bytes.to_vec())?,
                    );
                }
            } else if path.as_str().starts_with("@fret_ui/icons/") {
                let icon = fret_render::Icon::from_svg_bytes(bytes)
                    .ok_or(FretAssetError::Invalid("invalid embedded Fret icon"))?;
                let mut digest = [0; 16];
                digest.copy_from_slice(&blake3::hash(bytes).as_bytes()[..16]);
                resources.icons.push((digest, icon));
            }
        }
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
                    resources.sounds.insert(cue_name(&name).to_owned(), clip);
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
        Ok(UiDocumentAsset {
            program,
            resources: Arc::new(resources),
        })
    }
}

fn cue_name(path: &str) -> &str {
    let path = path.strip_prefix("assets/").unwrap_or(path);
    path.rsplit_once('.').map_or(path, |(stem, _)| stem)
}

#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum UiAssetError {
    #[error("UiPlugin must be installed before mounting a Fret asset")]
    MissingUi,
    #[error("the loaded Fret bundle is unavailable")]
    MissingBundle,
    #[error("the Fret bundle requires an explicit template name")]
    TemplateRequired,
    #[error("'{0}' is not a public template in the Fret bundle")]
    UnknownTemplate(String),
    #[error(
        "Fret extern '{0}' is absent from the bundle host bus. Use the authored extern's host key."
    )]
    UnknownExtern(String),
    #[error(
        "Fret action '{0}' is absent from the bundle host bus. Use the authored action's host key."
    )]
    UnknownAction(String),
    #[error("a Fret document bundle links to itself")]
    SelfReference,
    #[error("Fret atlas '{name}' declares a different extent for page {page}")]
    AtlasPageSize { name: String, page: AssetProductRef },
    #[error(transparent)]
    Asset(#[from] AssetError),
    #[error("{0}")]
    Load(#[from] AssetLoadError),
    #[error(transparent)]
    Format(#[from] FretAssetError),
    #[error(transparent)]
    Blueprint(#[from] fret_data::BlueprintError),
    #[error(transparent)]
    Bundle(#[from] BundleError),
    #[error(transparent)]
    Font(#[from] FontFaceError),
    #[error(transparent)]
    Audio(#[from] AudioClipError),
}

/// Loads a document and its resource snapshot, then mounts the requested template.
/// Development reloads use the same registered handle and retain the live tree when its material bindings can be reused.
pub fn mount_ui_asset(
    world: &mut World,
    reference: AssetProductRef,
    template: &str,
    mode: UiSurfaceMode,
) -> Result<UiId, UiAssetError> {
    if world.get_non_send::<Ui>().is_none() {
        return Err(UiAssetError::MissingUi);
    }
    let handle = load_asset_product_sync::<UiDocumentAsset>(world, reference)?;
    let assets = world.resource::<Assets<UiDocumentAsset>>();
    let (document, slot) = instantiate(assets, handle, Some(template))?;
    Ok(world.non_send_mut::<Ui>().mount_asset(document, mode, slot))
}

pub(crate) fn instantiate(
    assets: &Assets<UiDocumentAsset>,
    handle: Handle<UiDocumentAsset>,
    template: Option<&str>,
) -> Result<(UiDocument, MountedAsset), UiAssetError> {
    let bundle = assets.get(handle).ok_or(UiAssetError::MissingBundle)?;
    let template = bundle.program.select_template(template)?;
    let document = UiDocument::with_resources(
        bundle.program.clone(),
        &template,
        Arc::clone(&bundle.resources),
    )?;
    let slot = MountedAsset {
        handle,
        observed: assets.slot_revision(handle),
    };
    Ok((document, slot))
}

impl Ui {
    pub(crate) fn mount_asset(
        &mut self,
        document: UiDocument,
        mode: UiSurfaceMode,
        slot: MountedAsset,
    ) -> UiId {
        let id = self.mount(document, mode);
        if let Some(surface) = self.surfaces.borrow_mut().get_mut(&id) {
            surface.asset = Some(slot);
        }
        id
    }
}

pub(crate) struct MountedAsset {
    handle: Handle<UiDocumentAsset>,
    observed: AssetSlotRevision,
}

pub(crate) struct UiBundlePatch {
    pub(crate) program: BundleProgram,
    pub(crate) resources: Arc<UiResources>,
}

impl UiBundlePatch {
    pub(crate) fn apply(self, document: &mut UiDocument) -> Result<(), UiAssetError> {
        document.patch_bundle(self.program, self.resources)
    }
}

pub(crate) fn install(app: &mut App) -> Result<&mut App, PluginError> {
    app.add_systems(
        CoreStage::Extract,
        patch_bundles.before(crate::binding::UiBindingSet),
    )
}

pub(crate) fn patch_bundles(
    ui: NonSendMut<Ui>,
    assets: Res<Assets<UiDocumentAsset>>,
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
        if current == asset.observed {
            continue;
        }
        asset.observed = current;
        #[cfg(feature = "wgpu")]
        {
            surface.pending_patch = None;
        }
        let Some(bundle) = assets.get(asset.handle) else {
            continue;
        };
        let patch = UiBundlePatch {
            program: bundle.program.clone(),
            resources: Arc::clone(&bundle.resources),
        };
        #[cfg(feature = "wgpu")]
        if surface.document.has_consumed_extraction()
            || patch.resources.has_gpu_resources()
            || surface.document.resources().has_gpu_resources()
        {
            surface.pending_patch = Some(patch);
            surface.reload_error = None;
            continue;
        }
        surface.reload_error = patch
            .apply(&mut surface.document)
            .err()
            .map(|error| error.to_string());
    }
}

#[cfg(all(test, feature = "wgpu", not(target_family = "wasm")))]
#[path = "../tests/unit/mounted_asset.rs"]
mod tests;
