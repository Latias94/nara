use super::*;
use nara::{
    render_core::{RenderFrameTarget, ViewPipelineId},
    render_wgpu::{OffscreenRunner, OffscreenRunnerConfig, RenderFrameOutput},
    render3d::{Gpu3dPass, MultiMesh3dUpdateMetrics},
};
use std::{path::Path, time::Duration};

const STEP: Duration = FixedTime::DEFAULT_TIMESTEP;
const FRAMES: u64 = 60;
// One vec4 for custom data and one for color in the GPU appearance stream.
const APPEARANCE_UPLOAD_BYTES: usize = PODS_PER_BATCH * size_of::<[f32; 8]>();
struct Session {
    runner: OffscreenRunner,
    primary: RenderImagePacket,
    feed: RenderImagePacket,
}
impl Session {
    fn new(bench: bool) -> DemoResult<Self> {
        let mut app = App::new();
        app.add_plugins(DefaultPlugins::offscreen())?;
        let (gpu, defaults) = showcase_verify::request_offscreen()?;
        let info = gpu.adapter().get_info();
        println!(
            "adapter={} backend={:?} type={:?}",
            info.name, info.backend, info.device_type
        );
        let config = OffscreenRunnerConfig {
            warmup_frames: FRAMES,
            assert_zero_steady_allocations: bench,
            collect_timings: bench,
            diagnostics: bench,
            ..defaults
        };
        let mut builder =
            OffscreenRunner::builder(gpu, app, Extent2d::new(1280, 720).unwrap(), config)?;
        let primary = builder.primary_image();
        let feed = configure(builder.app_mut(), RenderTarget::Image(primary.image()))?;
        Ok(Self {
            runner: builder.start()?,
            primary,
            feed,
        })
    }
    fn check(&self, frame: &RenderFrameOutput, views: usize) -> DemoResult {
        let passes = frame
            .report
            .pass_ids(RenderFrameTarget::Image(self.primary));
        for id in [
            "3d.opaque_sky",
            "3d.decals",
            "3d.gtao",
            "3d.outline_mask",
            SELECTION_OUTLINE_3D_PASS_ID.0,
            "nara.reconstruct",
            "nara.bloom.extract",
        ] {
            if passes.iter().filter(|p| p.0 == id).count() != views {
                return Err(format!("expected {views} {id} passes in {passes:?}").into());
            }
        }
        if !frame
            .report
            .pass_ids(RenderFrameTarget::Image(self.feed))
            .iter()
            .any(|p| p.0 == "3d.opaque_sky")
        {
            return Err("missing live gantry camera".into());
        }
        let world = self.runner.runtime().world();
        let trails = world
            .try_query::<&Trail3d>()
            .ok_or("missing trails")?
            .iter(world)
            .filter(|t| t.point_count() > 1)
            .count();
        let particles: usize = world
            .try_query::<&ParticleEmitter3d>()
            .ok_or("missing plumes")?
            .iter(world)
            .map(ParticleEmitter3d::particle_count)
            .sum();
        let decals = world
            .try_query::<(&DecalMaterial3d, &InheritedVisibility)>()
            .ok_or("missing decals")?
            .iter(world)
            .filter(|(m, v)| v.get() && m.texture.is_some())
            .count();
        println!(
            "main_views={views} rtt=1 trails={trails} particles={particles} textured_decals={decals}"
        );
        if trails != 12 || particles == 0 || decals != DECAL_COUNT {
            return Err("incomplete effects".into());
        }
        Ok(())
    }
    fn pods(&self) -> DemoResult<&MultiMesh3d> {
        let world = self.runner.runtime().world();
        Ok(world
            .try_query::<&MultiMesh3d>()
            .ok_or("missing telemetry pods")?
            .single(world)?)
    }

