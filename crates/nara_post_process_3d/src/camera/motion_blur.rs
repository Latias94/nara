use super::*;

/// Gathers shutter-weighted motion before tone mapping. The labels are depth and velocity.
pub struct MotionBlurPass(CameraPostAdapter<MotionBlurSettings, 2>);
delegate_camera_post_pass!(MotionBlurPass);
impl MotionBlurPass {
    #[must_use]
    pub const fn new(labels: [&'static str; 2]) -> Self {
        Self(CameraPostAdapter::build(
            labels,
            None,
            Kernel::MotionBlur,
            (),
        ))
    }
}

struct TileLayout {
    size: u32,
    horizontal: Extent2d,
    extent: Extent2d,
}
impl TileLayout {
    fn new(viewport: Extent2d, radius: f32) -> Self {
        let size = (bounded(radius, 0., 64.).ceil() as u32).max(16);
        let tiles_w = viewport.width.div_ceil(size);
        let tiles_h = viewport.height.div_ceil(size);
        Self {
            size,
            horizontal: Extent2d {
                width: tiles_w,
                height: viewport.height,
            },
            extent: Extent2d {
                width: tiles_w,
                height: tiles_h,
            },
        }
    }
}
impl CameraEffect<MotionBlurSettings> for CameraPostAdapter<MotionBlurSettings, 2> {
    type Settings = MotionBlurSettings;
    const KIND: Kernel = Kernel::MotionBlur;
    const LABEL: &'static str = "3d.motion_blur";
    fn capture(_: &World, settings: MotionBlurSettings) -> MotionBlurSettings {
        settings
    }
    const DEMANDS: &'static [&'static str] = &[MOTION_VECTORS_DEMAND];
    fn active(settings: &MotionBlurSettings) -> bool {
        settings.enabled
            && bounded(settings.shutter_scale, 0., 4.) > 0.
            && bounded(settings.max_blur_px, 0., 64.) >= 0.5
    }
    fn scratch(
        &self,
        settings: MotionBlurSettings,
        extent: Extent2d,
        _: &GpuContext,
    ) -> Option<Plan> {
        let layout = TileLayout::new(extent, settings.max_blur_px);
        Some(vec![
            PooledTextureDescriptor::target(layout.horizontal, wgpu::TextureFormat::Rg16Float),
            PooledTextureDescriptor::target(layout.extent, wgpu::TextureFormat::Rg16Float),
        ])
    }
    fn record_view(
        &mut self,
        context: &mut RenderPassContext<'_>,
        graph: GraphPass<'_>,
        _id: RenderViewId,
        settings: MotionBlurSettings,
        view: ViewFrameContext3d,
    ) -> Result<(), WgpuRenderError> {
        let shutter = bounded(settings.shutter_scale, 0.0, 4.0);
        let radius = bounded(settings.max_blur_px, 0.0, 64.0);
        let reset = view.temporal.reset_geometry || shutter == 0.0 || radius < 0.5;
        let [dx, dy] = crate::geometry_jitter(context, &view);
        let layout = TileLayout::new(view.viewport.extent(), radius);
        let mut uniform = CameraUniform::new(
            view,
            [
                if reset { 0.0 } else { shutter },
                radius,
                settings.sample_count.clamp(2, 32) as f32,
                bounded(settings.velocity_threshold, 0.0, 64.0),
            ],
            [layout.size as f32, dx, dy, 0.0],
        );
        uniform.map_geometry(context, &view)?;
        let scene = CameraTexture::from(graph.read(0)?);
        let depth = CameraTexture::from(graph.read(1)?);
        let velocity = CameraTexture::from(graph.read(2)?);
        let tiles_h = CameraTexture::from(graph.write(1)?);
        let tiles = CameraTexture::from(graph.write(2)?);
        let mut kernel = self.kernel.upload(context, &uniform)?;
        if reset {
            // Write every viewport pixel on a camera cut, without a tile pass.
            kernel.draw(
                context,
                (
                    graph.write(0)?.target.view,
                    uniform.scissor(),
                    crate::Coverage::for_target(view.viewport, view.attachment_extent),
                ),
                [scene, depth, velocity, scene, scene],
            );
            return Ok(());
        }
        kernel.draw_motion_tiles(
            context,
            false,
            (
                tiles_h.view,
                [0, 0, layout.horizontal.width, layout.horizontal.height],
                crate::Coverage::Full,
            ),
            [scene, depth, velocity, scene, scene],
        );
        kernel.draw_motion_tiles(
            context,
            true,
            (
                tiles.view,
                [0, 0, layout.extent.width, layout.extent.height],
                crate::Coverage::Full,
            ),
            [scene, depth, velocity, tiles_h, scene],
        );
        kernel.draw(
            context,
            (
                graph.write(0)?.target.view,
                uniform.scissor(),
                crate::Coverage::for_target(view.viewport, view.attachment_extent),
            ),
            [scene, depth, velocity, tiles, scene],
        );
        Ok(())
    }
}

