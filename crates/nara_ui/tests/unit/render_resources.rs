use fret_core::layout::ViewportMetrics;
use fret_render::{DrawCmd, QUAD_SHADER_PRELUDE, UiSurface};
use nara_asset::fret::FretShaderAsset;
use nara_render_core::Extent2d;

use super::*;
use crate::mounted_asset::UiBundlePatch;
use crate::overlay::tests::{readback, ui_gpu};

const ATLAS: &str = "panel.atlas.json/icon";
const SECOND_IMAGE: &str = "other.png";
const ORIGINAL_SHADER: &str = "panel.ui.wesl";
const REPLACEMENT_SHADER: &str = "replacement.ui.wesl";

const SHADER: &str = r"
@vertex fn vs_main(@builtin(vertex_index) vertex: u32, @builtin(instance_index) instance: u32) -> FretVertex {
    return fret_quad_vertex(vertex, instance, 0.0);
}
@fragment fn fs_main(input: FretVertex) -> @location(0) vec4f {
    let item = fret_instances[input.instance];
    return fret_target_color(vec4f(COLOR, 1.0) * fret_clip_coverage(input, item.clip));
}
";

fn renderer_replacement_releases_frame_registry_and_allows_reentry(
    context: &nara_render_core::gpu::GpuContext,
) {
    let budget = crate::overlay::FretBudget::for_adapter(context.adapter());
    let new_gpu = || SurfaceGpu::new(context, budget, Default::default()).unwrap();
    let mut live = new_gpu();
    let target = PassTargetKey::new(wgpu::TextureFormat::Bgra8UnormSrgb);
    let id = frame_texture_id(0).unwrap();
    let mut doc =
        UiDocument::from_fretb(include_bytes!("../fixtures/overlay_text.fretb"), "Hud").unwrap();
    for _ in 0..2 {
        let texture = context.device().create_texture(&wgpu::TextureDescriptor {
            label: None,
            size: wgpu::Extent3d {
                width: 1,
                height: 1,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Rgba8Unorm,
            usage: wgpu::TextureUsages::TEXTURE_BINDING,
            view_formats: &[],
            texture_binding_view_dimension: None,
        });
        // Only Fret owns the sentinel after registration. This also catches
        // stale descriptors retained independently of Nara's frame ID cache.
        let sentinel = Arc::new(());
        let weak = Arc::downgrade(&sentinel);
        let desc = ExternalTextureDesc::new(
            texture.create_view(&Default::default()),
            ColorTransfer::Linear,
            AlphaMode::Premultiplied,
            TextureSamplerDesc::LINEAR,
        )
        .with_owner(sentinel);
        let mut tx = live.renderer.texture_transaction();
        tx.stage(id, Some(desc)).unwrap();
        tx.commit().unwrap();
        live.resources.frames.push(FrameView {
            key: (
                context.epoch(),
                nara_render_core::gpu::GpuAllocationId::UNTRACKED,
            ),
            id,
            selected: true,
        });
        assert!(weak.upgrade().is_some());
        let staged = StagedResources {
            reset_materials: true,
            snapshot: Arc::new(UiResources::default()),
            targets: HashSet::from([target]),
            pipelines: Vec::new(),
            textures: Some(StagedTextures::default()),
            renderer: Some(new_gpu().renderer),
        };
        live.publish_resources(&mut doc, Some(staged), None)
            .unwrap();
        assert!(live.resources.frames.is_empty());
        assert!(weak.upgrade().is_none());
    }
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn texture_transaction_keeps_the_warm_pass_and_metadata_on_failure() {
    let context = ui_gpu();
    renderer_replacement_releases_frame_registry_and_allows_reentry(&context);
    let device = context.device();
    let queue = context.queue();
    let mut gpu = SurfaceGpu::new(
        &context,
        crate::overlay::FretBudget::for_adapter(context.adapter()),
        Default::default(),
    )
    .unwrap();
    let format = wgpu::TextureFormat::Rgba8UnormSrgb;
    let target = PassTargetKey::new(format)
        .with_sample_count(1, &gpu.renderer)
        .unwrap();
    let descriptor = wgpu::TextureDescriptor {
        label: None,
        size: wgpu::Extent3d {
            width: 16,
            height: 16,
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format,
        usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
        view_formats: &[],
        texture_binding_view_dimension: None,
    };
    let output = device.create_texture(&descriptor);
    let output_view = output.create_view(&Default::default());
    let image_view = |rgba: [u8; 4]| {
        let texture = device.create_texture(&wgpu::TextureDescriptor {
            usage: wgpu::TextureUsages::COPY_DST | wgpu::TextureUsages::TEXTURE_BINDING,
            ..descriptor
        });
        queue.write_texture(
            texture.as_image_copy(),
            &rgba.repeat(16 * 16),
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(16 * 4),
                rows_per_image: None,
            },
            texture.size(),
        );
        texture.create_view(&Default::default())
    };
    let stage = |gpu: &SurfaceGpu, shader: &str, views: Vec<wgpu::TextureView>, left| {
        let color = if shader == ORIGINAL_SHADER {
            "0.0, 0.0, 1.0"
        } else {
            "1.0, 1.0, 0.0"
        };
        let wgsl = format!("{QUAD_SHADER_PRELUDE}\n{}", SHADER.replace("COLOR", color));
        let id = TextureId(views.len() as u32 + 1);
        let mut bindings = BTreeMap::from([(ATLAS.into(), id)]);
        if views.len() > 1 {
            bindings.insert(SECOND_IMAGE.into(), TextureId(2));
        }
        let mut staged = StagedResources {
            reset_materials: true,
            renderer: None,
            snapshot: Arc::new(UiResources {
                static_resources: Arc::new(crate::mounted_asset::StaticUiResources {
                    shaders: BTreeMap::from([(
                        shader.into(),
                        FretShaderAsset::from_cooked(wgsl.as_bytes()).unwrap(),
                    )]),
                    ..Default::default()
                }),
                ..Default::default()
            }),
            targets: HashSet::from([target]),
            pipelines: Vec::new(),
            textures: Some(StagedTextures {
                bindings,
                views,
                regions: AtlasRegions::from([(
                    id,
                    (
                        TextureId(1),
                        AtlasRegion {
                            uv: fret_render::UvRect {
                                u0: left,
                                v0: 0.0,
                                u1: 1.0,
                                v1: 1.0,
                            },
                            source_size: [16, 16],
                            trim_offset: [0, 0],
                            visible_size: [16, 16],
                            rotated: false,
                            nine_slice: None,
                        },
                    ),
                )]),
            }),
        };
        staged.pipelines = validate_custom_pipeline(device, || {
            staged.create_pipelines(device, gpu.renderer.material_layout())
        })
        .unwrap();
        staged
    };
    let red = [255, 0, 0, 255];
    let green = [0, 255, 0, 255];
    let first = stage(
        &gpu,
        ORIGINAL_SHADER,
        vec![image_view(red), image_view(green)],
        0.0,
    );
    let original = Arc::clone(&first.snapshot);
    let mut doc = UiDocument::with_resources(
        crate::test_bundle(include_bytes!("../fixtures/material.fretb")),
        "Panel",
        Arc::clone(&original),
    )
    .unwrap();
    let atlas_path = doc.data_mut().path("$asset::panel.atlas.json/icon");
    let image_path = doc.data_mut().path("$asset::other.png");
    let shader_path = material_path(doc.data_mut(), ORIGINAL_SHADER);
    let replacement_path = material_path(doc.data_mut(), REPLACEMENT_SHADER);
    gpu.publish_resources(&mut doc, Some(first), None).unwrap();
    let material = gpu.renderer.material_id(ORIGINAL_SHADER).unwrap();
    let surface = UiSurface::Offscreen {
        width: 16.0,
        height: 16.0,
        scale_factor: 1.0,
    };
    let prepare_document = |doc: &mut UiDocument| {
        doc.prepare_surface(ViewportMetrics::new([16.0, 16.0]), surface, 0.0)
            .unwrap();
    };
    prepare_document(&mut doc);
    gpu.states.push(gpu.renderer.create_pass_state());
    let draw = |gpu: &mut SurfaceGpu, document: &UiDocument| {
        let state = &mut gpu.states[0];
        let stats = gpu
            .renderer
            .prepare(state, queue, document.draw_list(), target, surface)
            .unwrap();
        let mut encoder = device.create_command_encoder(&Default::default());
        {
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &output_view,
                    depth_slice: None,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color::BLACK),
                        store: wgpu::StoreOp::Store,
                    },
                })],
                ..Default::default()
            });
            gpu.renderer
                .render_screen(
                    state,
                    &mut fret_wgpu::UiRenderPass::new(&mut pass, [16, 16]),
                )
                .unwrap();
        }
        queue.submit([encoder.finish()]);
        let pixels = readback(&context, &output, Extent2d::new(16, 16).unwrap());
        (stats, pixels)
    };
    let material_pixel = 4 * 15;
    let (initial_work, pixels) = draw(&mut gpu, &doc);
    assert!(initial_work.instance_upload_bytes > 0);
    assert_eq!(pixels[0..4], red);
    assert_eq!(pixels[material_pixel..material_pixel + 4], [0, 0, 255, 255]);
    let draw_key = doc.draw_list().cache_key();
    let invalid = device
        .create_texture(&descriptor)
        .create_view(&Default::default());
    let rejected = stage(
        &gpu,
        REPLACEMENT_SHADER,
        vec![image_view(green), invalid],
        0.25,
    );
    let replacement = |staged: &StagedResources| UiBundlePatch {
        program: crate::test_bundle(include_bytes!("../fixtures/material_reloaded.fretb")),
        resources: Arc::clone(&staged.snapshot),
    };
    let old_contract = doc.contract_revision();
    let rejected_patch = replacement(&rejected)
        .validate(&doc, validation, |_| Ok(()))
        .unwrap();
    assert!(matches!(
        gpu.publish_resources(&mut doc, Some(rejected), Some(rejected_patch)),
        Err(WgpuRenderError::Validation(_))
    ));
    assert!(Arc::ptr_eq(
        gpu.resources.snapshot.as_ref().unwrap(),
        &original
    ));
    assert_eq!(gpu.renderer.external_texture_count(), 2);
    assert_eq!(gpu.renderer.material_id(ORIGINAL_SHADER), Some(material));
    assert_eq!(gpu.renderer.material_id(REPLACEMENT_SHADER), None);
    assert_eq!(
        doc.data().get(atlas_path),
        Some(&UiValue::Texture(TextureId(3)))
    );
    assert_eq!(
        doc.data().get(image_path),
        Some(&UiValue::Texture(TextureId(2)))
    );
    assert_eq!(
        doc.data().get(shader_path),
        Some(&UiValue::I64(i64::from(material.0)))
    );
    assert_eq!(doc.data().get(replacement_path), Some(&UiValue::Null));
    prepare_document(&mut doc);
    assert_eq!(doc.draw_list().cache_key(), draw_key);
    let (warm_work, pixels) = draw(&mut gpu, &doc);
    assert_eq!(warm_work.instance_upload_bytes, 0);
    assert_eq!(pixels[0..4], red);
    assert_eq!(pixels[material_pixel..material_pixel + 4], [0, 0, 255, 255]);

    assert_eq!(old_contract, doc.contract_revision());
    let accepted = stage(&gpu, REPLACEMENT_SHADER, vec![image_view(green)], 0.25);
    let accepted_patch = replacement(&accepted)
        .validate(&doc, validation, |_| Ok(()))
        .unwrap();
    gpu.publish_resources(&mut doc, Some(accepted), Some(accepted_patch))
        .unwrap();
    assert_ne!(old_contract, doc.contract_revision());
    assert_eq!(gpu.renderer.external_texture_count(), 1);
    assert!(gpu.renderer.material_id(ORIGINAL_SHADER).is_none());
    assert!(gpu.renderer.material_id(REPLACEMENT_SHADER).is_some());
    let atlas_path = doc.data_mut().path("$asset::panel.atlas.json/icon");
    let image_path = doc.data_mut().path("$asset::other.png");
    let shader_path = material_path(doc.data_mut(), ORIGINAL_SHADER);
    assert_eq!(doc.data().get(image_path), Some(&UiValue::Null));
    assert_eq!(doc.data().get(shader_path), Some(&UiValue::I64(0)));
    assert_eq!(
        doc.data().get(atlas_path),
        Some(&UiValue::Texture(TextureId(2)))
    );
    prepare_document(&mut doc);
    assert!(doc.draw_list().commands().iter().any(|cmd| matches!(cmd,
        DrawCmd::Sprite { texture: TextureId(1), uv, .. } if uv.u0 == 0.25
    )));
    let (_, pixels) = draw(&mut gpu, &doc);
    assert_eq!(pixels[0..4], green);
    assert_eq!(
        pixels[material_pixel..material_pixel + 4],
        [255, 255, 0, 255]
    );
}

