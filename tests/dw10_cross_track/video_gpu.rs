use super::{fixture::*, integrated_session, media_clock, overlay_pause};
use nara_app::{EffectivePauseState, RuntimeTelemetry, SessionPauseMode};
use nara_render_core::{
    Extent2d, RenderImagePacket, RenderImageTargets, RenderPlugin, RenderTarget, gpu::*,
    graph::PassId,
};
use nara_render_host::{OffscreenRunner, OffscreenRunnerConfig};
use nara_telemetry::{Measurement, SubmissionTicket as Ticket};
use nara_test_support::{
    nara_render_core, nara_render_host, nara_telemetry, nara_ui, nara_video, nara_video_render,
    wgpu,
};
use nara_ui::{Ui, UiDocument, UiSurfaceMode};
use nara_video::*;
use nara_video_render::{VideoCutscenePass, VideoFit, VideoTexture};
use std::{path::PathBuf, time::Duration};

const SIZE: [u32; 2] = [640, 360];
const HUD: &str = r#"@fret(1)
export component Hud() {
    col(pad: 16px) {
        row(bg: #14182e, pad: 8px, gap: 12px, w: 292px, h: 70px) {
            sprite(key: "preview", w: 96px, h: 54px, texture: asset("victory.png"))
            col(gap: 2px, pad_top: 4px) {
                text("BOSS DEFEATED", color: #ffe2a1, font_size: 18px, w: 164px, h: 24px)
                text("Victory   /   742", color: #bdcbee, font_size: 13px, w: 164px, h: 18px)
            }
        }
    }
}"#;

fn gpu() -> GpuContext {
    let gpu = OffscreenRunner::request_gpu(Some(wgpu::Backends::VULKAN), None).unwrap();
    let info = gpu.adapter().get_info();
    eprintln!(
        "{} {:?} epoch {}",
        info.name,
        info.backend,
        gpu.epoch().get()
    );
    assert_eq!(info.backend, wgpu::Backend::Vulkan);
    gpu
}
fn screen(gpu: GpuContext, texture: &VideoTexture) -> OffscreenRunner {
    let extent = Extent2d::new(SIZE[0], SIZE[1]).unwrap();
    let mut builder = OffscreenRunner::builder(
        gpu,
        Default::default(),
        extent,
        OffscreenRunnerConfig {
            diagnostics: true,
            ..Default::default()
        },
    )
    .unwrap();
    let primary = builder.primary_image().image();
    let app = builder.app_mut();
    app.add_plugins(RenderPlugin::default()).unwrap();
    let world = app.world_mut().unwrap();
    let image = texture.image();
    world
        .resource_mut::<RenderImageTargets>()
        .insert(RenderImagePacket::new(image, extent).unwrap());
    let mut passes = RenderPassRegistry::default();
    passes
        .register_image_producer(image, texture.clone())
        .unwrap();
    passes
        .register_overlay(
            PassId("victory"),
            VideoCutscenePass::new(image, RenderTarget::Image(primary), VideoFit::Letterbox),
        )
        .unwrap();
    let blueprint = nara_ui::compile_fret_project_blueprint("hud.fret", |path| {
        Ok(match path {
            "hud.fret" => Some(HUD.as_bytes().to_vec()),
            "victory.png" => Some(nara_render_host::encode_rgba8_png(1, 1, &[0; 4]).unwrap()),
            _ => None,
        })
    })
    .unwrap();
    let mut doc = UiDocument::new(blueprint, "Hud").unwrap();
    doc.set_frame_image("victory.png", image);
    let mut ui = Ui::default();
    ui.mount(doc, UiSurfaceMode::Offscreen(primary));
    passes
        .register_overlay(PassId("hud"), ui.screen_overlay_pass())
        .unwrap();
    world.insert_non_send(ui);
    world.insert_non_send(passes);
    builder.start().unwrap()
}

// Original pixel-art victory scene in limited-range BT.709. Every 2x2 block
// shares one chroma sample, so readback probes don't depend on a chroma filter.
fn scene(x: i32, y: i32, frame: i32) -> [u8; 3] {
    let dx = (x - 184).abs();
    let dy = y - 84;
    let gold = [201, 61, 154];
    let ink = [33, 149, 136];
    if (dx <= 2 && (43..=66).contains(&y))
        || (dx <= 17 && (y - 64 - dx / 6).abs() <= 1)
        || dx + (y - 41).abs() <= 4
    {
        return gold;
    }
    if dx <= 4 && (66..=134).contains(&y) {
        return if x < 184 {
            [232, 126, 129]
        } else {
            [159, 161, 113]
        };
    }
    let ridge = 124 + dx / 3 + (x / 7 % 3) * 2;
    if y >= ridge || y > 158 - x % 11 {
        return ink;
    }
    if y > 140 - dx / 4 + (x / 15 % 2) * 6 {
        return [61, 157, 148];
    }
    if y > 117 + (x % 62 - 31).abs() / 2 - dx / 5 {
        return [97, 155, 169];
    }
    if dx * dx + dy * dy < 46 * 46 {
        return if y > 95 && y % 6 < 2 {
            [177, 66, 171]
        } else {
            [222, 79, 141]
        };
    }
    if (x * 31 + y * 13 + frame * 7) % 401 == 0 {
        return gold;
    }
    let t = y.min(120);
    [(50 + t) as u8, (173 - t * 3 / 4) as u8, (145 + t / 3) as u8]
}
fn decoded(cfg: &VideoStreamConfig, generation: StreamGeneration, index: i32) -> DecodedVideoFrame {
    let mut y = vec![0; 640 * 360];
    let mut u = vec![0; 320 * 180];
    let mut v = u.clone();
    for i in 0..u.len() {
        let (x, row) = (i % 320, i / 320);
        let [luma, blue, red] = scene(x as i32, row as i32, index);
        u[i] = blue;
        v[i] = red;
        for line in [2 * row, 2 * row + 1] {
            y[line * 640 + x * 2..line * 640 + x * 2 + 2].fill(luma);
        }
    }
    let planes = cfg
        .format
        .layout(SIZE)
        .unwrap()
        .into_iter()
        .zip([y, u, v])
        .map(|((stride, rows), bytes)| Plane {
            bytes: bytes.into(),
            offset: 0,
            stride,
            row_bytes: stride,
            rows,
        })
        .collect();
    let frame = DecodedVideoFrame {
        stream_generation: generation,
        pts: MediaTime(i64::from(index) * 33_333),
        duration: Duration::from_micros(33_333),
        coded_size: SIZE,
        display_size: SIZE,
        visible_rect: VisibleRect::full(SIZE),
        rotation: Rotation::R0,
        pixel_format: cfg.format,
        color: cfg.color,
        storage: FrameStorage::Cpu(CpuPlanes(planes)),
    };
    let encoded = IntraVideoDecoder::encode(&frame).unwrap();
    IntraVideoDecoder::decode(cfg, generation, &encoded).unwrap()
}

fn allocation(output: &RenderFrameOutput, texture: &VideoTexture) -> GpuAllocationId {
    output
        .images
        .iter()
        .find(|(packet, _)| packet.image() == texture.image())
        .unwrap()
        .1
        .allocation_id()
}
fn capture(runner: &OffscreenRunner, output: &RenderFrameOutput) {
    if let Some(dir) = std::env::var_os("NARA_VIDEO_CAPTURE") {
        std::fs::create_dir_all(&dir).unwrap();
        runner
            .write_primary_png(
                output,
                PathBuf::from(dir).join("w114-stage2-cutscene-hud.png"),
            )
            .unwrap();
    }
}
fn render(game: &mut Game) {
    let cfg = config(PixelFormat::I420, SIZE);
    let generation = game.player.generation();
    let texture = VideoTexture::new(cfg.clone(), SIZE, generation, 3, false).unwrap();
    let device = gpu();
    let mut runner = screen(device.clone(), &texture);
    let mut last = None;
    let presentation = game.telemetry().frame.unwrap();
    let mut previous = Vec::new();
    for index in 0..10 {
        texture.submit(decoded(&cfg, generation, index)).unwrap();
        let output = runner.step(STEP).unwrap();
        if index >= 6 {
            let work = output.report.work;
            assert_eq!(work.created_texture_calls + work.created_buffer_calls, 0);
        }
        let raw = output.report.ticket.ticket();
        let key = output.report.frame_key.unwrap();
        let ticket = Ticket {
            epoch: raw.epoch.get(),
            serial: raw.serial,
        };
        if index == 9 {
            assert!(game.world(
                |world| world.resource_mut::<RuntimeTelemetry>().register_gpu(
                    runner.renderer().telemetry_owner(),
                    presentation,
                    ticket,
                )
            ));
        }
        let composite = runner.readback_primary(&output).unwrap();
        let original = runner.readback_target(&output, texture.image()).unwrap();
        let preview = |pixels: &[u8]| {
            pixels.as_chunks::<2560>().0[24..78]
                .iter()
                .flat_map(|row| &row[96..480])
                .copied()
                .collect::<Vec<_>>()
        };
        let thumbnail = preview(&composite);
        assert!(thumbnail != preview(&original));
        assert!(thumbnail != previous);
        previous = thumbnail;
        let sun = (160 * 640 + 400) * 4;
        assert!(original[sun] > 210 && original[sun + 2] < 180);
        assert_eq!(&composite[sun..sun + 4], &original[sun..sun + 4]);
        if index == 9 {
            capture(&runner, &output);
        }
        last = Some((allocation(&output, &texture), composite, raw, key, ticket));
    }
    let (committed, still, raw, key, ticket) = last.unwrap();
    let warm = texture.stats();
    assert_eq!(warm.commits, 10);
    overlay_pause::overlay(game, true);
    game.runtime.drive(STEP).unwrap();
    assert!(
        game.runtime
            .world()
            .resource::<EffectivePauseState>()
            .simulation_paused
    );
    let policy = game.runtime.world().resource::<EffectivePauseState>().media;
    let pts = game.clock.position;
    for _ in 0..8 {
        media_clock::advance(game, policy);
        assert_eq!(game.clock.position, pts);
        let output = runner.step(Duration::ZERO).unwrap();
        assert_eq!(allocation(&output, &texture), committed);
        assert!(runner.readback_primary(&output).unwrap() == still);
        let work = output.report.work;
        assert_eq!(
            work.created_texture_calls
                + work.created_buffer_calls
                + work.created_pipeline_calls
                + work.total_bind_group_calls(),
            0
        );
        assert_eq!(texture.stats(), warm);
    }
    // Renderer owns the live GpuTimestampProfiler. Resolve the original ticket
    // only after later submissions have completed, never via latest-sample APIs.
    let (timing, passes) = runner.renderer().gpu_timings_for_submission(raw).unwrap();
    let passes = passes.unwrap();
    assert!(
        passes
            .passes
            .iter()
            .any(|p| p.id == PassId("victory") && p.duration.is_some())
    );
    let measured = Measurement::Measured(timing.duration.as_nanos() as u64);
    let telemetry = runner.runtime().world().resource::<RuntimeTelemetry>();
    assert!(telemetry.submissions.contains(&(key, ticket, measured)));
    assert_eq!(
        telemetry
            .history
            .iter()
            .find(|f| f.key == key)
            .unwrap()
            .gpu_ns,
        measured
    );
    game.world(|world| runner.renderer().publish_telemetry(world));
    assert!(
        game.telemetry()
            .submissions
            .contains(&(presentation, ticket, measured))
    );
    assert_eq!(
        game.telemetry()
            .history
            .iter()
            .find(|f| f.key == presentation)
            .unwrap()
            .gpu_ns,
        measured
    );
    assert_ne!(game.telemetry().history.back().unwrap().gpu_ns, measured);
    overlay_pause::overlay(game, false);
    game.runtime.drive(Duration::ZERO).unwrap();
    media_clock::advance(game, nara_app::MediaPolicy::Keep);
    let old = texture.output_leases();
    assert_eq!(old.len(), 3);
    drop(runner.into_renderer().unwrap().retire_lost());
    device.poll().unwrap();
    assert!(old.iter().all(|lease| lease.upgrade().is_none()));
    let recovery = gpu();
    assert_ne!(device.epoch(), recovery.epoch());
    let next = game.player.device_lost().unwrap();
    game.clock = MediaClock::new(MediaClockMode::Monotonic, next, 0, game.clock.position);
    texture.reset(next).unwrap();
    assert_eq!(
        texture.submit(decoded(&cfg, generation, 9)),
        Err(VideoError::StaleGeneration)
    );
    let mut runner = screen(recovery.clone(), &texture);
    texture.submit(decoded(&cfg, next, 9)).unwrap();
    let recovered = runner.step(STEP).unwrap();
    assert_ne!(allocation(&recovered, &texture), committed);
    assert!(runner.readback_primary(&recovered).unwrap() == still);
    drop(recovered);
    let leases = texture.output_leases();
    drop(runner.into_renderer().unwrap().retire_lost());
    drop(texture);
    recovery.poll().unwrap();
    assert!(leases.iter().all(|lease| lease.upgrade().is_none()));
}

#[test]
#[ignore = "requires a Vulkan GPU adapter"]
fn victory_frame_image_pause_and_device_recovery() {
    integrated_session::run(SessionPauseMode::SinglePlayer, render);
}
