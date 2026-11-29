use naga::valid::{Capabilities, ValidationFlags, Validator};

use super::*;

#[cfg(not(target_family = "wasm"))]
#[path = "ibl_render_tests.rs"]
mod render;

#[test]
fn ibl_shaders_validate_without_optional_capabilities() {
    const SAMPLE: &str = concat!(
        include_str!("ibl_sample.wgsl"),
        "\n@fragment fn sample_ibl() -> @location(0) vec4f {\n",
        "    let n = vec3f(0.0, 1.0, 0.0);\n",
        "    let specular = ibl_specular(n, n, 0.5, vec3f(0.04));\n",
        "    return vec4f(ibl_sky(n) + ibl_diffuse(n) + specular.radiance * specular.reflectance, 1.0);\n",
        "}\n",
    );
    for source in [BAKE_SHADER, SAMPLE] {
        let module = naga::front::wgsl::parse_str(source)
            .unwrap_or_else(|error| panic!("{}", error.emit_to_string(source)));
        Validator::new(ValidationFlags::all(), Capabilities::empty())
            .validate(&module)
            .unwrap_or_else(|error| panic!("{}", error.emit_to_string(source)));
    }
}

#[cfg(not(target_family = "wasm"))]
#[test]
#[ignore = "requires a native WGPU adapter"]
fn ibl_retries_an_aborted_bake_and_reuses_linear_ldr_irradiance() {
    use std::{sync::mpsc, time::Duration};

    use nara_asset::image::{ImageColorSpace, ImageExtent, ImageFormat};
    use nara_core::Mat3;
    use nara_ecs::{Entity, World};
    use nara_render_core::{
        Color, Extent2d, ExtractedView, ExtractedViews, RenderFrameSourceGeneration, RenderImage2d,
        RenderImagePacket, RenderTarget, RenderViewId, ViewDimension, ViewLoadOp, ViewMapping2d,
        ViewportRect, build_image_render_frame_packet,
        gpu::{
            GpuContext, GraphPass, RenderInput, RenderViewPass, Renderer, ViewGraph,
            WgpuNativeWorkStats,
        },
        graph::PassId,
    };

    const REJECT: &str = "test rejects the first recorded IBL bake";

    struct Probe {
        cache: IblCache,
        image: ImageAsset,
        readback: wgpu::Buffer,
        first_frame: bool,
    }

    impl RenderViewPass for Probe {
        fn begin_frame(&mut self) {
            self.cache.begin_frame();
        }

        fn abort_frame(&mut self) {
            self.cache.abort_frame();
        }

        fn plan(
            &self,
            graph: &mut ViewGraph<'_>,
            _view: &ExtractedView,
        ) -> Result<(), WgpuRenderError> {
            if self.cache.needs_bake(IblSource::Ldr(&self.image)) {
                let scratch = graph.transient("test.ibl_radiance", radiance_descriptor());
                graph.add_pass(PassId("test.ibl_bake"), 0, &[], &[scratch]);
            }
            graph.add_pass(PassId("test.ibl_readback"), 1, &[], &[]);
            Ok(())
        }

        fn record(
            &mut self,
            context: &mut RenderPassContext<'_>,
            view: &ExtractedView,
            step: u8,
            pass: GraphPass<'_>,
        ) -> Result<(), WgpuRenderError> {
            let source = IblSource::Ldr(&self.image);
            if step == 0 {
                let scratch = pass.write(0)?.texture.ok_or(WgpuRenderError::DeviceLost)?;
                return self.cache.bake(
                    context,
                    source,
                    scratch,
                    &HashMap::from([(source.key(), view.id)]),
                );
            }
            let maps = self.cache.bindings(context, Some(source))?;
            if std::mem::take(&mut self.first_frame) {
                return Err(WgpuRenderError::InvalidTarget(REJECT));
            }
            let texture = maps.maps.irradiance.texture();
            context.encoder.copy_texture_to_buffer(
                wgpu::TexelCopyTextureInfo {
                    origin: wgpu::Origin3d {
                        x: IRRADIANCE_SIZE / 2,
                        y: IRRADIANCE_SIZE / 2,
                        z: 0,
                    },
                    ..texture.as_image_copy()
                },
                wgpu::TexelCopyBufferInfo {
                    buffer: &self.readback,
                    layout: wgpu::TexelCopyBufferLayout::default(),
                },
                square(1, 1),
            );
            Ok(())
        }
    }

    let gpu = GpuContext::request(
        wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle_from_env()),
        None,
    )
    .unwrap();
    let readback = gpu.device().create_buffer(&wgpu::BufferDescriptor {
        label: Some("nara_ibl_test_readback"),
        size: 8,
        usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
        mapped_at_creation: false,
    });
    let mut renderer = Renderer::new(gpu.clone());
    renderer
        .passes_mut()
        .register_view_pass(
            ViewDimension::TwoD,
            Probe {
                cache: IblCache::default(),
                image: ImageAsset::new(
                    ImageExtent::new(2, 1),
                    ImageFormat::Rgba8,
                    ImageColorSpace::Srgb,
                    [128, 128, 255, 0].repeat(2),
                )
                .unwrap(),
                readback: readback.clone(),
                first_frame: true,
            },
        )
        .unwrap();
    let extent = Extent2d::new(8, 8).unwrap();
    let image = RenderImagePacket::new(RenderImage2d::allocate_handle().unwrap(), extent).unwrap();
    let viewport = ViewportRect::from_extent(extent).unwrap();
    let mut views = ExtractedViews::default();
    views.push(ExtractedView {
        id: RenderViewId::try_acquire().unwrap(),
        camera_entity: Entity::PLACEHOLDER,
        target: RenderTarget::Image(image.image()),
        order: 0,
        viewport,
        mapping: ViewMapping2d::orthographic(Mat3::IDENTITY, 2.0, viewport)
            .unwrap()
            .into(),
        load: ViewLoadOp::Clear(Color::BLACK),
    });
    let frame = build_image_render_frame_packet(
        RenderFrameSourceGeneration::try_acquire().unwrap(),
        1,
        &views,
        image,
    )
    .unwrap()
    .unwrap();
    let world = World::new();
    let input = RenderInput::capture(&world, frame);

    assert!(matches!(
        renderer.render_to_image(&world, &input),
        Err(WgpuRenderError::InvalidTarget(REJECT))
    ));
    let (output, retry) = renderer.render_to_image(&world, &input).unwrap();
    assert!(retry.work.created_texture_calls >= 4);
    let (send, receive) = mpsc::channel();
    readback
        .slice(..)
        .map_async(wgpu::MapMode::Read, move |result| {
            send.send(result).unwrap()
        });
    let timeout = Duration::from_secs(10);
    gpu.device()
        .poll(wgpu::PollType::Wait {
            submission_index: Some(retry.submission),
            timeout: Some(timeout),
        })
        .unwrap();
    receive.recv_timeout(timeout).unwrap().unwrap();
    let bytes = readback.slice(..).get_mapped_range().unwrap();
    // 0x32e8 is 0.216 in binary16, the linear value of sRGB byte 128.
    for (channel, expected) in bytes.chunks_exact(2).zip([0x32e8, 0x32e8, 0x3c00, 0x3c00]) {
        let actual = u16::from_le_bytes(channel.try_into().unwrap());
        assert!(
            actual.abs_diff(expected) <= 12,
            "{actual:#06x} vs {expected:#06x}"
        );
    }
    drop(bytes);
    readback.unmap();
    drop(output);

    let (_, warm) = renderer.render_to_image(&world, &input).unwrap();
    assert_eq!(warm.work, WgpuNativeWorkStats::default());
    renderer.check_errors().unwrap();
}