#[test]
fn deferred_contract_commit_refreshes_projection_and_diagnostics_before_cleanup_returns() {
    use crate::binding::UiBindable;
    use crate::{Ui, UiBinding, UiBindingDiagnostics, UiBindingIssue, UiMount, UiPlugin};
    use nara_app::{App, CoreStage};
    use nara_ecs::{NonSend, Resource};
    #[derive(Resource, UiBindable)]
    struct Label {
        label: String,
    }
    let mut app = App::new();
    app.add_plugins((nara_asset::AssetPlugin, nara_input::InputPlugin, UiPlugin))
        .unwrap();
    app.insert_resource(Label {
        label: "projected".into(),
    })
    .unwrap();
    let bytes = include_bytes!("../fixtures/control_reload.fretb");
    let document = UiDocument::from_fretb(bytes, "Hud").unwrap();
    let id = UiMount::screen(document)
        .with_binding(UiBinding::resource::<Label>(""))
        .mount(&mut app)
        .unwrap();
    // Simulate renderer publication between Extract and FrameCleanup with no ECS change.
    app.add_systems(CoreStage::Render, move |host: NonSend<Ui>| {
        let mut surfaces = host.surfaces.borrow_mut();
        let surface = surfaces.get_mut(&id).unwrap();
        let previous = surface.document.contract_revision();
        let mut program = crate::test_bundle(bytes);
        Arc::make_mut(&mut program.bindings)
            .externs
            .push("label".into());
        let patch = UiBundlePatch {
            program,
            resources: Default::default(),
        };
        let validated = patch
            .validate(&surface.document, validation, |_| Ok(()))
            .unwrap();
        validated.commit(&mut surface.document).unwrap();
        let data = surface.document.data_mut();
        let path = data.find_path("label").unwrap();
        assert!(data.set(path, "pending".into()));
        surface.notify_gpu_contract(previous);
    })
    .unwrap();
    app.update_with_delta(std::time::Duration::ZERO).unwrap();
    let host = app.world().non_send::<Ui>();
    let document = host.document(id).unwrap();
    let data = document.data();
    assert_eq!(
        data.get(data.find_path("label").unwrap())
            .and_then(UiValue::as_str),
        Some("projected")
    );
    let diagnostics = app.world().resource::<UiBindingDiagnostics>();
    assert!(diagnostics.revision >= 2);
    assert!(
        !diagnostics
            .entries
            .iter()
            .any(|e| e.issue == UiBindingIssue::MissingAction || e.path == "rows")
    );
    assert!(!host.gpu_contract_changed.get());
}