#[test]
fn tile_layout_rounds_up_using_local_extent_and_bounded_radius() {
    let viewport = ViewportRect::new(3200, 1600, 320, 180).unwrap();
    for (radius, size, w, h) in [
        (0.5, 16, 20, 12),
        (16.1, 17, 19, 11),
        (64., 64, 5, 3),
        (128., 64, 5, 3),
    ] {
        let layout = TileLayout::new(viewport.extent(), radius);
        assert_eq!(layout.size, size);
        assert_eq!(layout.horizontal, Extent2d::new(w, 180).unwrap());
        assert_eq!(layout.extent, Extent2d::new(w, h).unwrap());
    }
}

#[cfg(test)]
mod separable_tile_parity_tests {
    use super::*;

    fn screen_motion_cpu(
        raw: [f32; 2],
        viewport_size: [f32; 2],
        shutter: f32,
        max_blur_px: f32,
        threshold: f32,
    ) -> [f32; 2] {
        if !raw[0].is_finite() || !raw[1].is_finite() {
            return [0.0, 0.0];
        }
        let vx = raw[0] * viewport_size[0] * shutter;
        let vy = raw[1] * viewport_size[1] * shutter;
        if !vx.is_finite() || !vy.is_finite() {
            return [0.0, 0.0];
        }
        let speed = (vx * vx + vy * vy).sqrt();
        if !speed.is_finite() || speed < threshold.max(1e-5) {
            return [0.0, 0.0];
        }
        let scale = (max_blur_px / speed).min(1.0);
        [vx * scale, vy * scale]
    }

    fn dot2(v: [f32; 2]) -> f32 {
        v[0] * v[0] + v[1] * v[1]
    }

