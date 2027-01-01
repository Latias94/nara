#![cfg(all(feature = "reference-codec", not(target_family = "wasm")))]
use nara_render_core::{
    Extent2d, RenderImagePacket, RenderImageTargets, RenderPlugin, RenderTarget, gpu::*,
};
use nara_render_frame::graph::PassId;
use nara_render_host::OffscreenRunner;
use nara_video::*;
use nara_video_render::*;
use std::{sync::Arc, time::Duration};
fn gpu() -> GpuContext {
    let instance =
        wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle_from_env());
    let gpu = GpuContext::request(instance, None).unwrap();
    let info = gpu.adapter().get_info();
    eprintln!("{} {:?}", info.name, info.backend);
    if let Ok(b) = std::env::var("WGPU_BACKEND") {
        assert_eq!(format!("{:?}", info.backend).to_lowercase(), b)
    }
    gpu
}
fn config(format: PixelFormat, size: [u32; 2]) -> VideoStreamConfig {
    VideoStreamConfig {
        codec: VideoCodec::Intra,
        coded_size: size,
        format,
        color: ColorInfo::default(),
        profile: 0,
        bit_depth: 8,
        codec_private: vec![],
    }
}
fn setup(
    gpu: GpuContext,
    c: &VideoStreamConfig,
    size: [u32; 2],
    ui: bool,
) -> (OffscreenRunner, VideoTexture) {
    setup_ring(gpu, c, size, ui, 3)
}
fn setup_ring(
    gpu: GpuContext,
    c: &VideoStreamConfig,
    size: [u32; 2],
    ui: bool,
    count: usize,
) -> (OffscreenRunner, VideoTexture) {
    let texture = VideoTexture::new(c.clone(), size, StreamGeneration(1), count, false).unwrap();
    setup_texture(gpu, size, ui, texture, |_| {})
}
fn setup_texture(
    gpu: GpuContext,
    size: [u32; 2],
    ui: bool,
    texture: VideoTexture,
    configure: impl FnOnce(&mut RenderPassRegistry),
) -> (OffscreenRunner, VideoTexture) {
    let extent = Extent2d::new(size[0], size[1]).unwrap();
    let packet = RenderImagePacket::new(texture.image(), extent).unwrap();
    let mut builder =
        OffscreenRunner::builder(gpu, Default::default(), extent, Default::default()).unwrap();
    let primary = builder.primary_image().image();
    builder
        .app_mut()
        .add_plugins(RenderPlugin::default())
        .unwrap();
    let world = builder.app_mut().world_mut().unwrap();
    world.resource_mut::<RenderImageTargets>().insert(packet);
    let mut passes = RenderPassRegistry::default();
    passes
        .register_image_producer(texture.image(), texture.clone())
        .unwrap();
    passes
        .register_overlay(
            PassId("cutscene"),
            VideoCutscenePass::new(
                texture.image(),
                RenderTarget::Image(primary),
                VideoFit::Letterbox,
            ),
        )
        .unwrap();
    if ui {
        let mut doc =
            nara_ui::UiDocument::from_fretb(include_bytes!("fixtures/warm_sprite.fretb"), "Hud")
                .unwrap();
        doc.set_frame_image("color.png", texture.image());
        let mut ui = nara_ui::Ui::default();
        ui.mount(doc, nara_ui::UiSurfaceMode::Offscreen(primary));
        passes
            .register_overlay(PassId("video-ui"), ui.screen_overlay_pass())
            .unwrap();
        world.insert_non_send(ui);
    }
    configure(&mut passes);
    world.insert_non_send(passes);
    (builder.start().unwrap(), texture)
}
fn save(name: &str, [w, h]: [u32; 2], rgba: &[u8]) {
    if let Some(dir) = std::env::var_os("NARA_VIDEO_CAPTURE") {
        std::fs::create_dir_all(&dir).unwrap();
        let path = std::path::PathBuf::from(dir).join(format!("w114-video-{name}.png"));
        let mut png = png::Encoder::new(std::fs::File::create(path).unwrap(), w, h);
        png.set_color(png::ColorType::Rgba);
        png.set_depth(png::BitDepth::Eight);
        png.write_header().unwrap().write_image_data(rgba).unwrap();
    }
}
fn compare(f: &DecodedVideoFrame, actual: &[u8]) {
    let FrameStorage::Cpu(p) = &f.storage else {
        unreachable!()
    };
    let v = f.visible_rect;
    let [width, height] = v.size(f.rotation);
    assert_eq!(actual.len(), (width * height * 4) as usize);
    let mut sum = 0u64;
    let mut max = 0;
    for (i, pixel) in actual.as_chunks::<4>().0.iter().enumerate() {
        let (a, b) = (i as u32 % width, i as u32 / width);
        let (x, y) = match f.rotation {
            Rotation::R0 => (a, b),
            Rotation::R90 => (b, v.height - 1 - a),
            Rotation::R180 => (v.width - 1 - a, v.height - 1 - b),
            Rotation::R270 => (v.width - 1 - b, a),
        };
        let (x, y) = ((x + v.x) as usize, (y + v.y) as usize);
        let luma = p.0[0].row(y).unwrap();
        let want = if f.pixel_format == PixelFormat::Rgba8 {
            [luma[4 * x], luma[4 * x + 1], luma[4 * x + 2]]
        } else {
            let uv = p.0[1].row(y / 2).unwrap();
            let (cb, cr) = if f.pixel_format == PixelFormat::I420 {
                (uv[x / 2], p.0[2].row(y / 2).unwrap()[x / 2])
            } else {
                (uv[x / 2 * 2], uv[x / 2 * 2 + 1])
            };
            let (offset, scale, chroma) = match f.color.range {
                ColorRange::Full => (0., 255., 255.),
                ColorRange::Limited => (16., 219., 224.),
            };
            let (kr, kb) = match f.color.matrix {
                MatrixCoefficients::Bt601 => (0.299, 0.114),
                MatrixCoefficients::Bt709 => (0.2126, 0.0722),
            };
            let l = (f64::from(luma[x]) - offset) / scale;
            let r = l + 2. * (1. - kr) * (f64::from(cr) - 128.) / chroma;
            let b = l + 2. * (1. - kb) * (f64::from(cb) - 128.) / chroma;
            let g = (l - kr * r - kb * b) / (1. - kr - kb);
            [r, g, b].map(|c| {
                let c = c.clamp(0., 1.);
                let linear = if c < 0.081 {
                    c / 4.5
                } else {
                    ((c + 0.099) / 1.099).powf(1. / 0.45)
                };
                let srgb = if linear <= 0.0031308 {
                    linear * 12.92
                } else {
                    1.055 * linear.powf(1. / 2.4) - 0.055
                };
                (srgb * 255.).round() as u8
            })
        };
        assert_eq!(pixel[3], 255);
        for j in 0..3 {
            let err = want[j].abs_diff(pixel[j]);
            max = max.max(err);
            sum += u64::from(err);
        }
    }
    assert!(
        max <= 2 && sum * 2 <= u64::from(width * height) * 3,
        "max {max}, sum {sum}"
    );
}
fn decoded(c: &VideoStreamConfig, i: u32) -> DecodedVideoFrame {
    let f = test_pattern(c, i).unwrap();
    let data = IntraVideoDecoder::encode(&f).unwrap();
    IntraVideoDecoder::decode(c, StreamGeneration(1), &data).unwrap()
}
#[test]
#[ignore = "native GPU"]
fn pixel_matrix() {
    let gpu = gpu();
    for format in [PixelFormat::I420, PixelFormat::Nv12, PixelFormat::Rgba8] {
        let mut c = config(format, [641, 359]);
        if format == PixelFormat::Rgba8 {
            c.color.transfer = TransferFunction::Srgb
        }
        for (j, r) in [Rotation::R0, Rotation::R90, Rotation::R180, Rotation::R270]
            .into_iter()
            .enumerate()
        {
            for crop in [false, true] {
                let v = if crop {
                    VisibleRect {
                        x: 13,
                        y: 7,
                        width: 615,
                        height: 343,
                    }
                } else {
                    VisibleRect::full(c.coded_size)
                };
                let size = v.size(r);
                let (mut runner, tex) = setup(gpu.clone(), &c, size, false);
                for matrix in [MatrixCoefficients::Bt601, MatrixCoefficients::Bt709] {
                    for range in [ColorRange::Limited, ColorRange::Full] {
                        c.color.matrix = matrix;
                        c.color.range = range;
                        let mut f = decoded(&c, 13);
                        f.visible_rect = v;
                        f.rotation = r;
                        f.display_size = size;
                        let mut input = decoded(&c, 13);
                        input.visible_rect = v;
                        input.rotation = r;
                        input.display_size = size;
                        tex.submit(input).unwrap();
                        let out = runner.step(Duration::ZERO).unwrap();
                        let actual = runner.readback_target(&out, tex.image()).unwrap();
                        compare(&f, &actual);
                        let name = match (format, j, crop, matrix, range) {
                            (
                                PixelFormat::I420,
                                0,
                                false,
                                MatrixCoefficients::Bt601,
                                ColorRange::Limited,
                            ) => "bt601-limited",
                            (
                                PixelFormat::I420,
                                0,
                                false,
                                MatrixCoefficients::Bt709,
                                ColorRange::Full,
                            ) => "bt709-full",
                            (
                                PixelFormat::Nv12,
                                1,
                                false,
                                MatrixCoefficients::Bt709,
                                ColorRange::Full,
                            ) => "nv12-rot90",
                            (
                                PixelFormat::Nv12,
                                0,
                                true,
                                MatrixCoefficients::Bt709,
                                ColorRange::Limited,
                            ) => "odd-crop",
                            _ => continue,
                        };
                        save(name, size, &actual)
                    }
                }
            }
        }
    }
}
#[test]
#[ignore = "native GPU"]
fn steady() {
    let c = config(PixelFormat::Nv12, [1920, 1080]);
    let (mut runner, t) = setup(gpu(), &c, c.coded_size, false);
    let mut prev = vec![];
    for i in 0..22 {
        let before = t.stats();
        t.submit(decoded(&c, i)).unwrap();
        let out = runner.step(Duration::ZERO).unwrap();
        let data = runner.readback_target(&out, t.image()).unwrap();
        assert!(data != prev);
        prev = data;
        let after = t.stats();
        assert_eq!(after.commits, before.commits + 1);
        if i >= 6 {
            assert_eq!(out.report.work.created_buffer_calls, 0);
            assert_eq!(out.report.work.created_texture_calls, 0);
            assert_eq!(out.report.work.total_bind_group_calls(), 0);
            assert_eq!(out.report.work.created_pipeline_calls, 0);
            assert_eq!(
                after,
                VideoStats {
                    commits: before.commits + 1,
                    ..before
                }
            );
        }
    }
}
#[test]
#[ignore = "native GPU"]
fn ui_composite() {
    let c = config(PixelFormat::I420, [320, 180]);
    let (mut runner, t) = setup(gpu(), &c, c.coded_size, true);
    let mut prev = vec![];
    for i in 0..9 {
        t.submit(decoded(&c, i * 3)).unwrap();
        let out = runner.step(Duration::ZERO).unwrap();
        let composite = runner.readback_primary(&out).unwrap();
        let original = runner.readback_target(&out, t.image()).unwrap();
        let sprite = |bytes: &[u8]| {
            bytes
                .as_chunks::<1280>()
                .0
                .iter()
                .take(48)
                .flat_map(|row| &row[..192])
                .copied()
                .collect::<Vec<_>>()
        };
        let part = sprite(&composite);
        assert!(part != sprite(&original) && part != prev);
        prev = part;
        let registrations = runner
            .runtime_mut()
            .with_driver_scope(|scope| {
                scope.with_world_mut(|world| {
                    let ui = world.non_send::<nara_ui::Ui>();
                    ui.document(ui.surface_ids()[0])
                        .unwrap()
                        .frame_image_registrations()
                })
            })
            .unwrap();
        assert!(registrations.post_operation_fault.is_none());
        assert_eq!(registrations.output, (i as usize + 1).min(3));
        if i == 8 {
            save("ui-composite", c.coded_size, &composite)
        }
    }
}
#[test]
#[ignore = "native GPU"]
fn reset_cancels_unsubmitted_input_and_clears_old_output() {
    let c = config(PixelFormat::Nv12, [32, 32]);
    let (mut runner, texture) = setup(gpu(), &c, c.coded_size, false);
    let image = texture.image();
    texture.submit(decoded(&c, 0)).unwrap();
    let first = runner.step(Duration::ZERO).unwrap();
    assert!(
        runner
            .readback_target(&first, image)
            .unwrap()
            .iter()
            .any(|&v| v != 0)
    );
    drop(first);
    texture.submit(decoded(&c, 1)).unwrap();
    texture.reset(StreamGeneration(2)).unwrap();
    assert_eq!(
        texture.reset(StreamGeneration(2)),
        Err(VideoError::StaleGeneration)
    );
    for _ in 0..2 {
        let out = runner.step(Duration::ZERO).unwrap();
        assert!(
            runner
                .readback_target(&out, image)
                .unwrap()
                .iter()
                .all(|&v| v == 0)
        );
    }
    let mut next = decoded(&c, 2);
    next.stream_generation = StreamGeneration(2);
    texture.submit(next).unwrap();
    let out = runner.step(Duration::ZERO).unwrap();
    assert!(
        runner
            .readback_target(&out, image)
            .unwrap()
            .iter()
            .any(|&v| v != 0)
    );
    assert_eq!(texture.stats().commits, 2);
}
#[test]
#[ignore = "native GPU"]
fn lifecycle() {
    let recovery = gpu();
    let gpu = gpu();
    assert_ne!(gpu.epoch(), recovery.epoch());
    let c = config(PixelFormat::I420, [32, 32]);
    let mock = MockVideoDecoder::default();
    let live = mock.live.clone();
    let mut player = VideoPlayer::new(mock, Default::default());
    for _ in 0..100 {
        let (mut runner, t) = setup(gpu.clone(), &c, c.coded_size, false);
        let g = player.open(c.clone()).unwrap();
        let packet = |generation| EncodedVideoPacket {
            generation,
            track: 1,
            pts: MediaTime(0),
            dts: None,
            duration: Duration::from_millis(33),
            keyframe: true,
            data: Arc::from([1]),
        };
        player.play().unwrap();
        for _ in 0..2 {
            player.enqueue(packet(g)).unwrap();
        }
        player.pump().unwrap();
        assert_eq!(player.state(), VideoState::Playing);
        player.pause().unwrap();
        player.play().unwrap();
        player.seek(MediaTime(123)).unwrap();
        player.seek(MediaTime(0)).unwrap();
        assert!(player.enqueue(packet(g)).is_err());
        t.submit(decoded(&c, 1)).unwrap();
        let out = runner.step(Duration::ZERO).unwrap();
        let first = out
            .images
            .iter()
            .find(|(p, _)| p.image() == t.image())
            .unwrap()
            .1
            .allocation_id();
        runner.readback_target(&out, t.image()).unwrap();
        drop(out);
        t.set_memory_pressure(nara_core::MemoryPressureLevel::Elevated);
        assert_eq!(t.output_leases().len(), 2);
        let new = player.device_lost().unwrap();
        let mut passes = runner.into_renderer().unwrap().retire_lost();
        passes.remove_overlay(PassId("cutscene"));
        let extent = Extent2d::new(32, 32).unwrap();
        let mut builder = OffscreenRunner::builder(
            recovery.clone(),
            Default::default(),
            extent,
            Default::default(),
        )
        .unwrap();
        let dst = builder.primary_image().image();
        passes
            .register_overlay(
                PassId("cutscene"),
                VideoCutscenePass::new(t.image(), RenderTarget::Image(dst), VideoFit::Fit),
            )
            .unwrap();
        let app = builder.app_mut();
        app.add_plugins(RenderPlugin::default()).unwrap();
        let world = app.world_mut().unwrap();
        world
            .resource_mut::<RenderImageTargets>()
            .insert(RenderImagePacket::new(t.image(), extent).unwrap());
        world.insert_non_send(passes);
        let mut runner = builder.start().unwrap();
        t.set_memory_pressure(nara_core::MemoryPressureLevel::Nominal);
        t.reset(new).unwrap();
        assert!(t.submit(decoded(&c, 1)).is_err());
        let mut f = decoded(&c, 2);
        f.stream_generation = new;
        t.submit(f).unwrap();
        let out = runner.step(Duration::ZERO).unwrap();
        assert_ne!(
            out.images
                .iter()
                .find(|(p, _)| p.image() == t.image())
                .unwrap()
                .1
                .allocation_id(),
            first
        );
        runner.readback_target(&out, t.image()).unwrap();
        drop(out);
        player.close().unwrap();
        assert_eq!(live.get(), 0);
        let slots = t.output_leases();
        assert_eq!(slots.len(), 3);
        drop(runner.into_renderer().unwrap().retire_lost());
        drop(t);
        recovery.poll().unwrap();
        assert!(slots.iter().all(|s| s.upgrade().is_none()));
    }
}