#[test]
fn scene_linear_encoding_and_display_compensation_are_independent() {
    use ColorTransfer::{Linear, Srgb};
    use wgpu::TextureFormat::*;
    let coverage = crate::UiGlyphCoveragePolicy {
        hdr_white_scale: 2.75,
        ..Default::default()
    };
    let world = UiSurface::WorldSpace3D {
        width: 16.,
        height: 16.,
        pixels_per_unit: 1.,
        raster_scale: 1.,
        model_matrix: nara_core::Mat4::IDENTITY.to_cols_array_2d(),
    };
    let screen_surface = UiSurface::ScreenOverlay {
        width: 16.,
        height: 16.,
        scale_factor: 1.,
    };
    let offscreen = UiSurface::Offscreen {
        width: 16.,
        height: 16.,
        scale_factor: 1.,
    };
    for (format, screen) in [
        (Rgba16Float, Linear),
        (Rgba8Unorm, Srgb),
        (Bgra8Unorm, Srgb),
        (Rgba8UnormSrgb, Linear),
    ] {
        assert_eq!(
            output_transfers(world, format, coverage),
            (Linear, Linear, 2.75)
        );
        assert_eq!(
            output_transfers(screen_surface, format, coverage),
            (screen, Srgb, 2.75)
        );
        assert_eq!(
            output_transfers(offscreen, format, coverage),
            (Linear, Linear, 1.)
        );
        let custom = crate::UiGlyphCoveragePolicy {
            screen_display_transfer: Linear,
            world_display_transfer: Srgb,
            ..coverage
        };
        assert_eq!(
            output_transfers(world, format, custom),
            (Linear, Srgb, 2.75)
        );
        assert_eq!(
            output_transfers(screen_surface, format, custom),
            (screen, Linear, 2.75)
        );
    }
}

