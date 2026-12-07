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

/// A cooked Fret document and its linked resources. Load it by product reference with
/// [`nara_asset::load_asset_product_sync`] after installing [`crate::UiPlugin`].
#[derive(Debug)]
pub struct UiDocumentAsset {
    document: FretDocumentAsset,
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
        Ok(UiDocumentAsset {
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
    #[error("the Fret bundle requires an explicit template name")]
    TemplateRequired,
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
    let blueprint = load_fret_blueprint(&bundle.document)?;
    let default_template;
    let template = if let Some(template) = template {
        template
    } else {
        let manifest = blueprint.extract_manifest()?;
        let [entry] = manifest.templates.as_slice() else {
            return Err(UiAssetError::TemplateRequired);
        };
        default_template = entry.name.clone();
        &default_template
    };
    let mut document = UiDocument::new(blueprint, template)?;
    document.replace_resources(Arc::clone(&bundle.resources));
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
    pub(crate) blueprint: UiBlueprint,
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
mod tests {
    use std::task::{Context, Poll, Waker};

    use nara_asset::{
        AssetServer, AssetSourcePath,
        image::{ImageColorSpace, ImageExtent, ImageFormat},
    };
    use nara_ecs::Schedule;
    use nara_render_core::{
        Extent2d, ExtractedViews, RenderFrameBuilder, RenderFrameSourceGeneration, RenderTarget,
        gpu::{GpuContext, GpuDeviceErrors, RenderTargetView, Renderer, wgpu},
    };
    use nara_window::{Window, WindowResolution};

    use super::*;

    struct DeviceErrors;

    impl GpuDeviceErrors for DeviceErrors {
        fn observe_error(&self, _: &mut u64) -> Option<String> {
            None
        }
        fn on_device_lost(&self, _: &Arc<dyn Fn() + Send + Sync>) {}
    }

    #[test]
    fn asset_backed_panels_mount_when_resident_and_own_independent_documents() {
        use std::time::Duration;

        use nara_asset::{AssetPlugin, allocate_anonymous_handle};
        use nara_core::Vec2;
        use nara_input::InputPlugin;

        use crate::{UiPlugin, WorldUiMount};

        let mut app = App::new();
        app.add_plugins((AssetPlugin, InputPlugin, UiPlugin))
            .unwrap();
        let handle = allocate_anonymous_handle::<UiDocumentAsset>().unwrap();
        let world = app.world_mut().unwrap();
        let panel =
            WorldUiMount::from_document(handle, Vec2::ONE, Extent2d::new(100, 100).unwrap());
        let first = world.spawn(panel.clone()).id();
        let second = world.spawn(panel).id();
        app.update_with_delta(Duration::ZERO).unwrap();
        assert!(app.world().non_send::<Ui>().world_ui_id(first).is_none());

        let path = AssetSourcePath::new("panel.fret").unwrap();
        let asset = |text: &str| {
            let source = format!(
                r#"@fret(1)
template Terminal {{ button {{ key: "power"; label: "{text}" }} }}"#
            );
            UiDocumentAsset {
                document: FretDocumentAsset::new(
                    path.clone(),
                    BTreeMap::from([(path.clone(), Arc::from(source.into_bytes()))]),
                    BTreeMap::new(),
                )
                .unwrap(),
                resources: Arc::default(),
            }
        };
        app.world_mut()
            .unwrap()
            .resource_mut::<Assets<UiDocumentAsset>>()
            .insert(handle, asset("Ready"));
        app.update_with_delta(Duration::ZERO).unwrap();
        let ui = app.world().non_send::<Ui>();
        let a = ui.world_ui_id(first).unwrap();
        let b = ui.world_ui_id(second).unwrap();
        assert_ne!(a, b);
        let tree = ui.document(a).unwrap().tree().id();
        assert_ne!(tree, ui.document(b).unwrap().tree().id());

        app.world_mut()
            .unwrap()
            .resource_mut::<Assets<UiDocumentAsset>>()
            .insert(handle, asset("Reloaded"));
        app.update_with_delta(Duration::ZERO).unwrap();
        let ui = app.world().non_send::<Ui>();
        assert_eq!(ui.world_ui_id(first), Some(a));
        assert_eq!(ui.document(a).unwrap().tree().id(), tree);
        assert!(ui.reload_error(a).is_none());

        app.world_mut().unwrap().despawn(first);
        app.update_with_delta(Duration::ZERO).unwrap();
        let ui = app.world().non_send::<Ui>();
        assert!(ui.document(a).is_none());
        assert!(ui.document(b).is_some());
    }

    fn complete<T>(future: impl Future<Output = T>) -> T {
        let mut future = std::pin::pin!(future);
        let mut context = Context::from_waker(Waker::noop());
        loop {
            match future.as_mut().poll(&mut context) {
                Poll::Ready(result) => return result,
                Poll::Pending => std::thread::yield_now(),
            }
        }
    }

    #[test]
    #[ignore = "requires a native WGPU adapter"]
    fn one_bundle_revision_remains_pending_until_all_image_strips_are_ready() {
        let instance =
            wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle_from_env());
        let adapter = complete(instance.request_adapter(&Default::default())).unwrap();
        let (device, queue) = complete(adapter.request_device(&wgpu::DeviceDescriptor {
            required_features: fret_wgpu::WgpuUiRenderer::required_features(),
            required_limits: wgpu::Limits {
                max_texture_dimension_2d: 4096,
                ..fret_wgpu::WgpuUiRenderer::required_limits()
            },
            ..Default::default()
        }))
        .unwrap();
        let gpu = GpuContext::from_shared(instance, adapter, device, queue, Arc::new(DeviceErrors));
        assert!(
            !gpu.device()
                .features()
                .contains(wgpu::Features::TEXTURE_COMPRESSION_BC)
        );

        let mut world = World::new();
        let window = Window {
            resolution: WindowResolution::new(128, 64),
            ..Default::default()
        };
        let extent = Extent2d::new(128, 64).unwrap();
        let format = wgpu::TextureFormat::Rgba8UnormSrgb;
        let output = gpu.device().create_texture(&wgpu::TextureDescriptor {
            label: None,
            size: wgpu::Extent3d {
                width: 128,
                height: 64,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
            view_formats: &[],
        });
        let view = output.create_view(&Default::default());
        let attachments = [(
            window.id,
            RenderTargetView {
                view: &view,
                format,
                extent,
            },
        )];
        let source = RenderFrameSourceGeneration::try_acquire().unwrap();
        let views = ExtractedViews::default();
        let bundle = |text: &str, resources| {
            let source = format!(
                r#"@fret(1)
template Hud {{ text("{text}") {{ color: #ffffff; width: 112px; height: 32px }} }}"#
            );
            let path = AssetSourcePath::new("hud.fret").unwrap();
            UiDocumentAsset {
                document: FretDocumentAsset::new(
                    path.clone(),
                    BTreeMap::from([(path, Arc::from(source.into_bytes()))]),
                    BTreeMap::new(),
                )
                .unwrap(),
                resources: Arc::new(resources),
            }
        };
        let initial = bundle("A", UiResources::default());
        let doc = UiDocument::new(load_fret_blueprint(&initial.document).unwrap(), "Hud").unwrap();
        let mut assets = Assets::default();
        let handle = assets.add(&mut AssetServer::new(), initial).unwrap();
        let mut ui = Ui::default();
        let id = ui.mount(
            doc,
            UiSurfaceMode::ScreenOverlay {
                target: RenderTarget::PrimaryWindow,
            },
        );
        ui.surfaces.borrow_mut().get_mut(&id).unwrap().asset = Some(MountedAsset {
            handle,
            observed: assets.slot_revision(handle),
        });
        let mut renderer = Renderer::new(gpu.clone());
        ui.install_overlays(renderer.passes_mut()).unwrap();
        world.insert_non_send(ui);
        world.insert_resource(AssetStates::default());
        world.insert_resource(assets);
        let mut extract = Schedule::default();
        extract.add_systems(patch_bundles);

        let mut render = |world: &World, index| {
            let mut frame = RenderFrameBuilder::new(source, index, &views);
            frame.primary_window(Some(window.id));
            frame.add_window(&window, true);
            let frame = frame.build().unwrap();
            let output = renderer.render_frame(world, &frame, &attachments).unwrap();
            assert!(output.report.includes_target(frame.packets()[0].target()));
            assert!(world.non_send::<Ui>().work(id).unwrap().draw_calls > 0);
            gpu.device()
                .poll(wgpu::PollType::wait_indefinitely())
                .unwrap();
            renderer.check_errors().unwrap();
        };
        render(&world, 1);
        let pixels = ImageAsset::new(
            ImageExtent::new(4096, 3072),
            ImageFormat::Bc4,
            ImageColorSpace::Linear,
            vec![64; 4096 * 3072 / 2],
        )
        .unwrap();
        world.resource_mut::<Assets<UiDocumentAsset>>().insert(
            handle,
            bundle(
                "Updated",
                UiResources {
                    images: BTreeMap::from([("ui.png".to_owned(), Arc::new(pixels))]),
                    ..Default::default()
                },
            ),
        );
        for index in 2..=5 {
            extract.run(&mut world);
            render(&world, index);
            let ui = world.non_send::<Ui>();
            let surfaces = ui.surfaces.borrow();
            let surface = &surfaces[&id];
            assert_eq!(
                surface.pending_patch.is_some(),
                index < 4,
                "frame {index}, reload error {:?}",
                surface.reload_error
            );
            assert!(surface.reload_error.is_none());
            assert_eq!(ui.work(id).unwrap().glyphs, if index < 4 { 1 } else { 7 });
            if index == 5 {
                assert_eq!(ui.work(id).unwrap().instance_upload_bytes, 0);
            }
        }
    }
}
