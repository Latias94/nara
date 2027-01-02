use nara_render_core::gpu::PooledTextureDescriptor;
use std::{cell::RefCell, rc::Rc};

// Capture raw binary16 before tone mapping. The display conversion would hide
// infinities and NaNs. Width 64 makes every row copy-aligned without padding.
#[derive(Default)]
struct Readback {
    buffers: RefCell<Vec<wgpu::Buffer>>,
    probe: RefCell<Option<wgpu::Texture>>,
}
type Copies = Rc<Readback>;
struct Capture {
    copies: Copies,
    replay: bool,
    blit: wgpu::RenderPipeline,
}

impl PostProcessPass for Capture {
    fn required_view_transients(&self) -> &[&'static str] {
        if self.replay {
            &[
                Render3dShared::NORMAL_LABEL,
                Render3dShared::SSR_SURFACE_LABEL,
                Render3dShared::SSR_F0_LABEL,
                Render3dShared::SSR_ENVIRONMENT_LABEL,
            ]
        } else {
            &[]
        }
    }

    fn plan(
        &self,
        _: &World,
        _: &RenderFramePacket,
        _: Extent2d,
        _: &wgpu::Device,
    ) -> Result<Option<Vec<PooledTextureDescriptor>>, WgpuRenderError> {
        Ok(Some(Vec::new()))
    }

    fn record(
        &mut self,
        context: &mut RenderPassContext<'_>,
        graph: GraphPass<'_>,
    ) -> Result<(), WgpuRenderError> {
        for index in 0..=self.required_view_transients().len() {
            let tex = graph.read(index)?.target.view.texture();
            self.stage(context, tex);
        }
        let target = graph.write(0)?.target.view;
        if let Some(cube) = self.copies.probe.take() {
            // Probe attachments can be sampled but cannot be copied directly.
            // Read all six layers after the last face completes, before reusing
            // the post-process destination for the ordinary scene color.
            assert_eq!(cube.depth_or_array_layers(), 6);
            for face in 0..6 {
                let source = cube.create_view(&wgpu::TextureViewDescriptor {
                    dimension: Some(wgpu::TextureViewDimension::D2),
                    base_array_layer: face,
                    array_layer_count: Some(1),
                    usage: Some(wgpu::TextureUsages::TEXTURE_BINDING),
                    ..Default::default()
                });
                self.blit(context, &source, target);
                self.stage(context, target.texture());
            }
        }
        self.blit(context, graph.read(0)?.target.view, target);
        Ok(())
    }
}

impl Capture {
    fn stage(&self, context: &mut RenderPassContext<'_>, tex: &wgpu::Texture) {
        assert_eq!(tex.format(), wgpu::TextureFormat::Rgba16Float);
        assert_eq!(tex.width(), 64);
        let buffer = context.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("parity HDR"),
            size: u64::from(512 * tex.height()),
            usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
            mapped_at_creation: false,
        });
        context.encoder.copy_texture_to_buffer(
            tex.as_image_copy(),
            wgpu::TexelCopyBufferInfo {
                buffer: &buffer,
                layout: wgpu::TexelCopyBufferLayout {
                    bytes_per_row: Some(512),
                    ..Default::default()
                },
            },
            tex.size(),
        );
        self.copies.buffers.borrow_mut().push(buffer);
    }
    fn blit(
        &self,
        context: &mut RenderPassContext<'_>,
        source: &wgpu::TextureView,
        target: &wgpu::TextureView,
    ) {
        let group = context
            .device
            .create_bind_group(&wgpu::BindGroupDescriptor {
                label: None,
                layout: &self.blit.get_bind_group_layout(0),
                entries: &[wgpu::BindGroupEntry {
                    binding: 0,
                    resource: wgpu::BindingResource::TextureView(source),
                }],
            });
        let mut render = begin_color_pass(
            context.encoder,
            target,
            "parity",
            wgpu::LoadOp::Clear(wgpu::Color::BLACK),
        );
        render.set_pipeline(&self.blit);
        render.set_bind_group(0, &group, &[]);
        render.draw(0..3, 0..1);
    }
}