impl SurfaceGpu {
    pub(in crate::overlay) fn publish_test_material(
        &mut self,
        target: PassTargetKey,
    ) -> (MaterialId, Arc<UiResources>) {
        let wgsl = format!(
            "{QUAD_SHADER_PRELUDE}\n{}",
            SHADER.replace("COLOR", "0.0, 0.0, 1.0")
        );
        let snapshot = Arc::new(UiResources {
            static_resources: Arc::new(crate::mounted_asset::StaticUiResources {
                shaders: BTreeMap::from([(
                    ORIGINAL_SHADER.into(),
                    FretShaderAsset::from_cooked(wgsl.as_bytes()).unwrap(),
                )]),
                ..Default::default()
            }),
            ..Default::default()
        });
        let mut staged = StagedResources {
            reset_materials: true,
            snapshot: snapshot.clone(),
            targets: material_targets(&self.renderer, target),
            pipelines: Vec::new(),
            textures: None,
            renderer: None,
        };
        staged.pipelines = staged.create_pipelines(&self.device, self.renderer.material_layout());
        let mut doc =
            UiDocument::from_fretb(include_bytes!("../fixtures/overlay_text.fretb"), "Hud")
                .unwrap();
        self.publish_resources(&mut doc, Some(staged), None)
            .unwrap();
        (
            self.renderer.material_id(ORIGINAL_SHADER).unwrap(),
            snapshot,
        )
    }