    #[test]
    fn separable_hv_tile_reduction_matches_2d_reduction_with_odd_inset_and_nonfinite_velocities() {
        let alloc_w = 200_u32;
        let alloc_h = 140_u32;
        let viewport = ViewportRect::new(37, 29, 137, 89).unwrap();
        let max_blur_px = 64.0_f32;
        let shutter = 1.0_f32;
        let threshold = 0.25_f32;
        let layout = TileLayout::new(viewport.extent(), max_blur_px);
        assert_eq!(layout.size, 64);
        assert_eq!(layout.horizontal, Extent2d::new(3, 89).unwrap());
        assert_eq!(layout.extent, Extent2d::new(3, 2).unwrap());

        // Populate full attachment with poison values outside the active viewport and
        // NaN/Inf/finite velocity spikes inside interior and odd-tail tiles.
        let mut velocity = vec![[10.0_f32, 10.0_f32]; (alloc_w * alloc_h) as usize];
        let mut set = |x: u32, y: u32, v: [f32; 2]| {
            velocity[(y * alloc_w + x) as usize] = v;
        };
        for y in 0..viewport.physical_height {
            for x in 0..viewport.physical_width {
                set(viewport.physical_x + x, viewport.physical_y + y, [0.0, 0.0]);
            }
        }
        // Inject NaN, +Inf, -Inf, sub-threshold, and known winners across all 3x2 tiles.
        set(
            viewport.physical_x + 5,
            viewport.physical_y + 7,
            [f32::NAN, 0.5],
        );
        set(
            viewport.physical_x + 10,
            viewport.physical_y + 11,
            [f32::INFINITY, -0.25],
        );
        set(
            viewport.physical_x + 12,
            viewport.physical_y + 13,
            [0.0, f32::NEG_INFINITY],
        );
        set(
            viewport.physical_x + 63,
            viewport.physical_y + 63,
            [0.125, -0.25],
        );
        // Odd right tail column (x = 136 -> tile 2) and odd bottom tail row (y = 88 -> tile 1).
        set(
            viewport.physical_x + 136,
            viewport.physical_y,
            [f32::NAN, f32::INFINITY],
        );
        set(
            viewport.physical_x + 136,
            viewport.physical_y + 40,
            [-0.5, 0.25],
        );
        set(
            viewport.physical_x + 136,
            viewport.physical_y + 88,
            [0.75, -0.75],
        );
        set(
            viewport.physical_x + 70,
            viewport.physical_y + 88,
            [0.0, 0.5],
        );
        set(
            viewport.physical_x + 2,
            viewport.physical_y + 80,
            [0.001, 0.001],
        ); // below threshold
        set(
            viewport.physical_x + 3,
            viewport.physical_y + 80,
            [0.25, 0.0],
        );

        let vp_size = [
            viewport.physical_width as f32,
            viewport.physical_height as f32,
        ];
        let sample = |x: u32, y: u32| {
            let raw = velocity
                [((viewport.physical_y + y) * alloc_w + (viewport.physical_x + x)) as usize];
            screen_motion_cpu(raw, vp_size, shutter, max_blur_px, threshold)
        };

        // Reference monolithic 2D reduction.
        let mut ref_tiles =
            vec![[0.0_f32; 2]; (layout.extent.width * layout.extent.height) as usize];
        for ty in 0..layout.extent.height {
            let y0 = ty * layout.size;
            let y1 = (y0 + layout.size).min(viewport.physical_height);
            for tx in 0..layout.extent.width {
                let x0 = tx * layout.size;
                let x1 = (x0 + layout.size).min(viewport.physical_width);
                let mut fastest = [0.0_f32; 2];
                for y in y0..y1 {
                    for x in x0..x1 {
                        let v = sample(x, y);
                        if dot2(v) > dot2(fastest) {
                            fastest = v;
                        }
                    }
                }
                ref_tiles[(ty * layout.extent.width + tx) as usize] = fastest;
            }
        }

        // Separable Pass 1: horizontal reduction (tiles_w x active_height).
        let mut horiz =
            vec![[0.0_f32; 2]; (layout.horizontal.width * layout.horizontal.height) as usize];
        for y in 0..viewport.physical_height {
            for tx in 0..layout.horizontal.width {
                let x0 = tx * layout.size;
                let x1 = (x0 + layout.size).min(viewport.physical_width);
                let mut fastest = [0.0_f32; 2];
                for x in x0..x1 {
                    let v = sample(x, y);
                    if dot2(v) > dot2(fastest) {
                        fastest = v;
                    }
                }
                horiz[(y * layout.horizontal.width + tx) as usize] = fastest;
            }
        }

        // Separable Pass 2: vertical reduction (tiles_w x tiles_h).
        let mut sep_tiles =
            vec![[0.0_f32; 2]; (layout.extent.width * layout.extent.height) as usize];
        for ty in 0..layout.extent.height {
            let y0 = ty * layout.size;
            let y1 = (y0 + layout.size).min(viewport.physical_height);
            for tx in 0..layout.extent.width {
                let mut fastest = [0.0_f32; 2];
                for y in y0..y1 {
                    let v = horiz[(y * layout.horizontal.width + tx) as usize];
                    if !v[0].is_finite() || !v[1].is_finite() {
                        continue;
                    }
                    if dot2(v) > dot2(fastest) {
                        fastest = v;
                    }
                }
                sep_tiles[(ty * layout.extent.width + tx) as usize] = fastest;
            }
        }

        for ty in 0..layout.extent.height {
            for tx in 0..layout.extent.width {
                let idx = (ty * layout.extent.width + tx) as usize;
                let r = ref_tiles[idx];
                let s = sep_tiles[idx];
                assert!(
                    s[0].is_finite() && s[1].is_finite(),
                    "tile ({tx},{ty}) non-finite {s:?}"
                );
                assert_eq!(
                    [s[0].to_bits(), s[1].to_bits()],
                    [r[0].to_bits(), r[1].to_bits()],
                    "tile ({tx},{ty}) mismatch: separable={s:?} vs reference={r:?}"
                );
            }
        }
        // Verify odd corner tile (2, 1) captured the clamped max_blur_px = 64.0 magnitude.
        let corner = sep_tiles[(layout.extent.width + 2) as usize];
        let corner_speed = dot2(corner).sqrt();
        assert!(
            (corner_speed - max_blur_px).abs() < 1e-4,
            "corner={corner:?}"
        );
        // Verify tile (1, 0) had zero velocity (outside poison never leaked in).
        assert_eq!(sep_tiles[1], [0.0, 0.0]);
    }
}