#[test]
#[ignore = "native GPU"]
fn hidden_panel_releases_two_slot_video_and_reshows_latest_frame() {
    let c = config(PixelFormat::I420, [320, 180]);
    let (mut runner, t) = setup_ring(gpu(), &c, c.coded_size, true, 2);
    let mut original_mode = None;
    for i in 0..9 {
        if matches!(i, 1 | 8) {
            let result = runner
                .runtime_mut()
                .with_driver_scope(|scope| {
                    scope.with_world_mut(|world| {
                        let mut ui = world.non_send_mut::<nara_ui::Ui>();
                        let id = ui.surface_ids()[0];
                        let mode = if i == 1 {
                            original_mode = ui.surface_mode(id);
                            // Leave the panel mounted on a destination that isn't drawn.
                            nara_ui::UiSurfaceMode::ScreenOverlay {
                                target: RenderTarget::PrimaryWindow,
                            }
                        } else {
                            original_mode.unwrap()
                        };
                        assert!(ui.set_surface(id, mode));
                    })
                })
                .unwrap();
            assert!(result.post_operation_fault.is_none());
        }
        t.submit(decoded(&c, i)).unwrap();
        let out = runner.step(Duration::ZERO).unwrap();
        let raw = runner.readback_target(&out, t.image()).unwrap();
        let composite = runner.readback_primary(&out).unwrap();
        assert_eq!(t.stats().commits, u64::from(i + 1));
        assert_eq!(raw != composite, matches!(i, 0 | 8));
        if i == 8 {
            save("reshown", c.coded_size, &composite)
        }
    }
    assert_eq!(t.stats().backpressure, 0);
}
#[test]
#[ignore = "native GPU"]
fn reset_with_all_slots_held_blanks_then_retries_new_input() {
    let c = config(PixelFormat::Nv12, [32, 32]);
    let (mut runner, t) = setup_ring(gpu(), &c, c.coded_size, false, 2);
    let mut held = vec![];
    for i in 0..2 {
        t.submit(decoded(&c, i)).unwrap();
        let out = runner.step(Duration::ZERO).unwrap();
        runner.readback_target(&out, t.image()).unwrap();
        held.push(out);
    }
    t.reset(StreamGeneration(2)).unwrap();
    let mut next = decoded(&c, 8);
    next.stream_generation = StreamGeneration(2);
    t.submit(next).unwrap();
    for _ in 0..2 {
        let out = runner.step(Duration::ZERO).unwrap();
        assert!(
            runner
                .readback_target(&out, t.image())
                .unwrap()
                .iter()
                .all(|&x| x == 0)
        );
        assert_eq!(t.stats().commits, 2);
    }
    drop(held);
    let out = runner.step(Duration::ZERO).unwrap();
    compare(
        &decoded(&c, 8),
        &runner.readback_target(&out, t.image()).unwrap(),
    );
    assert_eq!(t.stats().commits, 3);
}
#[test]
#[ignore = "native GPU"]
fn linear_premultiplied_rgba_survives_video_rtt_and_ui_composite() {
    let mut c = config(PixelFormat::Rgba8, [320, 180]);
    c.color.transfer = TransferFunction::Srgb;
    let (mut runner, t) = setup(gpu(), &c, c.coded_size, true);
    let mut f = decoded(&c, 0);
    let FrameStorage::Cpu(planes) = &mut f.storage else {
        panic!()
    };
    for pixel in Arc::make_mut(&mut planes.0[0].bytes).as_chunks_mut::<4>().0 {
        *pixel = [255, 0, 0, 128];
    }
    t.submit(f).unwrap();
    let out = runner.step(Duration::ZERO).unwrap();
    let video = runner.readback_target(&out, t.image()).unwrap();
    let composite = runner.readback_primary(&out).unwrap();
    save("alpha", c.coded_size, &composite);
    let check = |pixel: &[u8], expected: [u8; 4]| {
        assert!(
            pixel.iter().zip(expected).all(|(&a, b)| a.abs_diff(b) <= 2),
            "{pixel:?} vs {expected:?}"
        )
    };
    // Half linear red encodes to 188 sRGB. Drawing it over itself gives 75% red.
    check(&video[..4], [188, 0, 0, 128]);
    let pixel = |x, y| (y * 320usize + x) * 4usize;
    let outside = pixel(100usize, 100usize);
    let inside = pixel(24usize, 24usize);
    check(&composite[outside..outside + 4], [188, 0, 0, 128]);
    check(&composite[inside..inside + 4], [225, 0, 0, 192]);
}