    pub(in crate::overlay) fn assert_material_reusable(
        &mut self,
        snapshot: &Arc<UiResources>,
        target: PassTargetKey,
    ) {
        assert!(self.resources.refresh_frames(snapshot, target));
    }
}

#[cfg(any(unix, windows))]
fn noop_context() -> nara_render_core::gpu::GpuContext {
    use nara_render_core::gpu::GpuContext;
    let mut desc = wgpu::InstanceDescriptor::new_without_display_handle();
    desc.backends = wgpu::Backends::NOOP;
    desc.backend_options.noop = wgpu::NoopBackendOptions::enabled();
    desc.backend_options.noop.features = Some(wgpu::Features::empty());
    GpuContext::request(wgpu::Instance::new(desc), None).unwrap()
}

#[cfg(any(unix, windows))]
#[test]
fn replacing_renderer_preserves_colliding_material_ids() {
    let context = noop_context();
    let budget = crate::overlay::FretBudget::for_adapter(context.adapter());
    let mut gpu = SurfaceGpu::new(&context, budget, Default::default()).unwrap();
    let target = PassTargetKey::new(wgpu::TextureFormat::Rgba8UnormSrgb);
    let (old_id, original) = gpu.publish_test_material(target);
    let mut next = UiResources::default();
    next.shaders.insert(
        REPLACEMENT_SHADER.into(),
        original.shaders[ORIGINAL_SHADER].clone(),
    );
    let renderer = budget
        .create_renderer(context.device(), context.adapter())
        .unwrap();
    let mut staged = StagedResources {
        reset_materials: true,
        snapshot: Arc::new(next),
        targets: HashSet::from([target]),
        pipelines: vec![],
        textures: Some(StagedTextures::default()),
        renderer: Some(renderer),
    };
    staged.pipelines = staged.create_pipelines(
        context.device(),
        staged.renderer.as_ref().unwrap().material_layout(),
    );
    let mut doc =
        UiDocument::from_fretb(include_bytes!("../fixtures/overlay_text.fretb"), "Hud").unwrap();
    gpu.publish_resources(&mut doc, Some(staged), None).unwrap();
    assert_eq!(gpu.renderer.material_id(REPLACEMENT_SHADER), Some(old_id));
    assert!(gpu.renderer.material_id(ORIGINAL_SHADER).is_none());
}