fn capture_renderer(gpu: &GpuContext, policy: Policy, replay: bool) -> (Renderer, Copies) {
    let mut p = Gpu3dPass::default();
    p.set_specialization_policy(policy);
    p.set_pso_manifest_with_shaders(PsoManifest::new([]).unwrap(), []);
    let mut r = renderer(gpu, p);
    let copies = Copies::default();
    let blit = pipeline(
        gpu.device(),
        r"
        @group(0) @binding(0) var source: texture_2d<f32>;
        @vertex fn vs(@builtin(vertex_index) i: u32) -> @builtin(position) vec4f {
            return vec4f(vec2f(f32((i << 1u) & 2u), f32(i & 2u)) * 2.0 - 1.0, 0.0, 1.0);
        }
        @fragment fn fs(@builtin(position) pos: vec4f) -> @location(0) vec4f {
            return textureLoad(source, vec2i(pos.xy), 0);
        }",
        wgpu::TextureFormat::Rgba16Float,
        1,
        None,
        &[],
    );
    r.passes_mut()
        .register_post_process(
            PassId("test.parity"),
            PostProcessStage::BeforeToneMapping,
            Capture {
                copies: copies.clone(),
                replay,
                blit,
            },
        )
        .unwrap();
    (r, copies)
}

fn read_hdr(gpu: &GpuContext, copies: &Copies) -> Vec<Vec<u8>> {
    copies
        .buffers
        .borrow_mut()
        .drain(..)
        .map(|buffer| {
            let (tx, rx) = std::sync::mpsc::channel();
            buffer
                .slice(..)
                .map_async(wgpu::MapMode::Read, move |res| tx.send(res).unwrap());
            gpu.device()
                .poll(wgpu::PollType::wait_indefinitely())
                .unwrap();
            rx.recv().unwrap().unwrap();
            let bytes = buffer.slice(..).get_mapped_range().unwrap().to_vec();
            buffer.unmap();
            let invalid = bytes
                .as_chunks::<8>()
                .0
                .iter()
                .filter(|pixel| pixel.as_chunks::<2>().0.iter().any(|v| v[1] & 0x7c == 0x7c))
                .count();
            assert_eq!(invalid, 0, "non-finite HDR pixels");
            bytes
        })
        .collect()
}

type Pixels = Vec<[u8; 4]>;

// Population moments, per RGB channel, 8x8 non-overlapping windows.
fn compare(name: &str, a: &Pixels, b: &Pixels, coverage: bool, metal_fast_math: bool) {
    assert_eq!(a.len(), 64 * 64);
    assert_eq!(b.len(), a.len());
    let max = a
        .iter()
        .flatten()
        .zip(b.iter().flatten())
        .map(|(x, y)| x.abs_diff(*y))
        .max()
        .unwrap();
    let mut sum = 0.;
    for y in (0..64).step_by(8) {
        for x in (0..64).step_by(8) {
            for channel in 0..3 {
                let (mut u, mut v, mut uu, mut vv, mut uv) = (0., 0., 0., 0., 0.);
                for j in y..y + 8 {
                    for i in x..x + 8 {
                        let l = f64::from(a[j * 64 + i][channel]);
                        let r = f64::from(b[j * 64 + i][channel]);
                        u += l / 64.;
                        v += r / 64.;
                        uu += l * l / 64.;
                        vv += r * r / 64.;
                        uv += l * r / 64.;
                    }
                }
                let c1 = 2.55_f64.powi(2);
                let c2 = 7.65_f64.powi(2);
                sum += (2. * u * v + c1) * (2. * (uv - u * v) + c2)
                    / ((u * u + v * v + c1) * (uu - u * u + vv - v * v + c2));
            }
        }
    }
    let ssim = sum / 192.;
    println!("{name} SSIM={ssim:.8} max_abs_ldr_diff={max}");
    assert!(max <= 1 && ssim >= 0.9999, "{name} SSIM={ssim} max={max}");
    if coverage {
        // Exact equality at every threshold includes any shadow, cutout or occlusion edge.
        // On Metal, `wgpu-hal` leaves `MTLCompileOptions::fastMathEnabled = YES`, so constant
        // folding vs runtime branches can shift continuous shaded RGB by 1 LSB at quantization
        // boundaries while discrete alpha and lit/unlit coverage masks stay bit-exact.
        if metal_fast_math {
            let mut lsb_diffs = 0usize;
            for (px_a, px_b) in a.iter().zip(b.iter()) {
                assert_eq!(px_a[3], px_b[3], "{name} alpha coverage mismatch");
                let lit_a = px_a[0] != 0 || px_a[1] != 0 || px_a[2] != 0;
                let lit_b = px_b[0] != 0 || px_b[1] != 0 || px_b[2] != 0;
                assert_eq!(lit_a, lit_b, "{name} binary coverage mismatch");
                if px_a != px_b {
                    lsb_diffs += 1;
                }
            }
            assert!(
                lsb_diffs * 100 <= a.len(),
                "{name} too many 1-LSB color diffs under Metal fastMath: {lsb_diffs}/{}",
                a.len()
            );
        } else {
            assert!(a == b, "{name} coverage mismatch");
        }
    }
    common::capture_pixels(name, MsaaSamples::Off, Extent2d::new(64, 64).unwrap(), a);
}

