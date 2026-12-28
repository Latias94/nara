use super::*;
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
                    if world.get_resource::<crate::TransparencyMode>()
                        == Some(&crate::TransparencyMode::WeightedBlendedOit)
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
                assert_promoted(p, sample.entity);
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

fn assert_promoted(p: &Gpu3dPass, id: Entity) {
    assert!(
        p.material_pipeline_error(id).is_none(),
        "{id:?}: {:?}",
        p.material_pipeline_error(id)
    );
    let pipelines = &p.gpu.as_ref().unwrap().pipelines;
    assert!(
        pipelines
            .selected_resources((id, crate::gpu::instances::MaterialVariantKey::Ecs))
            .is_some(),
        "{id:?} fell back"
    );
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

#[test]
#[ignore = "requires a native Vulkan adapter"]
fn parity_neutral_and_single_lights() {
    let gpu = request_gpu();
    let mut parity = Parity::new(&gpu, false);
    let (mut neutral, eye, _) = scene();
    propagate_scene(&mut neutral);
    let off = parity.draw("lighting-neutral", &neutral, &[target(eye)], true);
    assert_eq!(off[0][2080], off[0][0]);
    for bit in BITS {
        let (mut world, eye, _) = scene();
        toggle(&mut world, eye, bit);
        propagate_scene(&mut world);
        let pixels = parity.draw(&format!("lighting-{bit:?}"), &world, &[target(eye)], true);
        assert_ne!(pixels[0][0], pixels[0][2080]);
        assert_ne!(off[0][2080], pixels[0][2080], "{bit:?}");
        if bit == Spec::COOKIES {
            let light = world
                .query::<(Entity, &LightCookie3d)>()
                .iter(&world)
                .next()
                .unwrap()
                .0;
            world.entity_mut(light).remove::<LightCookie3d>();
            let plain = parity.draw("lighting-without-cookie", &world, &[target(eye)], true);
            assert_ne!(pixels[0][2080], plain[0][2080]);
        }
    }
}

#[derive(Clone, Copy)]
struct CustomSample {
    entity: Entity,
    x: usize,
    bright: [bool; 3],
}

fn matrix(world: &mut World) -> (Vec<CustomSample>, Vec<Entity>) {
    let mut custom = Vec::new();
    let mut transparent = Vec::new();
    use MaterialLayoutTier::{FullPbr, LeanPbr, UnlitCustom};
    // Keep the shaded contribution visible and tag each hook with a distinct color.
    for (i, (tier, layered, uses_scene_color, bright, color)) in [
        (FullPbr, false, false, [true, false, false], "vec3f(0.7,0.0,0.0) + input.shaded_color * 0.1"),
        (FullPbr, true, false, [false, true, false], "vec3f(0.0,0.7,0.0) + input.shaded_color * 0.1"),
        (LeanPbr, false, false, [false, false, true], "vec3f(0.0,0.0,0.7) + input.shaded_color * 0.1"),
        (UnlitCustom, false, false, [false, true, true], "vec3f(0.0,0.7,0.7)"),
        (LeanPbr, false, true, [true, false, true], "vec3f(0.7,0.0,0.7) + textureSampleLevel(scene_color_image,scene_color_sampler,input.screen_uv,0.0).rgb * 0.1"),
    ].into_iter().enumerate() {
        let x = -0.72 + i as f32 * 0.36;
        let source = format!("fn lighting_custom(input: LightingCustomInput) -> vec3f {{return {color};}}");
        let shader = ShaderMaterial3d::from_wgsl_with_options(
            &source,
            Material3dOptions {
                tier,
                uses_scene_color,
                ..Default::default()
            },
        )
        .unwrap();
        let id = spawn_quad(
            world,
            Vec2::new(0.15, 0.35),
            Vec3::new(x, 0.43, -2.),
            material(Material3dDescriptor {
                clearcoat_factor: if layered { 0.7 } else { 0. },
                ..Default::default()
            }),
        );
        world.entity_mut(id).insert(shader);
        custom.push(CustomSample { entity: id, x: ((x + 1.) * 32.) as usize, bright });
    }
    for (x, alpha) in [(-0.75, 0.2), (-0.45, 0.9)] {
        spawn_quad(
            world,
            Vec2::new(0.15, 0.3),
            Vec3::new(x, -0.4, -2.),
            material(Material3dDescriptor {
                base_color: Color::rgba(0.1, 0.8, 0.25, alpha),
                alpha_mode: AlphaMode::Mask { cutoff: 0.5 },
                ..Default::default()
            }),
        );
    }
    for (x, z) in [(0., -2.), (0.14, -1.7)] {
        transparent.push(spawn_quad(
            world,
            Vec2::new(0.23, 0.31),
            Vec3::new(x, -0.4, z),
            material(Material3dDescriptor {
                base_color: Color::rgba(0.65, 0.1, 0.35, 0.4),
                alpha_mode: AlphaMode::Blend(nara_asset::BlendMode::Straight),
                ..Default::default()
            }),
        ));
    }
    spawn_quad(
        world,
        Vec2::splat(0.24),
        Vec3::new(0.65, -0.4, -2.),
        material(Material3dDescriptor {
            transmission_factor: 0.8,
            ..Default::default()
        }),
    );
    (custom, transparent)
}

#[test]
#[ignore = "requires a native Vulkan adapter"]
fn prewarm_and_draw_resolve_identical_physical_keys() {
    let gpu = request_gpu();
    let (mut world, eye, _) = scene();
    let (custom, _) = matrix(&mut world);
    toggle(&mut world, eye, Spec::FOG);
    toggle(&mut world, eye, Spec::GI);
    sun(&mut world, true);
    world
        .get_mut::<Camera>(eye)
        .unwrap()
        .pbr_mut()
        .unwrap()
        .msaa = MsaaSamples::X4;
    propagate_scene(&mut world);
    let (image, view) = target(eye);
    let packet = single_target(image, [view]);
    for policy in [FineGrained, CoarseLighting, selective()] {
        let (mut r, _) = capture_renderer(&gpu, policy, true);
        let (_, report) = r
            .render_to_image(&world, &RenderInput::capture(&world, packet.clone()))
            .unwrap();
        wait_for_submission(&gpu, report.submission);
        r.check_errors().unwrap();
        let p = pass(&mut r);
        for sample in &custom {
            assert_promoted(p, sample.entity);
        }
        let warm = p.startup_prewarm_report().unwrap();
        assert!(
            warm.planned > 0 && warm.planned == warm.resident,
            "{warm:?}"
        );
        let stats = p.frame_pso_stats();
        assert!(stats.creations_by_pass.is_empty(), "{policy:?} {stats:?}");
        assert_eq!(
            stats.stock_draw_misses
                + stats.custom_missing_keys
                + stats.replay_missing_keys
                + stats.unexpected_fallback_draws,
            0
        );
        for kind in ["mesh", "depth", "normals", "reflectance", "shadow"] {
            assert!(stats.prewarm_creations_by_pass[kind] > 0, "{stats:?}");
        }
        let expected = Spec::FOG
            .with(Spec::GI, true)
            .with(Spec::DIRECTIONAL_SHADOW, true);
        assert_eq!(
            p.gpu
                .as_ref()
                .unwrap()
                .pipelines
                .view_specialization
                .for_mesh(false),
            policy.resolve(expected)
        );
    }
}

#[test]
#[ignore = "requires a native Vulkan adapter"]
fn parity_materials_sorted_oit_replays_and_debug_views() {
    let gpu = request_gpu();
    let (mut world, eye, _) = scene();
    let (custom, transparent) = matrix(&mut world);

    sun(&mut world, false);
    propagate_scene(&mut world);
    let targets = [target(eye)];
    let mut parity = Parity::new(&gpu, false);
    parity.custom.clone_from(&custom);
    use CameraShading3d::*;
    for shading in [Lit, Unlit, Normals, AmbientOcclusion, Wireframe] {
        world
            .get_mut::<Camera>(eye)
            .unwrap()
            .pbr_mut()
            .unwrap()
            .shading = shading;
        let result = parity.draw(&format!("materials-{shading:?}"), &world, &targets, true);
        if shading == Lit {
            assert_ne!(result[0][44 * 64 + 8], result[0][44 * 64 + 18]);
        }
    }
    {
        let mut cam = world.get_mut::<Camera>(eye).unwrap();
        let config = cam.pbr_mut().unwrap();
        config.msaa = MsaaSamples::X4;
        config.shading = Lit;
    }
    toggle(&mut world, eye, Spec::PROBES);
    propagate_scene(&mut world);
    world.insert_resource(crate::TransparencyMode::WeightedBlendedOit);
    let mut replay = Parity::new(&gpu, true);
    replay.custom = custom;
    let oit = replay.draw("materials-oit-replay", &world, &targets, true);
    for (r, _) in &mut replay.sides {
        let stats = pass(r).frame_pso_stats();
        for kind in ["oit", "normals", "reflectance"] {
            assert!(stats.epoch[kind].validated > 0);
        }
    }
    for entity in transparent {
        world.despawn(entity);
    }
    world.remove_resource::<crate::TransparencyMode>();
    let opaque = replay.draw("materials-opaque", &world, &targets, true);
    let overlap = 44 * 64 + 34;
    assert_ne!(oit[0][overlap], opaque[0][overlap]);
}

#[test]
#[ignore = "requires a native Vulkan adapter"]
fn parity_shadows_and_contact_shadow_fallback() {
    let gpu = request_gpu();
    let (mut world, eye, _) = scene();
    let light = sun(&mut world, false);
    let bulb = world
        .spawn((
            PointLight {
                shadows_enabled: false,
                range: 6.,
                intensity: 3.,
                ..Default::default()
            },
            Transform::from_xyz(-0.65, 0.5, -1.),
        ))
        .id();
    spawn_quad(
        &mut world,
        Vec2::splat(0.2),
        Vec3::new(0.15, 0., -2.35),
        material(Material3dDescriptor {
            base_color: Color::rgb(0.15, 0.1, 0.3),
            ..Default::default()
        }),
    );
    propagate_scene(&mut world);
    let targets = [target(eye)];
    let mut parity = Parity::new(&gpu, false);
    let base = parity.draw("no-shadow", &world, &targets, true);
    world
        .entity_mut(eye)
        .insert(nara_render_data_3d::SscsSettings::default());
    for (name, csm, local, filter) in [
        ("csm-pcf", true, false, ShadowFilterMode::Pcf),
        ("local-pcf", false, true, ShadowFilterMode::Pcf),
        (
            "pcss-local",
            true,
            true,
            ShadowFilterMode::Pcss {
                light_angular_radius: 0.04,
                pcss_penumbra_scale: 1.5,
            },
        ),
    ] {
        world
            .get_mut::<DirectionalLight>(light)
            .unwrap()
            .shadows_enabled = csm;
        world.get_mut::<PointLight>(bulb).unwrap().shadows_enabled = local;
        world.insert_resource(filter);
        let shadow = parity.draw(name, &world, &targets, true);
        assert!(shadow != base, "{name} did not shadow the receiver");
        for (r, _) in &mut parity.sides {
            let status = pass(r).gi_status(targets[0].1.id).unwrap();
            assert!(!status.contact_shadows_active);
            assert!(
                status
                    .issues
                    .contains(&crate::Gi3dIssue::MissingContactShadowsFeature)
            );
        }
    }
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

#[test]
#[ignore = "requires a native Vulkan adapter"]
fn parity_gi_lightmap_shadowmask_dropped_page_ambient_cube_and_ssil_history() {
    let gpu = request_gpu();
    let (mut world, eye, receiver) = scene();
    let light = sun(&mut world, false);
    let uuid = "0193a100-1111-7000-8000-000000000001".parse().unwrap();
    world
        .entity_mut(light)
        .insert(nara_scene::EntityIdentity(uuid));
    propagate_scene(&mut world);
    let views = [target(eye)];
    let mut parity = Parity::new(&gpu, false);
    let baseline = parity.draw("gi-neutral", &world, &views, false);
    world.entity_mut(receiver).insert(lightmap());
    let baked = parity.draw("gi-baked", &world, &views, false);
    assert!(baked[0][2080][1] > baseline[0][2080][1]);
    let atlas = LightmapAtlas3d::from_gi_pages(
        ImageExtent::new(2, 1),
        nara_render_data_3d::LightmapPageLayout {
            directional: false,
            shadowmask_lights: vec![uuid],
        },
        vec![
            vec![[0.04, 0.25, 0.12, 1.]; 2],
            vec![[0., 1., 1., 1.], [1.; 4]],
        ],
    )
    .unwrap();
    let mut mapped = Lightmap3d::new(atlas, 0);
    mapped.uv_set = LightmapUvSet::Uv0;
    world.entity_mut(receiver).insert(mapped);
    let masked = parity.draw("gi-shadowmask", &world, &views, true);
    assert_ne!(masked[0][32 * 64 + 12], masked[0][32 * 64 + 52]);
    let width = gpu.device().limits().max_texture_dimension_2d + 1;
    let huge = LightmapAtlas3d::from_hdr_pixels(
        ImageExtent::new(width, 1),
        vec![vec![[0.2, 0.5, 0.1, 1.]; width as usize]],
    )
    .unwrap();
    world.entity_mut(receiver).insert(Lightmap3d::new(huge, 0));
    parity.draw("gi-dropped", &world, &views, false);
    for (r, _) in &mut parity.sides {
        assert_eq!(pass(r).light_atlas_admission().unwrap().dropped.len(), 1);
    }
    world.entity_mut(receiver).remove::<Lightmap3d>();
    let mut grid = crate::AmbientCubeGrid3d {
        min: Vec3::splat(-5.),
        max: Vec3::splat(5.),
        ..Default::default()
    };
    grid.irradiance
        .0
        .fill(crate::AmbientCubeGrid3d::pack_irradiance(Vec3::new(
            0.05, 0.15, 0.3,
        )));
    world.spawn(grid);
    let ambient = parity.draw("gi-ambient", &world, &views, false);
    assert!(ambient[0][2080][2] > baseline[0][2080][2]);
    for (r, _) in &mut parity.sides {
        assert_eq!(
            pass(r).gi_status(views[0].1.id).unwrap().ambient_cube_grids,
            1
        );
    }
    // A coplanar receiver cannot bounce light onto itself. A red panel in
    // front of its left half illuminates the adjacent exposed strip.
    spawn_quad(
        &mut world,
        Vec2::new(0.4, 0.8),
        Vec3::new(-0.4, 0., -2.7),
        unlit(Color::rgb(1., 0., 0.), AlphaMode::Opaque),
    );
    propagate_scene(&mut world);
    let off = parity.draw("gi-ssil-off", &world, &views, false);
    world.entity_mut(eye).insert(crate::SsilSettings {
        intensity: 1.7,
        radius: 1.2,
        ..Default::default()
    });
    for i in 0..3 {
        let lit = parity.draw(&format!("gi-ssil-{i}"), &world, &views, false);
        if i > 0 {
            let bounced = (10..54)
                .flat_map(|y| (32..42).map(move |x| y * 64 + x))
                .filter(|&j| lit[0][j][0] > off[0][j][0].saturating_add(4))
                .count();
            assert!(
                bounced > 20,
                "only {bounced} red bounce pixels in frame {i}"
            );
        }
        for (r, _) in &mut parity.sides {
            assert!(pass(r).gi_status(views[0].1.id).unwrap().ssil_active);
        }
    }
}

#[test]
#[ignore = "requires a native Vulkan adapter"]
fn parity_main_and_rtt_swapped_visibility_layers() {
    let gpu = request_gpu();
    let (mut world, eye, _) = scene();
    let secondary = camera(&mut world);
    let layer = crate::RenderLayers::layer(3);
    let mesh = spawn_quad(
        &mut world,
        Vec2::new(0.45, 0.68),
        Vec3::NEG_Z * 2.,
        material(Material3dDescriptor::default()),
    );
    world.entity_mut(mesh).insert((layer, lightmap()));
    let key = sun(&mut world, true);
    world.entity_mut(key).insert(layer);
    toggle(&mut world, eye, Spec::FOG);
    propagate_scene(&mut world);
    let main = target(eye);
    let mut rtt = target(secondary);
    rtt.1.view_layers = layer.into();
    let mut parity = Parity::new(&gpu, false);
    let first = parity.draw("main-rtt", &world, &[main, rtt], true);
    assert!(first[0] != first[1]);
    let second = parity.draw("rtt-main", &world, &[rtt, main], true);
    assert!(first[0] == second[1] && first[1] == second[0]);
}

fn capture_scene() -> (World, Entity, Entity, Entity) {
    let (mut world, eye, mirror) = scene();
    world
        .entity_mut(mirror)
        .insert(StandardMaterial::metal(Color::WHITE, 0.06));
    let layer = crate::RenderLayers::layer(4);
    let mut settings = crate::ReflectionCapture3d::new(crate::ReflectionCaptureMode::OnDemand);
    settings.resolution = 64;
    settings.capture_layers = layer;
    settings.far = 8.;
    let center = Vec3::NEG_Z * 2.;
    let probe_id = world
        .spawn((probe(), settings, Transform::from_translation(center)))
        .id();
    let lamp = world
        .spawn((
            PointLight {
                range: 6.,
                intensity: 5.,
                shadows_enabled: false,
                ..Default::default()
            },
            cookie(),
            layer,
            Transform::from_translation(center),
        ))
        .id();
    for axis in [
        Vec3::X,
        Vec3::NEG_X,
        Vec3::Y,
        Vec3::NEG_Y,
        Vec3::Z,
        Vec3::NEG_Z,
    ] {
        world.spawn((
            quad(Vec2::splat(1.4)),
            Transform {
                translation: center + axis * 1.5,
                rotation: Quat::from_rotation_arc(Vec3::Z, -axis),
                ..Default::default()
            },
            material(Material3dDescriptor::default()),
            lightmap(),
            layer,
        ));
    }
    propagate_scene(&mut world);
    (world, eye, probe_id, lamp)
}

#[test]
#[ignore = "requires a native Vulkan adapter"]
fn policy_switch_preserves_published_and_half_captured_probes() {
    use crate::gpu::ibl::{CaptureRequest, IblCache};
    let gpu = request_gpu();
    let (mut world, eye, probe_id, lamp) = capture_scene();
    let key = (world.id(), probe_id);
    let (image, view) = target(eye);
    let frame = single_target(image, [view]);
    let mut r = renderer(&gpu, Gpu3dPass::default());
    let draw = |r: &mut Renderer, world: &World| {
        let (output, report) = r
            .render_to_image(world, &RenderInput::capture(world, frame.clone()))
            .unwrap();
        wait_for_submission(&gpu, report.submission);
        let pixels = common::read_image(&gpu, &output);
        r.check_errors().unwrap();
        pixels
    };
    let published = draw(&mut r, &world);
    assert!(pass(&mut r).gpu.as_ref().unwrap().ibl.has_capture(key));
    world.get_mut::<Transform>(lamp).unwrap().translation = Vec3::splat(20.);
    propagate_scene(&mut world);
    pass(&mut r).set_specialization_policy(CoarseLighting);
    assert!(pass(&mut r).gpu.as_ref().unwrap().ibl.has_capture(key));
    assert!(
        draw(&mut r, &world) == published,
        "OnDemand snapshot changed without refresh"
    );
    assert!(!pass(&mut r).frame_pso_stats().epoch.contains_key("probe"));

    pass(&mut r).set_specialization_policy(FineGrained);
    world
        .get_mut::<crate::ReflectionCapture3d>(probe_id)
        .unwrap()
        .mode = crate::ReflectionCaptureMode::RealtimeAmortized { faces_per_frame: 3 };
    let request = CaptureRequest::try_new(
        key,
        [0., 0., -2.],
        *world.get::<crate::ReflectionCapture3d>(probe_id).unwrap(),
    )
    .unwrap();
    assert!(draw(&mut r, &world) == published);
    let pending = pass(&mut r)
        .gpu
        .as_ref()
        .unwrap()
        .ibl
        .pending_capture_targets(key)
        .unwrap();
    pass(&mut r).set_specialization_policy(CoarseLighting);
    let ibl = &pass(&mut r).gpu.as_ref().unwrap().ibl;
    assert!(pending.ptr_eq(&ibl.pending_capture_targets(key).unwrap()));
    assert_eq!(IblCache::plan_capture(Some(ibl), request).unwrap().1, 3..6);
    let updated = draw(&mut r, &world);
    assert!(
        !pass(&mut r)
            .gpu
            .as_ref()
            .unwrap()
            .ibl
            .has_pending_capture(key)
    );
    assert_ne!(
        published[2080], updated[2080],
        "the moved lamp must change the refreshed reflection"
    );
}

#[test]
#[ignore = "requires a native Vulkan adapter"]
fn parity_six_face_capture_with_cookie_and_lightmap_without_recursion() {
    let gpu = request_gpu();
    let (mut world, eye, probe_id, _) = capture_scene();
    let views = [target(eye)];
    let mut parity = Parity::new(&gpu, false);
    let first = parity.draw("probe-six-faces", &world, &views, false);
    for (r, _) in &mut parity.sides {
        let p = pass(r);
        let ibl = &p.gpu.as_ref().unwrap().ibl;
        assert!(ibl.has_capture((world.id(), probe_id)));
        assert!(!ibl.has_pending_capture((world.id(), probe_id)));
        assert!(p.light_atlas_admission().unwrap().admitted_sources > 0);
        assert!(p.frame_pso_stats().epoch["probe"].validated > 0);
    }
    let next = parity.draw("probe-complete", &world, &views, false);
    assert!(first == next);
    assert_ne!(next[0][0], next[0][2080]);

    // Repeat with an already published probe. Holding the in-progress cube lets
    // the test inspect every face without changing production texture usages.
    world
        .get_mut::<crate::ReflectionCapture3d>(probe_id)
        .unwrap()
        .mode = crate::ReflectionCaptureMode::RealtimeAmortized { faces_per_frame: 3 };
    parity.draw("probe-refresh-start", &world, &views, false);
    for (r, copies) in &mut parity.sides {
        let ibl = &pass(r).gpu.as_ref().unwrap().ibl;
        let targets = ibl
            .pending_capture_targets((world.id(), probe_id))
            .unwrap()
            .upgrade()
            .unwrap();
        copies
            .probe
            .replace(Some(targets.color[0].texture().clone()));
    }
    let refreshed = parity.draw("probe-refresh-complete", &world, &views, false);
    // Across capture schedules the light atlas packs different subsets of
    // pages. Check temporal stability separately from exact per-face parity.
    compare(
        "probe-no-feedback",
        &next[0],
        &refreshed[0],
        false,
        gpu.adapter().get_info().backend == wgpu::Backend::Metal,
    );
}