struct Reentrant(VideoTexture, std::rc::Rc<std::cell::Cell<usize>>);
impl ExternalFrameCopy for Reentrant {
    fn copy(&self, _: &wgpu::Queue, _: &wgpu::Texture) -> Result<(), WgpuRenderError> {
        assert_eq!(self.0.stats().commits, 0);
        assert_eq!(
            self.0.reset(StreamGeneration(2)),
            Err(VideoError::InvalidState)
        );
        self.0
            .set_memory_pressure(nara_core::MemoryPressureLevel::Critical);
        assert_eq!(self.0.output_leases().len(), 2);
        self.1.set(self.1.get() + 1);
        Ok(())
    }
}
impl Drop for Reentrant {
    fn drop(&mut self) {
        let _ = self.0.stats();
        self.1.set(self.1.get() + 1);
    }
}
#[test]
#[ignore = "native GPU"]
fn external_copy_and_commit_allow_reentrant_stats() {
    let c = config(PixelFormat::Rgba8, [8, 8]);
    let texture = VideoTexture::new(c, [8, 8], StreamGeneration(1), 2, true).unwrap();
    let (mut runner, texture) = setup_texture(gpu(), [8, 8], false, texture, |_| {});
    let count = std::rc::Rc::new(std::cell::Cell::new(0));
    texture
        .submit_external(
            StreamGeneration(1),
            Reentrant(texture.clone(), count.clone()),
        )
        .unwrap();
    runner.step(Duration::ZERO).unwrap();
    assert_eq!(count.get(), 2);
    assert!(texture.output_leases().is_empty());
    assert_eq!(texture.stats().commits, 1);
}