#[cfg(all(test, not(target_family = "wasm")))]
mod gpu_native {
    use super::*;
    use nara_render_core::{ImageRegion, gpu::*};
    use wgpu::{
        BindingResource::{Sampler, TextureView},
        TextureFormat as F, TextureUsages as U,
        util::DeviceExt,
    };

    fn f32_to_f16_bits(v: f32) -> u16 {
        let bits = v.to_bits();
        let sign = ((bits >> 16) & 0x8000) as u16;
        let exp = ((bits >> 23) & 0xff) as i32;
        let mant = bits & 0x007f_ffff;
        if exp == 0xff {
            return if mant != 0 {
                sign | 0x7e00
            } else {
                sign | 0x7c00
            };
        }
        let unbiased = exp - 127 + 15;
        if unbiased >= 31 {
            return sign | 0x7c00;
        }
        if unbiased <= 0 {
            if unbiased < -10 {
                return sign;
            }
            let shifted = (mant | 0x0080_0000) >> (1 - unbiased + 13);
            return sign | (shifted as u16);
        }
        sign | ((unbiased as u16) << 10) | ((mant >> 13) as u16)
    }

    fn f16_bits_to_f32(bits: u16) -> f32 {
        let sign = u32::from(bits & 0x8000) << 16;
        let exp = (bits >> 10) & 0x1f;
        let mant = u32::from(bits & 0x03ff);
        if exp == 0 {
            if mant == 0 {
                return f32::from_bits(sign);
            }
            let mut m = mant;
            let mut e = -14_i32;
            while (m & 0x0400) == 0 {
                m <<= 1;
                e -= 1;
            }
            let f_exp = ((e + 127) as u32) << 23;
            let f_mant = (m & 0x03ff) << 13;
            return f32::from_bits(sign | f_exp | f_mant);
        }
        if exp == 31 {
            let f_mant = if mant != 0 {
                mant << 13 | 0x0040_0000
            } else {
                0
            };
            return f32::from_bits(sign | 0x7f80_0000 | f_mant);
        }
        let f_exp = (u32::from(exp) + (127 - 15)) << 23;
        f32::from_bits(sign | f_exp | (mant << 13))
    }

