use super::super::geometry::{normal_vertex_layout, vertex_layout};
use super::*;

#[test]
fn cutoff_is_sanitized_before_pipeline_projection() {
    let draw = |cutoff| {
        DrawPipelineKey::new(
            (wgpu::TextureFormat::Rgba8Unorm, false, false),
            AlphaMode::Mask { cutoff },
            Projection::Clip,
            false,
        )
    };
    for (raw, expected) in [
        (-0.1, 0.0),
        (1.1, 1.0),
        (f32::NAN, 0.5),
        (f32::INFINITY, 1.0),
        (f32::NEG_INFINITY, 0.0),
        (0.25, 0.25),
        (0.75, 0.75),
    ] {
        let raster = draw(raw);
        assert_eq!(raster.alpha, AlphaMode::Mask { cutoff: expected });
        assert_eq!(cutoff(raster.alpha), expected);
        assert_eq!(PipelineAlpha::from(raster.alpha), PipelineAlpha::Mask);
    }
    assert!(draw(0.25) != draw(0.75));
    assert_eq!(vertex_layout().array_stride, 56);
    assert_eq!(normal_vertex_layout().array_stride, 92);
    for backend in [
        wgpu::Backend::Vulkan,
        wgpu::Backend::Dx12,
        wgpu::Backend::Metal,
        wgpu::Backend::BrowserWebGpu,
    ] {
        let mode = CutoffMode::for_backend(backend);
        for projection in [Projection::Clip, Projection::Mesh] {
            let layout = mode.layout(projection);
            assert_eq!(layout.array_stride, 0);
            assert_eq!(layout.step_mode, wgpu::VertexStepMode::Vertex);
            assert_eq!(mode.span(projection), 1);
        }
        assert_eq!(mode.mesh_instance(7), (0, 7..8));
    }
}

