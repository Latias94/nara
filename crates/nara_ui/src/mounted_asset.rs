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
#[cfg(feature = "audio")]
use nara_audio::{AudioClip, AudioClipError, AudioClipLoader};
use nara_ecs::{IntoScheduleConfigs, NonSendMut, Res, World};

use crate::{
    FontFace, FontFaceError, Ui, UiDocument, UiId, UiSurfaceMode, document::BundleProgram,
    load_fret_bundle,
};

#[derive(Debug, Clone)]
pub enum UiTextureSource {
    Image(Arc<ImageAsset>),
    FrameImage(Handle<nara_asset::RenderImage2d>),
}
impl From<Arc<ImageAsset>> for UiTextureSource {
    fn from(value: Arc<ImageAsset>) -> Self {
        Self::Image(value)
    }
}
impl From<Handle<nara_asset::RenderImage2d>> for UiTextureSource {
    fn from(value: Handle<nara_asset::RenderImage2d>) -> Self {
        Self::FrameImage(value)
    }
}
#[derive(Debug, Default, Clone)]
pub(crate) struct UiResources {
    pub(crate) static_resources: Arc<StaticUiResources>,
    #[cfg(feature = "wgpu")]
    pub(crate) frame_version: Arc<()>,
    #[cfg(feature = "wgpu")]
    pub(crate) frame_registrations: Arc<std::sync::atomic::AtomicUsize>,
    pub(crate) frames: BTreeMap<String, Handle<nara_asset::RenderImage2d>>,
}
impl std::ops::Deref for UiResources {
    type Target = StaticUiResources;
    fn deref(&self) -> &Self::Target {
        &self.static_resources
    }
}
impl std::ops::DerefMut for UiResources {
    fn deref_mut(&mut self) -> &mut Self::Target {
        Arc::make_mut(&mut self.static_resources)
    }
}
#[derive(Debug, Default, Clone)]
pub(crate) struct StaticUiResources {
    #[cfg(feature = "wgpu")]
    pub(crate) texture_version: Arc<()>,
    #[cfg(feature = "wgpu")]
    pub(crate) material_version: Arc<()>,
    pub(crate) images: BTreeMap<String, Arc<ImageAsset>>,
    pub(crate) atlases: BTreeMap<String, FretAtlasAsset>,
    pub(crate) pages: BTreeMap<AssetProductRef, Arc<ImageAsset>>,
    pub(crate) shaders: BTreeMap<String, FretShaderAsset>,
    #[cfg(feature = "audio")]
    pub(crate) sounds: BTreeMap<String, AudioClip>,
    pub(crate) fonts: BTreeMap<String, FontFace>,
    pub(crate) icons: Vec<([u8; 16], fret_render::Icon)>,
}