    #[test]
    #[ignore = "requires a native WebGPU adapter"]
    fn separable_motion_tiles_gpu_handles_odd_inset_max_radius_and_nonfinite_velocity() {
        let gpu = GpuContext::request(
            wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle_from_env()),
            None,
        )
        .unwrap();
        let device = gpu.device();
        let alloc_w = 200_u32;
        let alloc_h = 140_u32;
        let viewport = ViewportRect::new(37, 29, 137, 89).unwrap();
        let max_blur_px = 64.0_f32;
        let layout = TileLayout::new(viewport.extent(), max_blur_px);
        assert_eq!(layout.size, 64);
        assert_eq!(layout.horizontal, Extent2d::new(3, 89).unwrap());
        assert_eq!(layout.extent, Extent2d::new(3, 2).unwrap());

        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("motion_tiles_separable_test"),
            source: wgpu::ShaderSource::Wgsl(crate::builtin::CAMERA_POST().into()),
        });
        let bgl = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("motion_tiles_bgl"),
            entries: &[
                wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Uniform,
                        has_dynamic_offset: false,
                        min_binding_size: wgpu::BufferSize::new(size_of::<CameraUniform>() as u64),
                    },
                    count: None,
                },
                texture_layout_entry(1),
                sampler_layout_entry(2),
                wgpu::BindGroupLayoutEntry {
                    binding: 3,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Depth,
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                },
                texture_layout_entry(4),
                texture_layout_entry(5),
                texture_layout_entry(6),
            ],
        });
        let pl = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("motion_tiles_pl"),
            bind_group_layouts: &[Some(&bgl)],
            immediate_size: 0,
        });
        let make_pipeline = |entry| {
            RasterPipeline {
                vertex: (&shader, "vs_main"),
                layout: Some(&pl),
                ..RasterPipeline::fullscreen(entry, &shader, entry, &[Some(F::Rg16Float.into())])
            }
            .create(device)
        };
        let pipe_h = make_pipeline("fs_motion_tiles_h");
        let pipe_v = make_pipeline("fs_motion_tiles_v");

        let make_tex = |w, h, format, usage| {
            device.create_texture(&wgpu::TextureDescriptor {
                label: Some("motion_tiles_tex"),
                size: wgpu::Extent3d {
                    width: w,
                    height: h,
                    depth_or_array_layers: 1,
                },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format,
                usage,
                view_formats: &[],
                texture_binding_view_dimension: None,
            })
        };
        let dummy_scene =
            make_tex(1, 1, F::Rgba16Float, U::TEXTURE_BINDING).create_view(&Default::default());
        let dummy_depth =
            make_tex(1, 1, F::Depth32Float, U::TEXTURE_BINDING).create_view(&Default::default());
        let velocity_tex = make_tex(
            alloc_w,
            alloc_h,
            F::Rg16Float,
            U::TEXTURE_BINDING | U::COPY_DST,
        );
        let tiles_h_tex = make_tex(
            layout.horizontal.width,
            layout.horizontal.height,
            F::Rg16Float,
            U::RENDER_ATTACHMENT | U::TEXTURE_BINDING,
        );
        let tiles_v_tex = make_tex(
            layout.extent.width,
            layout.extent.height,
            F::Rg16Float,
            U::RENDER_ATTACHMENT | U::COPY_SRC,
        );

        // Poison outside viewport + NaN/+Inf/-Inf + finite spikes inside viewport.
        let mut raw_vel = vec![[10.0_f32, 10.0_f32]; (alloc_w * alloc_h) as usize];
        for y in 0..viewport.physical_height {
            for x in 0..viewport.physical_width {
                raw_vel
                    [((viewport.physical_y + y) * alloc_w + (viewport.physical_x + x)) as usize] =
                    [0.0, 0.0];
            }
        }
        let mut put = |vx: u32, vy: u32, val: [f32; 2]| {
            let idx = ((viewport.physical_y + vy) * alloc_w + (viewport.physical_x + vx)) as usize;
            raw_vel[idx] = val;
        };
        put(4, 5, [f32::NAN, 0.25]);
        put(8, 9, [f32::INFINITY, -0.5]);
        put(12, 13, [0.0, f32::NEG_INFINITY]);
        // Exact dyadic screen velocities: raw * (137, 89) -> e.g. tile (0,0) = (16, 0).
        put(63, 63, [16.0 / 137.0, 0.0]);
        // Odd right tail x = 136, y = 20 -> tile (2, 0).
        put(136, 0, [f32::NAN, f32::INFINITY]);
        put(136, 20, [0.0, -32.0 / 89.0]);
        // Odd corner x = 136, y = 88 -> tile (2, 1) exceeds max_blur_px=64 -> clamps to (-64, 0).
        put(136, 88, [-1.0, 0.0]);
        // Tile (0, 1) with NaN + finite spike (0, 24).
        put(1, 88, [f32::NAN, f32::NEG_INFINITY]);
        put(20, 88, [0.0, 24.0 / 89.0]);

        let bytes: Vec<u8> = raw_vel
            .iter()
            .flat_map(|&[x, y]| {
                let bx = f32_to_f16_bits(x).to_le_bytes();
                let by = f32_to_f16_bits(y).to_le_bytes();
                [bx[0], bx[1], by[0], by[1]]
            })
            .collect();
        gpu.queue().write_texture(
            velocity_tex.as_image_copy(),
            &bytes,
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(alloc_w * 4),
                rows_per_image: Some(alloc_h),
            },
            wgpu::Extent3d {
                width: alloc_w,
                height: alloc_h,
                depth_or_array_layers: 1,
            },
        );

        let geometry = ImageRegion::new(viewport, Extent2d::new(alloc_w, alloc_h).unwrap())
            .unwrap()
            .try_into()
            .unwrap();
        let uniform = CameraUniform::for_test_viewport(
            viewport,
            [1.0, max_blur_px, 16.0, 0.25],
            [layout.size as f32, 0.0, 0.0, 0.0],
            geometry,
        );
        let ubo = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
            label: Some("motion_tiles_ubo"),
            contents: bytemuck::bytes_of(&uniform),
            usage: wgpu::BufferUsages::UNIFORM,
        });
        let sampler = device.create_sampler(&wgpu::SamplerDescriptor::default());
        let vel_view = velocity_tex.create_view(&Default::default());
        let tiles_h_view = tiles_h_tex.create_view(&Default::default());
        let tiles_v_view = tiles_v_tex.create_view(&Default::default());

        let bg_h = bind_group(
            device,
            "bg_h",
            &bgl,
            &[
                binding(0, ubo.as_entire_binding()),
                binding(1, TextureView(&dummy_scene)),
                binding(2, Sampler(&sampler)),
                binding(3, TextureView(&dummy_depth)),
                binding(4, TextureView(&vel_view)),
                binding(5, TextureView(&dummy_scene)),
                binding(6, TextureView(&dummy_scene)),
            ],
        );
        let bg_v = bind_group(
            device,
            "bg_v",
            &bgl,
            &[
                binding(0, ubo.as_entire_binding()),
                binding(1, TextureView(&dummy_scene)),
                binding(2, Sampler(&sampler)),
                binding(3, TextureView(&dummy_depth)),
                binding(4, TextureView(&vel_view)),
                binding(5, TextureView(&tiles_h_view)),
                binding(6, TextureView(&dummy_scene)),
            ],
        );

        let mut encoder = gpu.create_command_encoder("motion_tiles_separable");
        {
            let mut pass = begin_raster_pass(
                &mut encoder,
                "motion_tiles_h",
                &[color_attachment(
                    &tiles_h_view,
                    wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
                    None,
                )],
                None,
            );
            pass.set_scissor_rect(0, 0, layout.horizontal.width, layout.horizontal.height);
            pass.set_pipeline(&pipe_h);
            pass.set_bind_group(0, &bg_h, &[]);
            pass.draw(0..3, 0..1);
        }
        {
            let mut pass = begin_raster_pass(
                &mut encoder,
                "motion_tiles_v",
                &[color_attachment(
                    &tiles_v_view,
                    wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
                    None,
                )],
                None,
            );
            pass.set_scissor_rect(0, 0, layout.extent.width, layout.extent.height);
            pass.set_pipeline(&pipe_v);
            pass.set_bind_group(0, &bg_v, &[]);
            pass.draw(0..3, 0..1);
        }
        gpu.queue().submit([encoder.finish()]);

        let read = FrameReadback::default()
            .read_texture(&gpu, &tiles_v_tex, std::time::Duration::from_secs(10))
            .unwrap();
        let tiles: Vec<[f32; 2]> = read
            .as_chunks::<4>()
            .0
            .iter()
            .map(|c| {
                [
                    f16_bits_to_f32(u16::from_le_bytes([c[0], c[1]])),
                    f16_bits_to_f32(u16::from_le_bytes([c[2], c[3]])),
                ]
            })
            .collect();
        assert_eq!(tiles.len(), 6);
        for (i, &[vx, vy]) in tiles.iter().enumerate() {
            assert!(
                vx.is_finite() && vy.is_finite(),
                "tile {i} non-finite: [{vx}, {vy}]"
            );
        }
        let expected = [
            [16.0_f32, 0.0], // (0, 0)
            [0.0, 0.0],      // (1, 0)
            [0.0, -32.0],    // (2, 0) odd right tail
            [0.0, 24.0],     // (0, 1) odd bottom tail
            [0.0, 0.0],      // (1, 1)
            [-64.0, 0.0],    // (2, 1) odd corner clamped to max_blur_px=64
        ];
        for (i, (actual, want)) in tiles.iter().zip(expected).enumerate() {
            assert!(
                (actual[0] - want[0]).abs() <= 0.15 && (actual[1] - want[1]).abs() <= 0.15,
                "tile {i}: got {actual:?}, expected {want:?}"
            );
        }
    }
}