fn f16_within_one_ulp(a: u16, b: u16) -> bool {
    if a == b {
        return true;
    }
    // Treat +0.0 and -0.0 as equal.
    if (a & 0x7fff) == 0 && (b & 0x7fff) == 0 {
        return true;
    }
    // Reject NaN/Inf differences and opposite signs.
    if (a & 0x7c00) == 0x7c00 || (b & 0x7c00) == 0x7c00 || (a & 0x8000) != (b & 0x8000) {
        return false;
    }
    a.abs_diff(b) <= 1
}

fn assert_hdr_attachment_parity(
    name: &str,
    a: &[u8],
    b: &[u8],
    exact_alpha: bool,
    metal_fast_math: bool,
) {
    if !metal_fast_math {
        assert!(a == b, "{name}");
        return;
    }
    assert_eq!(a.len(), b.len(), "{name} byte length");
    for (pixel_idx, (pa, pb)) in a
        .as_chunks::<8>()
        .0
        .iter()
        .zip(b.as_chunks::<8>().0.iter())
        .enumerate()
    {
        for lane in 0..4 {
            let va = u16::from_le_bytes([pa[lane * 2], pa[lane * 2 + 1]]);
            let vb = u16::from_le_bytes([pb[lane * 2], pb[lane * 2 + 1]]);
            if exact_alpha && lane == 3 {
                assert_eq!(va, vb, "{name} pixel {pixel_idx} alpha coverage mismatch");
            } else {
                assert!(
                    f16_within_one_ulp(va, vb),
                    "{name} pixel {pixel_idx} lane {lane} exceeded 1-ULP f16 diff: {va:#06x} vs {vb:#06x}"
                );
            }
        }
    }
}