#[cfg(any(unix, windows))]
#[test]
fn shader_only_probe_is_isolated_and_commit_retires_old_pipelines() {
    let context = noop_context();
    let budget = crate::overlay::FretBudget::for_adapter(context.adapter());
    let mut gpu = SurfaceGpu::new(&context, budget, Default::default()).unwrap();
    let target = PassTargetKey::new(wgpu::TextureFormat::Rgba8UnormSrgb);
    let (old_id, original) = gpu.publish_test_material(target);
    let mut next = (*original).clone();
    let shader = next.shaders.remove(ORIGINAL_SHADER).unwrap();
    next.shaders.insert(REPLACEMENT_SHADER.into(), shader);
    next.material_version = Arc::new(());
    let mut staged = StagedResources {
        reset_materials: true,
        snapshot: Arc::new(next),
        targets: material_targets(&gpu.renderer, target),
        pipelines: vec![],
        textures: None,
        renderer: None,
    };
    staged.pipelines = staged.create_pipelines(context.device(), gpu.renderer.material_layout());
    let mut doc =
        UiDocument::from_fretb(include_bytes!("../fixtures/overlay_text.fretb"), "Hud").unwrap();
    let mut candidate = doc.detached().unwrap();
    let old = material_path(candidate.data_mut(), ORIGINAL_SHADER);
    let new = material_path(candidate.data_mut(), REPLACEMENT_SHADER);
    let probe_id = {
        let probe = gpu
            .resources
            .probe_materials(
                &mut gpu.renderer,
                &mut candidate,
                &staged.pipelines,
                staged.reset_materials,
            )
            .unwrap();
        let id = probe.ids[REPLACEMENT_SHADER];
        assert_ne!(id, old_id);
        assert_eq!(candidate.data().get(old), Some(&UiValue::I64(0)));
        assert_eq!(
            candidate.data().get(new),
            Some(&UiValue::I64(i64::from(id.0)))
        );
        assert_eq!(probe.renderer.material_id(ORIGINAL_SHADER), Some(old_id));
        id
    };
    // Dropping a rejected probe must leave only the live material registered.
    assert!(!gpu.renderer.unregister_material(probe_id));
    assert_eq!(gpu.renderer.material_id(REPLACEMENT_SHADER), None);
    assert_eq!(gpu.renderer.material_id(ORIGINAL_SHADER), Some(old_id));
    gpu.publish_resources(&mut doc, Some(staged), None).unwrap();
    assert_eq!(gpu.renderer.material_id(ORIGINAL_SHADER), None);
    assert!(!gpu.renderer.unregister_material(old_id));
    let current = gpu.renderer.material_id(REPLACEMENT_SHADER).unwrap();
    assert_eq!(gpu.resources.material_ids[REPLACEMENT_SHADER].0, current);
    // Removing the last shader is a revision even though no pipelines were compiled.
    let empty = StagedResources {
        reset_materials: true,
        snapshot: Arc::new(UiResources::default()),
        targets: HashSet::from([target]),
        pipelines: vec![],
        textures: None,
        renderer: None,
    };
    let mut candidate = doc.detached().unwrap();
    let path = material_path(candidate.data_mut(), REPLACEMENT_SHADER);
    drop(
        gpu.resources
            .probe_materials(&mut gpu.renderer, &mut candidate, &[], true)
            .unwrap(),
    );
    assert_eq!(candidate.data().get(path), Some(&UiValue::I64(0)));
    gpu.publish_resources(&mut doc, Some(empty), None).unwrap();
    assert!(gpu.resources.material_ids.is_empty());
    assert!(gpu.renderer.material_id(REPLACEMENT_SHADER).is_none());
}