#[test]
#[ignore = "native GPU"]
fn abandoned_failed_copy_releases_self_referential_input() {
    struct Fail(VideoTexture, std::rc::Rc<std::cell::Cell<usize>>);
    impl ExternalFrameCopy for Fail {
        fn copy(&self, _: &wgpu::Queue, _: &wgpu::Texture) -> Result<(), WgpuRenderError> {
            assert_eq!(self.0.observe().stats().unwrap().commits, 0);
            Err(WgpuRenderError::InvalidTarget("copy failure"))
        }
    }
    impl Drop for Fail {
        fn drop(&mut self) {
            self.1.set(self.1.get() + 1);
        }
    }
    let texture = VideoTexture::new(
        config(PixelFormat::Rgba8, [8, 8]),
        [8, 8],
        StreamGeneration(1),
        2,
        true,
    )
    .unwrap();
    let (mut runner, texture) = setup_texture(gpu(), [8, 8], false, texture, |_| {});
    let count = std::rc::Rc::new(std::cell::Cell::new(0));
    let observer = texture.observe();
    texture
        .submit_external(StreamGeneration(1), Fail(texture.clone(), count.clone()))
        .unwrap();
    assert!(runner.step(Duration::ZERO).is_err());
    drop(runner);
    drop(texture);
    assert_eq!(count.get(), 1);
    assert!(observer.stats().is_none());
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn resizing_changes_only_the_cutscene_uniform() {
    let c = config(PixelFormat::I420, [32, 32]);
    let texture =
        VideoTexture::new(c.clone(), c.coded_size, StreamGeneration(1), 3, false).unwrap();
    let extent = Extent2d::new(32, 32).unwrap();
    let mut builder =
        OffscreenRunner::builder(gpu(), Default::default(), extent, Default::default()).unwrap();
    let primary = builder.primary_image().image();
    builder
        .app_mut()
        .add_plugins(RenderPlugin::default())
        .unwrap();
    let world = builder.app_mut().world_mut().unwrap();
    world
        .resource_mut::<RenderImageTargets>()
        .insert(RenderImagePacket::new(texture.image(), extent).unwrap());
    let pass = VideoCutscenePass::new(
        texture.image(),
        RenderTarget::Image(primary),
        VideoFit::Letterbox,
    );
    let stats = pass.stats();
    let mut passes = RenderPassRegistry::default();
    passes
        .register_image_producer(texture.image(), texture.clone())
        .unwrap();
    passes.register_overlay(PassId("cutscene"), pass).unwrap();
    world.insert_non_send(passes);
    let mut runner = builder.start().unwrap();
    texture.submit(decoded(&c, 0)).unwrap();
    for w in 32..64 {
        runner
            .resize_primary(Extent2d::new(w, 32).unwrap())
            .unwrap();
        let frame = runner.step(Duration::ZERO).unwrap();
        runner.readback_target(&frame, primary).unwrap();
    }
    assert_eq!(stats.snapshot().cutscene_rect_uploads, 32);
    let steady = stats.snapshot();
    for _ in 0..16 {
        let frame = runner.step(Duration::ZERO).unwrap();
        runner.readback_target(&frame, primary).unwrap();
        assert_eq!(stats.snapshot(), steady);
    }
    assert_eq!(stats.snapshot().cutscene_pipeline_creations, 1);
    assert_eq!(stats.snapshot().cutscene_buffer_creations, 1);
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn budgeted_upload_plan_includes_private_planes_and_buffers() {
    use nara_render_core::{RenderFrameSourceGeneration, build_image_render_frame_packet};
    let gpu = gpu();
    let config = config(PixelFormat::Rgba8, [2048, 2048]);
    let budget = RenderMemoryBudget {
        video_upload_slots: Some(2),
        ..RenderMemoryBudget::desktop()
    };
    let texture = VideoTexture::for_budget(
        config.clone(),
        config.coded_size,
        StreamGeneration(1),
        &budget,
        false,
    )
    .unwrap();
    let image =
        RenderImagePacket::new(texture.image(), Extent2d::new(2048, 2048).unwrap()).unwrap();
    use nara_render_core::{
        ExtractedView, ExtractedViews, RenderViewId, ViewMapping2d, ViewportRect,
    };
    let mut builder = OffscreenRunner::builder(
        gpu.clone(),
        Default::default(),
        image.extent(),
        Default::default(),
    )
    .unwrap();
    let world = builder.app_mut().world_mut().unwrap();
    let viewport = ViewportRect::from_extent(image.extent()).unwrap();
    let mut views = ExtractedViews::default();
    views.push(ExtractedView::from_camera(
        RenderViewId::try_acquire().unwrap(),
        world.spawn_empty().id(),
        Default::default(),
        RenderTarget::Image(image.image()),
        viewport,
        ViewMapping2d::orthographic(nara_core::Mat3::IDENTITY, 2.0, viewport).unwrap(),
        0,
        Some(nara_core::Color::BLACK),
    ));
    let frame = build_image_render_frame_packet(
        RenderFrameSourceGeneration::try_acquire().unwrap(),
        0,
        &views,
        image,
    )
    .unwrap()
    .unwrap();
    let context = ImagePlanContext {
        world,
        image,
        frame: &frame,
        epoch: gpu.epoch(),
        committed: None,
    };
    assert_eq!(texture.plan(&context).unwrap().new_lease_bytes, 16 << 20);
    texture.submit(test_pattern(&config, 0).unwrap()).unwrap();
    let plan = texture.plan(&context).unwrap();
    assert_eq!(plan.new_leases, 2);
    // Each slot owns output, RGBA plane, aligned staging (including header) and uniform.
    assert_eq!(plan.new_lease_bytes, 2 * ((48 << 20) + 256 + 48));
    use nara_core::MemoryPressureLevel::*;
    texture.set_memory_pressure(Critical);
    assert_eq!(texture.plan(&context).unwrap().new_lease_bytes, 16 << 20);
    texture.set_memory_pressure(Nominal);
    assert_eq!(
        texture.plan(&context).unwrap().new_lease_bytes,
        plan.new_lease_bytes
    );
    assert!(texture.output_leases().is_empty());
    assert_eq!(texture.stats().video_pipeline_creations, 0);
}

#[test]
#[ignore = "native GPU"]
fn pressure_between_record_and_abort_keeps_one_retry() {
    use nara_core::MemoryPressureLevel::*;
    struct RejectFirst(VideoTexture, bool);
    impl RenderPass for RejectFirst {
        fn frame_image_reads(
            &self,
            _: &nara_asset::AssetWorld,
            _: &nara_render_frame::RenderFramePacket,
            read: &mut dyn FnMut(nara_asset::Handle<nara_asset::RenderImage2d>),
        ) -> Result<(), WgpuRenderError> {
            read(self.0.image());
            Ok(())
        }
        fn execute(&mut self, ctx: &mut RenderPassContext<'_>) -> Result<(), WgpuRenderError> {
            assert!(ctx.frame_image(self.0.image()).is_some());
            if std::mem::take(&mut self.1) {
                self.0.set_memory_pressure(Critical);
                assert_eq!(self.0.output_leases().len(), 3);
                return Err(WgpuRenderError::InvalidTarget("abort recorded video"));
            }
            Ok(())
        }
    }
    let mut c = config(PixelFormat::Rgba8, [32, 32]);
    c.color.transfer = TransferFunction::Srgb;
    let texture =
        VideoTexture::new(c.clone(), c.coded_size, StreamGeneration(1), 3, false).unwrap();
    let reject = RejectFirst(texture.clone(), true);
    let (mut runner, t) = setup_texture(gpu(), c.coded_size, false, texture, |passes| {
        passes
            .register_overlay(PassId("reject-first"), reject)
            .unwrap();
    });
    t.submit(decoded(&c, 0)).unwrap();
    assert!(runner.step(Duration::ZERO).is_err());
    assert!(t.output_leases().is_empty());
    assert_eq!(t.stats().commits, 0);
    t.set_memory_pressure(Elevated);
    for _ in 0..2 {
        let out = runner.step(Duration::ZERO).unwrap();
        compare(
            &decoded(&c, 0),
            &runner.readback_target(&out, t.image()).unwrap(),
        );
        assert_eq!(t.stats().commits, 1);
        assert_eq!(t.output_leases().len(), 2);
    }
}

fn pressure_runner(
    gpu: GpuContext,
    textures: &[&VideoTexture],
    cap: Option<usize>,
) -> OffscreenRunner {
    let extent = Extent2d::new(32, 32).unwrap();
    let mut builder =
        OffscreenRunner::builder(gpu, Default::default(), extent, Default::default()).unwrap();
    let app = builder.app_mut();
    app.add_plugins(RenderPlugin::default()).unwrap();
    let world = app.world_mut().unwrap();
    world.insert_resource(RenderMemoryBudget {
        max_active_textures: cap,
        ..RenderMemoryBudget::desktop()
    });
    let mut passes = RenderPassRegistry::default();
    for &texture in textures {
        world
            .resource_mut::<RenderImageTargets>()
            .insert(RenderImagePacket::new(texture.image(), extent).unwrap());
        passes
            .register_image_producer(texture.image(), texture.clone())
            .unwrap();
    }
    world.insert_non_send(passes);
    builder.start().unwrap()
}

#[test]
#[ignore = "native GPU"]
fn four_active_textures_allow_incremental_growth_and_cold_recovery() {
    use nara_core::MemoryPressureLevel::*;
    let c = config(PixelFormat::Rgba8, [32, 32]);
    let t = VideoTexture::new(c.clone(), c.coded_size, StreamGeneration(1), 3, false).unwrap();
    let mut runner = pressure_runner(gpu(), &[&t], Some(4));
    for (i, (level, slots, pipelines)) in [
        (Nominal, 3, 1),
        (Nominal, 3, 1),
        (Nominal, 3, 1),
        (Elevated, 2, 1),
        (Nominal, 3, 1),
        (Nominal, 1, 2),
        (Nominal, 3, 2),
    ]
    .into_iter()
    .enumerate()
    {
        if i == 5 {
            t.set_memory_pressure(Critical);
            assert!(t.output_leases().is_empty());
        }
        t.set_memory_pressure(level);
        let existing = t.output_leases();
        let before = t.stats();
        t.submit(decoded(&c, i as u32)).unwrap();
        let frame = runner.step(Duration::ZERO).unwrap();
        runner.readback_target(&frame, t.image()).unwrap();
        assert_eq!(t.stats().commits, i as u64 + 1);
        assert_eq!(t.stats().video_pipeline_creations, pipelines);
        assert_eq!(t.output_leases().len(), slots);
        assert_eq!(
            t.stats().created_buffer_calls - before.created_buffer_calls,
            2 * (slots - existing.len()) as u64
        );
        assert!(
            existing
                .iter()
                .zip(t.output_leases())
                .all(|(old, new)| old.ptr_eq(&new))
        );
    }
}

#[test]
#[ignore = "native GPU"]
fn reset_reuses_an_idle_slot_at_the_four_texture_limit() {
    let c = config(PixelFormat::Rgba8, [32, 32]);
    let t = VideoTexture::new(c.clone(), c.coded_size, StreamGeneration(1), 3, false).unwrap();
    let mut runner = pressure_runner(gpu(), &[&t], Some(4));
    t.submit(decoded(&c, 0)).unwrap();
    let mut draw = || {
        let frame = runner.step(Duration::ZERO).unwrap();
        runner.readback_target(&frame, t.image()).unwrap()
    };
    assert!(draw().iter().any(|&v| v != 0));
    let pool = t.output_leases();
    assert_eq!(pool.len(), 3);
    t.reset(StreamGeneration(2)).unwrap();
    assert!(draw().iter().all(|&v| v == 0));
    for i in 1..=3 {
        let mut frame = decoded(&c, i);
        frame.stream_generation = StreamGeneration(2);
        t.submit(frame).unwrap();
        assert!(draw().iter().any(|&v| v != 0));
        assert_eq!(t.stats().commits, u64::from(i) + 1);
    }
    assert!(
        pool.iter()
            .zip(t.output_leases())
            .all(|(a, b)| a.ptr_eq(&b))
    );
}

#[test]
#[ignore = "native GPU"]
fn double_buffer_replaces_placeholder_and_recovers_after_critical_pressure() {
    use nara_core::MemoryPressureLevel::*;
    let c = config(PixelFormat::Rgba8, [32, 32]);
    let t = VideoTexture::new(c.clone(), c.coded_size, StreamGeneration(1), 2, false).unwrap();
    let mut runner = pressure_runner(gpu(), &[&t], Some(3));
    let mut draw = || {
        let out = runner.step(Duration::ZERO).unwrap();
        runner.readback_target(&out, t.image()).unwrap()
    };
    assert!(draw().iter().all(|&v| v == 0));
    for i in 0..4 {
        if i == 2 {
            t.set_memory_pressure(Critical);
            assert!(t.output_leases().is_empty());
            assert!(draw().iter().any(|&v| v != 0));
            t.set_memory_pressure(Nominal);
        }
        t.submit(decoded(&c, i)).unwrap();
        assert!(draw().iter().any(|&v| v != 0));
        assert_eq!(t.stats().commits, u64::from(i) + 1);
        assert_eq!(t.output_leases().len(), 1 + (i as usize % 2));
    }
}

#[test]
#[ignore = "native GPU"]
fn dropping_superseded_renderer_preserves_new_epoch_pool_clear_and_input() {
    let c = config(PixelFormat::Rgba8, [32, 32]);
    let t = VideoTexture::new(c.clone(), c.coded_size, StreamGeneration(1), 2, false).unwrap();
    let mut old = pressure_runner(gpu(), &[&t], None);
    t.submit(decoded(&c, 0)).unwrap();
    old.step(Duration::ZERO).unwrap();
    let mut current = pressure_runner(gpu(), &[&t], None);
    t.submit(decoded(&c, 1)).unwrap();
    let first = current.step(Duration::ZERO).unwrap();
    assert!(
        current
            .readback_target(&first, t.image())
            .unwrap()
            .iter()
            .any(|&v| v != 0)
    );
    let pool = t.output_leases();
    let held: Vec<_> = pool.iter().map(|w| w.upgrade().unwrap()).collect();
    t.reset(StreamGeneration(2)).unwrap();
    let mut next = decoded(&c, 2);
    next.stream_generation = StreamGeneration(2);
    t.submit(next).unwrap();
    drop(old);
    assert_eq!(t.output_leases().len(), 2);
    assert!(
        pool.iter()
            .zip(t.output_leases())
            .all(|(a, b)| a.ptr_eq(&b))
    );
    let blank = current.step(Duration::ZERO).unwrap();
    assert!(
        current
            .readback_target(&blank, t.image())
            .unwrap()
            .iter()
            .all(|&v| v == 0)
    );
    drop(held);
    let resumed = current.step(Duration::ZERO).unwrap();
    assert!(
        current
            .readback_target(&resumed, t.image())
            .unwrap()
            .iter()
            .any(|&v| v != 0)
    );
    assert_eq!(t.stats().commits, 3);
}

struct ExternalCallback(Option<VideoTexture>);
impl ExternalFrameCopy for ExternalCallback {
    fn copy(&self, _: &wgpu::Queue, _: &wgpu::Texture) -> Result<(), WgpuRenderError> {
        if let Some(other) = &self.0 {
            other.set_memory_pressure(nara_core::MemoryPressureLevel::Nominal);
        }
        Ok(())
    }
}

#[test]
#[ignore = "native GPU"]
fn cross_producer_growth_waits_for_the_next_plan() {
    use nara_core::MemoryPressureLevel::Elevated;
    let c = config(PixelFormat::Rgba8, [32, 32]);
    let g = StreamGeneration(1);
    let [a, b] =
        std::array::from_fn(|_| VideoTexture::new(c.clone(), c.coded_size, g, 3, true).unwrap());
    let mut runner = pressure_runner(gpu(), &[&a, &b], None);
    for t in [&a, &b] {
        t.set_memory_pressure(Elevated);
        t.submit_external(g, ExternalCallback(None)).unwrap();
    }
    let first = runner.step(Duration::ZERO).unwrap();
    let allocation = |frame: &RenderFrameOutput, t: &VideoTexture| {
        frame
            .images
            .iter()
            .find(|(p, _)| p.image() == t.image())
            .unwrap()
            .1
            .allocation_id()
    };
    // Whichever producer runs first changes the other's target after admission.
    a.submit_external(g, ExternalCallback(Some(b.clone())))
        .unwrap();
    b.submit_external(g, ExternalCallback(Some(a.clone())))
        .unwrap();
    let second = runner.step(Duration::ZERO).unwrap();
    assert_eq!(a.stats().commits + b.stats().commits, 3);
    let deferred = if a.stats().commits == 1 { &a } else { &b };
    assert_eq!(allocation(&first, deferred), allocation(&second, deferred));
    assert_eq!(deferred.output_leases().len(), 2);
    let third = runner.step(Duration::ZERO).unwrap();
    assert_ne!(allocation(&first, deferred), allocation(&third, deferred));
    assert_eq!(deferred.output_leases().len(), 3);
    assert_eq!((a.stats().commits, b.stats().commits), (2, 2));
}

#[test]
#[ignore = "native GPU"]
fn lost_epoch_clears_pending_external_input_after_critical_retirement() {
    use nara_core::MemoryPressureLevel::*;
    let c = config(PixelFormat::Rgba8, [32, 32]);
    let g = StreamGeneration(1);
    let t = VideoTexture::new(c, [32, 32], g, 3, true).unwrap();
    let initial = gpu();
    let recovery = gpu();
    assert_ne!(initial.epoch(), recovery.epoch());
    let mut runner = pressure_runner(initial, &[&t], None);
    t.submit_external(g, ExternalCallback(None)).unwrap();
    runner.step(Duration::ZERO).unwrap();
    let drops = std::rc::Rc::new(std::cell::Cell::new(0));
    t.submit_external(g, Reentrant(t.clone(), drops.clone()))
        .unwrap();
    t.set_memory_pressure(Critical);
    assert_eq!(drops.get(), 0);
    assert!(t.output_leases().is_empty());
    let passes = runner.into_renderer().unwrap().retire_lost();
    assert_eq!(drops.get(), 1);
    let extent = Extent2d::new(32, 32).unwrap();
    let mut builder =
        OffscreenRunner::builder(recovery, Default::default(), extent, Default::default()).unwrap();
    let app = builder.app_mut();
    app.add_plugins(RenderPlugin::default()).unwrap();
    let world = app.world_mut().unwrap();
    world
        .resource_mut::<RenderImageTargets>()
        .insert(RenderImagePacket::new(t.image(), extent).unwrap());
    world.insert_non_send(passes);
    t.set_memory_pressure(Nominal);
    let mut runner = builder.start().unwrap();
    t.submit_external(g, ExternalCallback(None)).unwrap();
    runner.step(Duration::ZERO).unwrap();
    assert_eq!(t.stats().commits, 2);
    assert_eq!(drops.get(), 1);
}

#[test]
#[ignore = "native GPU"]
fn reset_during_another_producers_copy_clears_the_old_generation() {
    struct Paint(Option<VideoTexture>);
    impl ExternalFrameCopy for Paint {
        fn copy(&self, queue: &wgpu::Queue, target: &wgpu::Texture) -> Result<(), WgpuRenderError> {
            if let Some(other) = &self.0 {
                other.reset(StreamGeneration(2)).unwrap();
            }
            queue.write_texture(
                target.as_image_copy(),
                &[255; 32 * 32 * 4],
                wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(128),
                    rows_per_image: None,
                },
                target.size(),
            );
            Ok(())
        }
    }
    let c = config(PixelFormat::Rgba8, [32, 32]);
    let g = StreamGeneration(1);
    let [a, b] =
        std::array::from_fn(|_| VideoTexture::new(c.clone(), c.coded_size, g, 2, true).unwrap());
    let mut runner = pressure_runner(gpu(), &[&a, &b], None);
    for t in [&a, &b] {
        t.submit_external(g, Paint(None)).unwrap();
    }
    let first = runner.step(Duration::ZERO).unwrap();
    for t in [&a, &b] {
        assert!(
            runner
                .readback_target(&first, t.image())
                .unwrap()
                .iter()
                .all(|&v| v == 255)
        );
    }
    a.submit_external(g, Paint(Some(b.clone()))).unwrap();
    b.submit_external(g, Paint(Some(a.clone()))).unwrap();
    let second = runner.step(Duration::ZERO).unwrap();
    assert_eq!(a.stats().commits + b.stats().commits, 3);
    let reset = if a.stats().commits == 1 { &a } else { &b };
    assert!(
        runner
            .readback_target(&second, reset.image())
            .unwrap()
            .iter()
            .all(|&v| v == 0)
    );
}

#[test]
#[ignore = "native GPU"]
fn revoked_external_input_is_retired_while_retryable_failure_keeps_its_lease() {
    use std::{cell::Cell, rc::Rc};
    struct Lease(Rc<Cell<bool>>);
    impl ExternalFrameCopy for Lease {
        fn is_revoked(&self) -> bool {
            self.0.get()
        }
        fn copy(&self, _: &wgpu::Queue, _: &wgpu::Texture) -> Result<(), WgpuRenderError> {
            Err(WgpuRenderError::InvalidTarget("copy failed"))
        }
    }
    let c = config(PixelFormat::Rgba8, [32, 32]);
    let g = StreamGeneration(1);
    let t = VideoTexture::new(c, [32, 32], g, 2, true).unwrap();
    let mut runner = pressure_runner(gpu(), &[&t], None);
    t.submit_external(g, ExternalCallback(None)).unwrap();
    let initial = runner.step(Duration::ZERO).unwrap();
    let revoked = Rc::new(Cell::new(false));
    // A decoder callback can close an issued lease before the first GPU copy.
    t.submit_external(g, Lease(revoked.clone())).unwrap();
    revoked.set(true);
    assert!(runner.step(Duration::ZERO).is_err());
    assert_eq!(Rc::strong_count(&revoked), 1);
    revoked.set(false);
    t.submit_external(g, Lease(revoked.clone())).unwrap();
    assert!(runner.step(Duration::ZERO).is_err());
    assert_eq!(
        t.submit_external(g, ExternalCallback(None)),
        Err(VideoError::InvalidState)
    );
    revoked.set(true);
    assert!(runner.step(Duration::ZERO).is_err());
    assert_eq!(Rc::strong_count(&revoked), 1);
    assert_eq!(t.stats().commits, 1);
    let last = runner.step(Duration::ZERO).unwrap();
    let allocation = |out: &RenderFrameOutput| {
        out.images
            .iter()
            .find(|(packet, _)| packet.image() == t.image())
            .unwrap()
            .1
            .allocation_id()
    };
    assert_eq!(allocation(&initial), allocation(&last));
    t.submit_external(g, ExternalCallback(None)).unwrap();
    runner.step(Duration::ZERO).unwrap();
    assert_eq!(t.stats().commits, 2);
}

#[test]
#[ignore = "native GPU"]
fn pinning_idle_clear_slots_after_planning_defers_only_the_busy_target() {
    use nara_render_host::offscreen::OffscreenRunnerError;
    use std::{cell::RefCell, rc::Rc};
    struct PinOnce {
        other: VideoTexture,
        held: Rc<RefCell<Option<Vec<Arc<TextureLease>>>>>,
    }
    impl ExternalFrameCopy for PinOnce {
        fn copy(&self, _: &wgpu::Queue, _: &wgpu::Texture) -> Result<(), WgpuRenderError> {
            if let Some(held) = self.held.borrow_mut().as_mut() {
                held.extend(
                    self.other
                        .output_leases()
                        .iter()
                        .map(|w| w.upgrade().unwrap()),
                );
            }
            Ok(())
        }
    }
    let c = config(PixelFormat::Rgba8, [32, 32]);
    let [a, b] = std::array::from_fn(|_| {
        VideoTexture::new(c.clone(), c.coded_size, StreamGeneration(1), 2, true).unwrap()
    });
    let mut runner = pressure_runner(gpu(), &[&a, &b], Some(5));
    for t in [&a, &b] {
        t.submit_external(StreamGeneration(1), ExternalCallback(None))
            .unwrap();
    }
    runner.step(Duration::ZERO).unwrap();
    let held = Rc::new(RefCell::new(Some(Vec::new())));
    for (t, other) in [(&a, &b), (&b, &a)] {
        t.reset(StreamGeneration(2)).unwrap();
        t.submit_external(
            StreamGeneration(2),
            PinOnce {
                other: other.clone(),
                held: held.clone(),
            },
        )
        .unwrap();
    }
    // Target isolation lets the first producer commit. The runner reports the
    // skipped target as incomplete instead of publishing its old image.
    let Err(OffscreenRunnerError::Gpu(WgpuRenderError::IncompleteImage(missing))) =
        runner.step(Duration::ZERO)
    else {
        panic!("expected one skipped video target");
    };
    assert_eq!(held.take().unwrap().len(), 2);
    assert_eq!(a.stats().commits + b.stats().commits, 3);
    let skipped = if a.stats().commits == 1 { &a } else { &b };
    assert_eq!(missing, skipped.image());
    assert_eq!(skipped.stats().backpressure, 1);
    runner.step(Duration::ZERO).unwrap();
    assert_eq!((a.stats().commits, b.stats().commits), (2, 2));
}