#[test]
fn gl_cutoffs_cover_both_triangles_and_rebase_indexed_instances() {
    let mode = CutoffMode::for_backend(wgpu::Backend::Gl);
    let mut values = vec![0.0; mode.span(Projection::Clip)];
    let draw = |projection, alpha| {
        DrawPipelineKey::new(
            (wgpu::TextureFormat::Rgba8Unorm, false, false),
            alpha,
            projection,
            false,
        )
    };
    assert_eq!(
        mode.push(&mut values, draw(Projection::Clip, AlphaMode::Opaque)),
        0
    );
    assert_eq!(values, [0.0; 6]);
    for projection in [
        Projection::Clip,
        Projection::Trail,
        Projection::TileUniform,
        Projection::TileImmediate,
        Projection::MultiMesh,
        Projection::Mesh,
        Projection::SkinnedMesh,
    ] {
        let indexed = matches!(projection, Projection::Mesh | Projection::SkinnedMesh);
        let layout = mode.layout(projection);
        assert_eq!(layout.array_stride, 4);
        assert_eq!(
            layout.step_mode,
            if indexed {
                wgpu::VertexStepMode::Instance
            } else {
                wgpu::VertexStepMode::Vertex
            }
        );
        let start = values.len();
        let offsets = [0.25, 0.75]
            .map(|cutoff| mode.push(&mut values, draw(projection, AlphaMode::Mask { cutoff })));
        let count = if indexed { 1 } else { 6 };
        assert_eq!(offsets, [start as u64 * 4, (start + count) as u64 * 4]);
        assert_eq!(&values[start..start + count], vec![0.25; count]);
        assert_eq!(&values[start + count..], vec![0.75; count]);
        if indexed {
            let stride = super::super::meshes::VERTEX_BUFFERS[1]
                .as_ref()
                .unwrap()
                .array_stride;
            for (index, offset) in offsets.into_iter().enumerate() {
                let (transform, instances) = mode.mesh_instance(7 + index as u32);
                assert_eq!(transform, stride * (7 + index as u64));
                assert_eq!(instances, 0..1);
                assert_eq!(
                    values[offset as usize / 4 + instances.start as usize],
                    [0.25, 0.75][index]
                );
            }
        }
    }
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn normal_coverage_replay_uses_the_flat_cutoff_without_lighting() {
    use super::super::{geometry::NormalQuadInstance, textures::SpriteTextureCache};
    use crate::sprite_render::batching::SpriteInstance;
    use nara_core::{Color, Vec2};
    use nara_render_core::image::ImageColorSpace;
    use wgpu::util::DeviceExt;

    let gpu = nara_render_host::OffscreenRunner::request_gpu(
        Some(if cfg!(target_os = "macos") {
            wgpu::Backends::METAL
        } else {
            wgpu::Backends::VULKAN
        }),
        None,
    )
    .unwrap();
    let device = gpu.device();
    let textures = SpriteTextureCache::new(device, gpu.queue());
    let texture = device.create_bind_group(&wgpu::BindGroupDescriptor {
        label: None,
        layout: &textures.layout,
        entries: &[
            wgpu::BindGroupEntry {
                binding: 0,
                resource: wgpu::BindingResource::TextureView(
                    textures.flat_normal(ImageColorSpace::Linear),
                ),
            },
            wgpu::BindGroupEntry {
                binding: 1,
                resource: wgpu::BindingResource::Sampler(
                    &device.create_sampler(&Default::default()),
                ),
            },
        ],
    });
    // Exercise the replay entry directly even when the view planner selects forward lighting.
    let format = wgpu::TextureFormat::Rgba8Unorm;
    let mut draw = DrawPipelineKey::new(
        (format, true, false),
        AlphaMode::Mask { cutoff: 0.5 },
        Projection::Clip,
        false,
    );
    draw.normal_mapped = true;
    let pipeline = create_pipeline(
        device,
        gpu.pipeline_cache(),
        PipelineKey {
            target: draw.targets().1.unwrap(),
            alpha: draw.alpha.into(),
            projection: draw.projection,
            normal_mapped: draw.normal_mapped,
            flat_lit: draw.flat_lit,
            stencil: None,
            premultiplied_texture: false,
            clip_masked: false,
            lighting_tier: LightingTier::Unlit,
            sample_count: 1,
        },
        &create_layout(device, draw.projection, &textures.layout, None, None, None),
        &create_shader(device, "nara_coverage_replay", SPRITE_QUAD_NORMAL()),
        None,
    );
    let target = device.create_texture(&wgpu::TextureDescriptor {
        label: None,
        size: wgpu::Extent3d {
            width: 2,
            height: 1,
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format,
        usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
        view_formats: &[],
        texture_binding_view_dimension: None,
    });
    let vertices = [-0.5, 0.5].map(|x| {
        NormalQuadInstance::capture(
            &SpriteInstance::axis_aligned(
                Vec2::new(x, 0.0),
                Vec2::new(0.5, 1.0),
                Color::rgba(1.0, 1.0, 1.0, 0.5),
            ),
            0,
        )
    });
    let upload = |contents: &[u8]| {
        device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
            label: None,
            contents,
            usage: wgpu::BufferUsages::VERTEX,
        })
    };
    let instances = upload(bytemuck::cast_slice(&vertices));
    let cutoffs = upload(bytemuck::cast_slice(&[0.5_f32, 0.75]));
    let mut encoder = device.create_command_encoder(&Default::default());
    let view = target.create_view(&Default::default());
    let mut pass = nara_render_core::gpu::begin_color_pass(
        &mut encoder,
        &view,
        "nara_coverage_replay",
        wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
    );
    pass.set_pipeline(&pipeline);
    pass.set_bind_group(0, &texture, &[]);
    pass.set_vertex_buffer(0, instances.slice(..));
    for i in 0..2 {
        let offset = u64::from(i) * 4;
        pass.set_vertex_buffer(1, cutoffs.slice(offset..offset + 4));
        pass.draw(0..6, i..i + 1);
    }
    drop(pass);
    gpu.queue().submit([encoder.finish()]);
    let pixels = nara_render_core::gpu::readback_rgba8(&gpu, &target).unwrap();
    assert_eq!(pixels, [0, 0, 0, 255, 0, 0, 0, 0]);
}

#[test]
fn webgpu_core_dynamic_mesh2d_vertex_budget() {
    let layouts = super::super::meshes::dynamic::LAYOUTS;
    assert_eq!(layouts[0].as_ref().unwrap().array_stride, 48);
    let attributes = layouts
        .iter()
        .flatten()
        .flat_map(|l| l.attributes)
        .map(|a| a.shader_location)
        .collect::<Vec<_>>();
    assert_eq!(attributes, (0..10).collect::<Vec<_>>());
    for mut limits in [wgpu::Limits::default(), wgpu::Limits::downlevel_defaults()] {
        use nara_render_core::gpu::PipelineRequirementsExt;
        let draw = DrawPipelineKey::new(
            (wgpu::TextureFormat::Rgba8Unorm, false, false),
            AlphaMode::Opaque,
            Projection::Dynamic(nara_render_data::DynamicBlend2d::Normal),
            true,
        );
        let req = draw.with_inputs(None, CutoffMode::Constant, |target, groups, vertices| {
            target.requirements(groups).with_vertex_layouts(vertices)
        });
        let validate = |limits: &wgpu::Limits| {
            req.check_against_device(limits, wgpu::DownlevelFlags::all(), wgpu::Features::empty())
        };
        validate(&limits).unwrap();
        limits.max_vertex_attributes = 9;
        assert!(validate(&limits).is_err());
    }
}
