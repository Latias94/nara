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
    let panel = WorldUiMount::from_document(handle, Vec2::ONE, Extent2d::new(100, 100).unwrap());
    let first = world.spawn(panel.clone()).id();
    let second = world.spawn(panel).id();
    app.update_with_delta(Duration::ZERO).unwrap();
    assert!(app.world().non_send::<Ui>().world_ui_id(first).is_none());

    let path = AssetSourcePath::new("panel.fret").unwrap();
    let asset = |text: &str| {
        let source = format!(
            r#"@fret(1)

export component Terminal() {{
    button(key: "power", label: "{text}")
}}"#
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

export component Hud() {{
    text("{text}", color: #ffffff, w: 112px, h: 32px)
}}"#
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