struct Parity {
    gpu: GpuContext,
    sides: [(Renderer, Copies); 3],
    generation: RenderFrameSourceGeneration,
    frame: u64,
    custom: Vec<CustomSample>,
    replay: bool,
}
impl Parity {
    fn new(gpu: &GpuContext, replay: bool) -> Self {
        Self {
            gpu: gpu.clone(),
            sides: [FineGrained, CoarseLighting, selective()]
                .map(|p| capture_renderer(gpu, p, replay)),
            generation: RenderFrameSourceGeneration::try_acquire().unwrap(),
            frame: 0,
            custom: Vec::new(),
            replay,
        }
    }
    fn draw(
        &mut self,
        name: &str,
        world: &World,
        targets: &[(RenderImagePacket, ExtractedView)],
        coverage: bool,
    ) -> Vec<Pixels> {
        let mut views = ExtractedViews::default();
        for &(_, view) in targets {
            views.push(view);
        }
        self.frame += 1;
        let mut builder = RenderFrameBuilder::new(self.generation, self.frame, &views);
        for &(image, _) in targets {
            builder.add_image(image);
        }
        let frame = builder.build().unwrap();
        let [fine, coarse, selective] = self.sides.each_mut().map(|(r, copies)| {
            let faces = copies.probe.borrow().is_some();
            let output = r.render_frame(world, &frame, &[]).unwrap();

            for (image, _) in targets {
                let target = nara_render_core::RenderFrameTarget::Image(*image);
                assert!(output.report.draw_calls(target) > 0, "{name}");
                let ids = output.report.pass_ids(target);
                assert!(ids.contains(&PassId("test.parity")));
                if self.replay {
                    for id in ["3d.shading_normals", "3d.reflectance"] {
                        assert!(ids.contains(&PassId(id)), "{id}: {ids:?}");
                    }
                    if world.get_resource::<nara_render_3d::TransparencyMode>()
                        == Some(&nara_render_3d::TransparencyMode::WeightedBlendedOit)
                    {
                        for id in ["3d.oit_accum", "3d.oit_composite"] {
                            assert!(ids.contains(&PassId(id)), "{id}: {ids:?}");
                        }
                    }
                }
            }
            wait_for_submission(&self.gpu, output.report.submission);
            let hdr = read_hdr(&self.gpu, copies);
            assert_eq!(
                hdr.len(),
                targets.len() * if self.replay { 5 } else { 1 } + if faces { 6 } else { 0 },
                "{name}"
            );
            let pixels: Vec<_> = targets
                .iter()
                .map(|(id, _)| {
                    let (_, image) = output.images.iter().find(|(i, _)| i == id).unwrap();
                    common::read_image(&self.gpu, image)
                })
                .collect();
            r.check_errors().unwrap();
            let p = pass(r);
            if self.replay {
                for attachments in hdr.as_chunks::<5>().0 {
                    assert_replay_geometry(attachments);
                }
            }
            for sample in &self.custom {
                (sample.assert_promoted)(p, sample.entity);
                let camera = world.get::<Camera>(targets[0].1.camera_entity).unwrap();
                if camera.pbr().unwrap().shading == CameraShading3d::Lit {
                    let pixel = pixels[0][18 * 64 + sample.x];
                    for (bright, value) in sample.bright.into_iter().zip(pixel) {
                        assert!(
                            if bright { value > 165 } else { value < 105 },
                            "{name}: material {:?} {pixel:?}",
                            sample.entity
                        );
                    }
                }
            }
            let stats = p.frame_pso_stats();
            assert!(stats.epoch.values().all(|s| s.failed == 0));
            assert_eq!(
                stats.unexpected_fallback_draws
                    + stats.custom_missing_keys
                    + stats.replay_missing_keys,
                0,
                "{name} {stats:?}"
            );
            if self.frame == 1 {
                assert_eq!(stats.stock_draw_misses, 0, "{stats:?}");
                assert!(stats.creations_by_pass.is_empty(), "{stats:?}");
            }
            (pixels, hdr)
        });
        let metal_fast_math = self.gpu.adapter().get_info().backend == wgpu::Backend::Metal;
        for (policy, other) in [("coarse", coarse), ("selective", selective)] {
            for (i, (a, b)) in fine.0.iter().zip(&other.0).enumerate() {
                compare(
                    &format!("{name}-{policy}-{i}"),
                    a,
                    b,
                    coverage,
                    metal_fast_math,
                );
            }
            for (i, attachment) in
                fine.1
                    .iter()
                    .enumerate()
                    .skip(if self.replay { 1 } else { targets.len() })
            {
                assert_hdr_attachment_parity(
                    &format!("{name} {policy} attachment {i}"),
                    attachment,
                    &other.1[i],
                    self.replay && (i % 5 == 1 || i % 5 == 3),
                    metal_fast_math,
                );
                if !self.replay {
                    assert!(
                        attachment
                            .as_chunks::<8>()
                            .0
                            .iter()
                            .any(|pixel| pixel[..6] != [0; 6]),
                        "empty probe face {i}"
                    );
                }
            }
        }
        fine.0
    }
}

fn assert_replay_geometry(hdr: &[Vec<u8>]) {
    // The center is an opaque +Z receiver. The corner is outside all geometry.
    for (i, attachment) in hdr.iter().enumerate().skip(1) {
        let pixels = attachment.as_chunks::<8>().0;
        let center = pixels[32 * 64 + 32];
        assert_ne!(center, pixels[0], "cleared attachment {i}");
        let [r, g, b, a] = center
            .as_chunks::<2>()
            .0
            .first_chunk::<4>()
            .unwrap()
            .map(u16::from_le_bytes);
        let positive = |x| (1..=0x3c00).contains(&x);
        match i {
            1 => assert_eq!([b, a], [0x3c00; 2], "normal and coverage"),
            2 => assert!(b == 0x3c00 && positive(a), "surface normal and roughness"),
            3 => assert!(
                [r, g, b, a].into_iter().all(positive),
                "reflectance and weight"
            ),
            4 => assert!([r, g, b].into_iter().all(positive), "environment radiance"),
            _ => unreachable!(),
        }
    }
}

fn target(eye: Entity) -> (RenderImagePacket, ExtractedView) {
    let image = image_target(64, 64);
    (image, full_view(image, eye, Mat4::IDENTITY))
}

#[derive(Clone, Copy)]
struct CustomSample {
    entity: Entity,
    x: usize,
    bright: [bool; 3],
    assert_promoted: fn(&Gpu3dPass, Entity),
}

fn lightmap() -> Lightmap3d {
    let mut map = Lightmap3d::new(
        LightmapAtlas3d::from_hdr_pixels(
            ImageExtent::new(1, 1),
            vec![vec![[0.04, 0.25, 0.12, 1.]]],
        )
        .unwrap(),
        0,
    );
    map.uv_set = LightmapUvSet::Uv0;
    map
}