    fn metrics(&mut self) -> DemoResult<MultiMesh3dUpdateMetrics> {
        let m = self
            .runner
            .renderer_mut()
            .passes_mut()
            .view_pass_mut::<Gpu3dPass>(ViewPipelineId::RENDER_3D)
            .ok_or("missing 3D pass")?
            .multi_mesh_update_metrics();
        if m != (MultiMesh3dUpdateMetrics {
            appearance_upload_bytes: APPEARANCE_UPLOAD_BYTES,
            appearance_only_slots: PODS_PER_BATCH,
            ..Default::default()
        }) {
            return Err(format!("unexpected telemetry work {m:?}").into());
        }
        Ok(m)
    }
}

pub fn verify(dir: Option<&Path>) -> DemoResult {
    if let Some(dir) = dir {
        std::fs::create_dir_all(dir)?;
    }
    let mut s = Session::new(false)?;
    // Fill particle and trail histories before paying for full-resolution rasterization.
    for _ in 0..52 {
        s.runner.runtime_mut().drive(STEP)?;
    }
    let mut previous = None;
    let mut last_radar = None;
    for (name, solo) in [("quad", None), ("decals", Some(2)), ("reactor", Some(3))] {
        s.runner.runtime_mut().with_driver_scope(|scope| {
            scope.with_world_mut(|world| {
                world.resource_mut::<Deck>().solo = solo;
            })
        })?;
        // Keep the eight-frame capture cadence and check the final sweep as
        // well as the last individual upload.
        s.runner.step_frames(8 - POD_BATCHES as u64, STEP)?;
        let sweep_revision = s.pods()?.instances.revision();
        s.runner.step_frames(POD_BATCHES as u64 - 1, STEP)?;
        let previous_revision = s.pods()?.instances.revision();
        let frame = s.runner.step(STEP)?;
        let metrics = s.metrics()?;
        let pods = s.pods()?;
        let revision = pods.instances.revision();
        let dirty_range = pods.instances.dirty_range_since(previous_revision);
        let dirty_count: usize = pods
            .instances
            .dirty_spans_since(previous_revision)
            .iter()
            .map(|span| span.len())
            .sum();
        println!(
            "capture={name} revision={revision} dirty_range={dirty_range:?} dirty_count={dirty_count} {:?} {metrics:?}",
            pods.dirty_stats()
        );
        if dirty_range.len() != PODS_PER_BATCH || dirty_count != metrics.appearance_only_slots {
            return Err("telemetry revision and GPU uploads disagree".into());
        }
        let sweep = pods.instances.dirty_spans_since(sweep_revision);
        if sweep.len() != 1 || sweep[0] != (0..PODS) {
            return Err(format!("incomplete telemetry sweep {sweep:?}").into());
        }
        s.check(&frame, if solo.is_none() { 4 } else { 1 })?;
        let feed = s.runner.readback_target(&frame, s.feed.image())?;
        if previous.as_ref() == Some(&feed) {
            return Err("gantry feed did not change".into());
        }
        previous = Some(feed);
        let texture = &s
            .runner
            .runtime()
            .world()
            .non_send::<briefing::Briefing>()
            .texture;
        let radar = s.runner.readback_target(&frame, texture.image())?;
        let checksum = radar.iter().fold(0_u64, |hash, &v| {
            hash.rotate_left(7).wrapping_mul(31) ^ u64::from(v)
        });
        let bright = radar
            .as_chunks::<4>()
            .0
            .iter()
            .filter(|p| p[1] > 150)
            .count();
        println!(
            "radar commits={} pixels={bright} checksum={checksum:016x}",
            texture.stats().commits
        );
        if texture.stats().commits == 0
            || !(500..radar.len() / 8).contains(&bright)
            || last_radar.replace(checksum) == Some(checksum)
        {
            return Err("flat or frozen briefing monitor".into());
        }
        let rgba = s.runner.readback_primary(&frame)?;
        for y in [0, 360] {
            for x in [0, 640] {
                let mut bright = 0;
                for row in y..y + 360 {
                    let offset = (row * 1280 + x) * 4;
                    bright += rgba[offset..offset + 640 * 4]
                        .as_chunks::<4>()
                        .0
                        .iter()
                        .filter(|p| p[0].max(p[1]).max(p[2]) > 155)
                        .count();
                }
                if !(500..226_000).contains(&bright) {
                    return Err(format!("{name} quadrant {x},{y} has {bright} highlights").into());
                }
            }
        }
        if let Some(dir) = dir {
            let path = dir.join(format!("command_deck_{name}.png"));
            s.runner.write_primary_png(&frame, &path)?;
            println!("saved {}", path.display());
        }
    }
    s.runner.finish()?;
    Ok(())
}

