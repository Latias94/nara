use fret_core::layout::ViewportMetrics;
use fret_render::{DrawCmd, Rect, UiSurface};
use nara_asset::fret::FretShaderAsset;
use nara_render_core::Extent2d;

use super::*;
use crate::overlay::tests::{readback, ui_gpu};

const ATLAS: &str = "panel.atlas.json/icon";
const SECOND_IMAGE: &str = "other.png";
const ORIGINAL_SHADER: &str = "panel.ui.wesl";
const REPLACEMENT_SHADER: &str = "replacement.ui.wesl";

// The transaction probe binds this pipeline without covering the sampled atlas pixel.
const SHADER: &str = r"
@vertex fn vs_main() -> @builtin(position) vec4f { return vec4f(0.0, 0.0, 0.0, 1.0); }
@fragment fn fs_main() -> @location(0) vec4f { return vec4f(0.0); }
";

#[test]
#[ignore = "requires a native WGPU adapter"]
fn texture_transaction_keeps_the_warm_pass_and_metadata_on_failure() {
    let context = ui_gpu();
    let device = context.device();
    let queue = context.queue();
    let mut gpu = SurfaceGpu::new(device, context.adapter()).unwrap();
    let format = wgpu::TextureFormat::Rgba8UnormSrgb;
    let target = PassTargetKey::new(format)
        .with_sample_count(1, &gpu.renderer)
        .unwrap();
    let mut doc = UiDocument::new(
        crate::parse_blueprint(
            r#"@fret(1)
        template Panel {
            sprite { width: 16px; height: 16px; atlas: "panel.atlas.json/icon" }
        }
    "#,
        )
        .unwrap(),
        "Panel",
    )
    .unwrap();
    let atlas_path = doc.data_mut().path("$asset::panel.atlas.json/icon");
    let image_path = doc.data_mut().path("$asset::other.png");
    let shader_path = doc.data_mut().path("$asset::panel.ui.wesl");
    let replacement_path = doc.data_mut().path("$asset::replacement.ui.wesl");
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
        let id = TextureId(views.len() as u32 + 1);
        let mut bindings = BTreeMap::from([(ATLAS.into(), id)]);
        if views.len() > 1 {
            bindings.insert(SECOND_IMAGE.into(), TextureId(2));
        }
        let mut staged = StagedResources {
            snapshot: Arc::new(UiResources {
                shaders: BTreeMap::from([(
                    shader.into(),
                    FretShaderAsset::from_cooked(SHADER.as_bytes()).unwrap(),
                )]),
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
    let mut list = doc.draw_list().clone();
    list.push_material(Rect::new(0.0, 0.0, 16.0, 16.0), material, &[], 1.0, 4);
    gpu.states.push(gpu.renderer.create_pass_state());
    let draw = |gpu: &mut SurfaceGpu| {
        let state = &mut gpu.states[0];
        let stats = gpu
            .renderer
            .prepare(state, queue, &list, target, surface)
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
    let (initial_work, pixels) = draw(&mut gpu);
    assert!(initial_work.instance_upload_bytes > 0);
    assert_eq!(pixels[0..4], red);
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
    assert!(matches!(
        gpu.publish_resources(&mut doc, Some(rejected), None),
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
    let (warm_work, pixels) = draw(&mut gpu);
    assert_eq!(warm_work.instance_upload_bytes, 0);
    assert_eq!(pixels[0..4], red);

    let accepted = stage(&gpu, REPLACEMENT_SHADER, vec![image_view(green)], 0.25);
    gpu.publish_resources(&mut doc, Some(accepted), None)
        .unwrap();
    assert_eq!(gpu.renderer.external_texture_count(), 1);
    assert!(gpu.renderer.material_id(ORIGINAL_SHADER).is_none());
    assert!(gpu.renderer.material_id(REPLACEMENT_SHADER).is_some());
    assert_eq!(doc.data().get(image_path), Some(&UiValue::Null));
    assert_eq!(doc.data().get(shader_path), Some(&UiValue::Null));
    assert_eq!(
        doc.data().get(atlas_path),
        Some(&UiValue::Texture(TextureId(2)))
    );
    prepare_document(&mut doc);
    assert!(doc.draw_list().commands().iter().any(|cmd| matches!(cmd,
        DrawCmd::Sprite { texture: TextureId(1), uv, .. } if uv.u0 == 0.25
    )));
}