#[cfg(feature = "wgpu")]
impl UiResources {
    pub(crate) fn same_static_resources(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.texture_version, &other.texture_version)
            && Arc::ptr_eq(&self.material_version, &other.material_version)
    }
    fn has_gpu_resources(&self) -> bool {
        !self.frames.is_empty()
            || !self.images.is_empty()
            || !self.atlases.is_empty()
            || !self.shaders.is_empty()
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
        validate_audio_cues(&document)?;
        let program = BundleProgram {
            image: load_fret_bundle(&document)?,
            bindings: Arc::new(document.bindings().clone()),
            internal_row_entries: Arc::from(document.internal_row_entries()),
        };
        program.validate_host_bindings()?;
        let mut resources = UiResources::default();
        for (path, bytes) in document.embedded() {
            if let Some(name) = path.as_str().strip_prefix(KIT_ROOT) {
                if name.starts_with("fonts/") {
                    resources
                        .fonts
                        .insert(name.to_owned(), FontFace::from_bytes(bytes.to_vec(), 0)?);
                }
                #[cfg(feature = "audio")]
                if is_kit_cue(name) {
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
                #[cfg(feature = "audio")]
                NpakEntryKind::Audio => {
                    let clip = context.decode_product_dependency(link.product, &AudioClipLoader)?;
                    resources.sounds.insert(cue_name(&name).to_owned(), clip);
                }
                #[cfg(not(feature = "audio"))]
                NpakEntryKind::Audio => {}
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

use crate::bundle::{KIT_ROOT, validate_audio_cues as validate_audio_cue_collisions};
#[cfg(feature = "audio")]
use crate::bundle::{cue_name, is_kit_cue};

pub(crate) fn validate_audio_cues(document: &FretDocumentAsset) -> Result<(), UiAssetError> {
    validate_audio_cue_collisions(document).map_err(|collision| UiAssetError::AudioCueCollision {
        name: collision.name,
        first: collision.first,
        second: collision.second,
    })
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
    #[error("Fret audio cue '{name}' is shared by '{first}' and '{second}'")]
    AudioCueCollision {
        name: String,
        first: String,
        second: String,
    },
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
    #[cfg(feature = "audio")]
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

#[derive(Clone)]
pub(crate) struct UiBundlePatch {
    pub(crate) program: BundleProgram,
    pub(crate) resources: Arc<UiResources>,
}

impl UiBundlePatch {
    pub(crate) fn validate<E>(
        self,
        document: &UiDocument,
        map_error: impl FnOnce(UiAssetError) -> E,
        admit: impl FnOnce(&mut UiDocument) -> Result<(), E>,
    ) -> Result<ValidatedUiBundlePatch, E> {
        // Settle controller outputs and admit GPU resources on the same detached document.
        let mut candidate = document
            .bundle_candidate(self.program.clone(), &self.resources)
            .map_err(map_error)?;
        admit(&mut candidate)?;
        Ok(ValidatedUiBundlePatch(self))
    }
}

pub(crate) struct ValidatedUiBundlePatch(UiBundlePatch);

impl ValidatedUiBundlePatch {
    /// Reconcile once against the retained tree after all candidate checks have passed.
    pub(crate) fn commit(self, document: &mut UiDocument) -> Result<(), UiAssetError> {
        document.reload_bundle(self.0.program, self.0.resources)
    }
}

pub(crate) fn install(app: &mut App) -> Result<&mut App, PluginError> {
    app.add_systems(
        CoreStage::Extract,
        patch_bundles
            .after(nara_render_core::view::RenderExtractSet::PublishSceneResources)
            .before(crate::binding::UiBindingSet),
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
            .validate(&surface.document, std::convert::identity, |_| Ok(()))
            .and_then(|validated| validated.commit(&mut surface.document))
            .err()
            .map(|error| error.to_string());
    }
}

#[cfg(all(test, feature = "wgpu", not(target_family = "wasm")))]
#[path = "../tests/unit/mounted_asset.rs"]
mod tests;

#[cfg(test)]
#[test]
fn validated_patch_builds_one_detached_candidate_and_reconciles_the_live_tree() {
    use crate::document::CANDIDATE_CONSTRUCTIONS;

    let mut document =
        UiDocument::from_fretb(include_bytes!("../tests/fixtures/panel.fretb"), "Panel").unwrap();
    let tree = document.tree().id();
    let root = document.root();
    let node = document.tree().find_by_key(root, "panel").unwrap();
    let patch = UiBundlePatch {
        program: crate::test_bundle(include_bytes!("../tests/fixtures/panel_reloaded.fretb")),
        resources: Arc::default(),
    };
    let constructions = CANDIDATE_CONSTRUCTIONS.get();
    let validated = patch
        .validate(&document, std::convert::identity, |candidate| {
            assert_ne!(candidate.tree().id(), tree);
            let panel = candidate
                .tree()
                .find_by_key(candidate.root(), "panel")
                .unwrap();
            assert_eq!(
                candidate.tree().text_content(panel).unwrap().as_str(),
                "Updated"
            );
            Ok(())
        })
        .unwrap();
    assert_eq!(document.tree().text_content(node).unwrap().as_str(), "A");
    validated.commit(&mut document).unwrap();
    assert_eq!(CANDIDATE_CONSTRUCTIONS.get() - constructions, 1);
    assert_eq!(document.tree().id(), tree);
    assert_eq!(document.tree().find_by_key(root, "panel"), Some(node));
    assert_eq!(
        document.tree().text_content(node).unwrap().as_str(),
        "Updated"
    );
}