pub fn stress() -> DemoResult {
    let mut s = Session::new(true)?;
    let warm = s.runner.step_frames(FRAMES, STEP)?;
    s.check(&warm, 4)?;
    drop(warm);
    let radar = |s: &Session| {
        s.runner
            .runtime()
            .world()
            .non_send::<briefing::Briefing>()
            .texture
            .stats()
    };
    let initial = radar(&s);
    let before = s.runner.residency_snapshot();
    let mut peak = before.map(|snap| snap.active_bytes).unwrap_or(0);
    let mut created_buffers = 0u64;
    let mut created_textures = 0u64;
    for i in 0..FRAMES {
        let frame = s.runner.step(STEP)?;
        created_buffers += frame.report.work.created_buffer_calls;
        created_textures += frame.report.work.created_texture_calls;
        let metrics = s.metrics()?;
        if i + 1 == FRAMES {
            s.check(&frame, 4)?;
            println!("{metrics:?}");
        }
        drop(frame);
        if let Some(snap) = s.runner.residency_snapshot() {
            peak = peak.max(snap.active_bytes);
        }
    }
    let video = radar(&s);
    println!("briefing={video:?}");
    assert!(video.commits > initial.commits);
    assert_eq!(video.created_buffer_calls, initial.created_buffer_calls);
    assert_eq!(video.created_texture_calls, initial.created_texture_calls);
    let after = s.runner.residency_snapshot();
    let timing = s.runner.timing_summary();
    println!("benchmark=command_deck_3d size=1280x720 warmup={FRAMES} frames={FRAMES}");
    for (unit, summary) in [("cpu", timing.cpu), ("gpu", timing.gpu)] {
        let t = summary.ok_or_else(|| format!("{unit} timestamps unavailable"))?;
        println!(
            "clock={unit} samples={} p50_ms={:.6} p95_ms={:.6} p99_ms={:.6}",
            t.samples,
            t.median.as_secs_f64() * 1000.,
            t.p95.as_secs_f64() * 1000.,
            t.p99.as_secs_f64() * 1000.
        );
        if t.samples != FRAMES as usize {
            return Err("incomplete timing samples".into());
        }
    }
    let idle_bytes = s.runner.renderer().estimated_idle_texture_bytes();
    let cache = s.runner.renderer().texture_cache_stats();
    let residency_changed = if let (Some(before), Some(after)) = (before, after) {
        let active = i128::from(after.active_bytes) - i128::from(before.active_bytes);
        let reserved = i128::from(after.reserved_bytes) - i128::from(before.reserved_bytes);
        println!(
            "before={before:?} after={after:?} peak_active_bytes={peak} active_delta_bytes={active} reserved_delta_bytes={reserved} idle_texture_bytes={idle_bytes} pool={cache:?} created_buffers={created_buffers} created_textures={created_textures}"
        );
        active != 0 || reserved != 0
    } else {
        println!(
            "residency=unavailable_on_backend idle_texture_bytes={idle_bytes} pool={cache:?} created_buffers={created_buffers} created_textures={created_textures}"
        );
        false
    };
    s.runner.finish()?;
    if residency_changed {
        return Err("steady-state GPU residency changed".into());
    }
    Ok(())
}
