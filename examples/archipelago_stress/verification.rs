//! Same-scene controls for temporal accumulation and a live change of origin.

use std::{path::Path, time::Duration};

use nara::{
    app::RuntimeScopeError,
    ecs::IntoScheduleConfigs,
    prelude::*,
    render_core::{RenderFrameTarget, graph::PassId},
    render_wgpu::{
        GpuContext, GpuMapBuffer, GpuWorkStatus, OffscreenRunner, RenderFrameOutput, RenderReport,
        poll_gpu, wgpu,
    },
    render3d::{Render3dShared, ViewJitters3d},
};

use crate::{
    DemoResult,
    runner::{GPU_TIMEOUT, VERIFY_FRAMES, WARMUP_FRAMES, offscreen_scene, save_capture},
    scene::{self, Ocean, Preset, REBASE_METRES, SceneHandles},
    trace::PerfettoProbe,
};

const JITTER_SAMPLES: usize = scene::TAA_SAMPLES as usize;
const LAND_DETAIL: [usize; 4] = [270, 275, 840, 485];
const MAX_REBASE_CHANNEL_MAE: f64 = 0.10;
const MAX_REBASE_OUTLIERS: f64 = 0.001;

// OffscreenRunner's one-shot readback allocates a staging buffer per capture. The multi-frame
// measurements reuse one buffer created before any samples, including across the origin shift.
struct FrameReadback {
    staging: GpuMapBuffer,
    row_bytes: u32,
    row_stride: u32,
}

impl FrameReadback {
    fn new(gpu: &GpuContext, extent: Extent2d) -> Self {
        let row_bytes = 4 * extent.width;
        let row_stride = row_bytes.next_multiple_of(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT);
        let staging = gpu.create_map_buffer(&wgpu::BufferDescriptor {
            label: Some("archipelago verification readback"),
            size: u64::from(row_stride) * u64::from(extent.height),
            usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
            mapped_at_creation: false,
        });
        Self {
            staging,
            row_bytes,
            row_stride,
        }
    }

    fn read(&self, runner: &OffscreenRunner, output: &RenderFrameOutput) -> DemoResult<Vec<u8>> {
        let [(_, image)] = output.images.as_slice() else {
            return Err("expected one archipelago image for readback".into());
        };
        let texture = image
            .native_texture()
            .ok_or("archipelago image lease expired")?;
        let gpu = runner.renderer().context();
        let buffer = self.staging.buffer();
        let mut encoder = gpu.device().create_command_encoder(&Default::default());
        encoder.copy_texture_to_buffer(
            texture.as_image_copy(),
            wgpu::TexelCopyBufferInfo {
                buffer,
                layout: wgpu::TexelCopyBufferLayout {
                    bytes_per_row: Some(self.row_stride),
                    ..Default::default()
                },
            },
            texture.size(),
        );
        let submission = gpu.submit([encoder.finish()], std::slice::from_ref(image))?;
        let mapping = gpu.map_buffer(&submission, &self.staging, wgpu::MapMode::Read)?;
        poll_gpu(gpu, None, GPU_TIMEOUT)?;
        let status = mapping.status(gpu.epoch());
        if status != GpuWorkStatus::Complete {
            return Err(format!("archipelago readback map did not complete: {status:?}").into());
        }
        let mapped = buffer.get_mapped_range(..)?;
        let mut pixels =
            Vec::with_capacity(self.row_bytes as usize * image.extent().height as usize);
        for row in mapped.chunks_exact(self.row_stride as usize) {
            pixels.extend_from_slice(&row[..self.row_bytes as usize]);
        }
        drop(mapped);
        buffer.unmap();
        Ok(pixels)
    }
}

fn edit_scene(
    runner: &mut OffscreenRunner,
    edit: impl FnOnce(&mut World) -> DemoResult,
) -> DemoResult {
    let outcome = runner
        .runtime_mut()
        .with_driver_scope(|scope| scope.with_world_mut(edit))?;
    if let Some(fault) = outcome.post_operation_fault {
        return Err(RuntimeScopeError::Faulted { fault }.into());
    }
    outcome.output
}

fn set_history_weight(runner: &mut OffscreenRunner, camera: Entity, weight: f32) -> DemoResult {
    edit_scene(runner, |world| {
        world
            .get_mut::<TaaSettings>(camera)
            .ok_or("missing TAA settings")?
            .blend_factor = weight;
        Ok(())
    })
}

struct JitterCycle {
    frames: Vec<Vec<u8>>,
    samples: Vec<Vec2>,
}

impl JitterCycle {
    fn capture(
        runner: &mut OffscreenRunner,
        image: RenderImagePacket,
        readback: &FrameReadback,
    ) -> DemoResult<Self> {
        runner.step_frames(16, Duration::ZERO)?;
        let target = RenderFrameTarget::Image(image);
        let mut frames = Vec::with_capacity(JITTER_SAMPLES);
        let mut samples = Vec::with_capacity(JITTER_SAMPLES);
        for _ in 0..JITTER_SAMPLES {
            let output = runner.step(Duration::ZERO)?;
            check_temporal_graph(&output.report, target)?;
            let view = output
                .report
                .presented_packet(target)
                .and_then(|packet| packet.views().first())
                .ok_or("missing presented archipelago camera")?;
            let jitter = runner
                .runtime()
                .world()
                .resource::<ViewJitters3d>()
                .get(view.id)
                .ok_or("no submitted subpixel jitter")?
                .current_pixels;
            if samples.contains(&jitter) || !jitter.is_finite() {
                return Err(format!("invalid or repeated Halton sample: {jitter}").into());
            }
            samples.push(jitter);
            frames.push(readback.read(runner, &output)?);
        }
        Ok(Self { frames, samples })
    }

    fn shimmer(&self, extent: Extent2d) -> f64 {
        let sum = self
            .frames
            .windows(2)
            .map(|pair| pixel_delta(&pair[0], &pair[1], extent, LAND_DETAIL).rgb_mean())
            .sum::<f64>();
        sum / (self.frames.len() - 1) as f64
    }
}

pub fn verify_temporal_shimmer(
    runner: &mut OffscreenRunner,
    image: RenderImagePacket,
    scene: &SceneHandles,
    out_dir: Option<&Path>,
) -> DemoResult {
    let extent = image.extent();
    let readback = FrameReadback::new(runner.renderer().context(), extent);
    set_history_weight(runner, scene.camera, 0.0)?;
    let raw = JitterCycle::capture(runner, image, &readback)?;
    set_history_weight(runner, scene.camera, scene::TAA.blend_factor)?;
    let resolved = JitterCycle::capture(runner, image, &readback)?;
    if raw.samples != resolved.samples {
        return Err("TAA controls did not cover the same ordered jitter cycle".into());
    }
    let raw_shimmer = raw.shimmer(extent);
    let resolved_shimmer = resolved.shimmer(extent);
    let raw_image = &raw.frames[JITTER_SAMPLES - 1];
    let resolved_image = &resolved.frames[JITTER_SAMPLES - 1];
    let retained_edges =
        horizontal_edges(resolved_image, extent) / horizontal_edges(raw_image, extent);
    let reduction = 1.0 - resolved_shimmer / raw_shimmer;
    println!(
        "TAA ({JITTER_SAMPLES} matched Halton samples, frozen simulation): shoreline RGB shimmer {raw_shimmer:.4} -> {resolved_shimmer:.4}/255 ({:.2}% reduction), {:.2}% edge energy retained",
        reduction * 100.0,
        retained_edges * 100.0,
    );
    if raw_shimmer < 0.10 || reduction < 0.20 || !(0.70..=1.50).contains(&retained_edges) {
        return Err("TAA did not suppress shimmer while retaining shoreline detail".into());
    }
    save_capture(
        out_dir,
        "archipelago_taa_current_only.png",
        extent,
        raw_image,
    )?;
    save_capture(
        out_dir,
        "archipelago_taa_resolved.png",
        extent,
        resolved_image,
    )?;

    let rocks = runner
        .runtime()
        .world()
        .get::<MultiMesh3d>(scene.rocks)
        .ok_or("missing basalt mesh")?;
    let rock_count = rocks.visible_instances().len();
    let target = RenderFrameTarget::Image(image);
    let all_instances = runner.step(Duration::ZERO)?.report.world_instances(target);
    set_rock_count(runner, scene.rocks, Some(0))?;
    let without_rocks = runner.step(Duration::ZERO)?.report.world_instances(target);
    set_rock_count(runner, scene.rocks, None)?;
    let drawn_rocks = all_instances.saturating_sub(without_rocks);
    if rock_count < 256 || !(256..=rock_count).contains(&drawn_rocks) {
        return Err(
            format!("basalt MultiMesh3d authored {rock_count}, drew {drawn_rocks} rocks").into(),
        );
    }
    println!(
        "MultiMesh3d: {rock_count} basalt instances on one entity, {drawn_rocks} recorded in the cove view"
    );
    Ok(())
}

fn set_rock_count(runner: &mut OffscreenRunner, entity: Entity, count: Option<u32>) -> DemoResult {
    edit_scene(runner, |world| {
        world
            .get_mut::<MultiMesh3d>(entity)
            .ok_or("missing basalt mesh")?
            .visible_count = count;
        Ok(())
    })
}

fn check_temporal_graph(report: &RenderReport, target: RenderFrameTarget) -> DemoResult {
    if !report.pass_ids(target).contains(&PassId("nara.3d.taa"))
        || !report
            .shared_outputs(target)
            .contains(&Render3dShared::VELOCITY_LABEL)
    {
        return Err("archipelago submitted without TaaPass or motion vectors".into());
    }
    Ok(())
}

#[derive(Default, Resource)]
struct RebaseWitness {
    count: u32,
    event: Option<WorldOriginRebaseEvent>,
}

fn observe_rebase(event: Res<WorldOriginRebaseEvent>, mut witness: ResMut<RebaseWitness>) {
    witness.count += 1;
    witness.event = Some(*event);
}

fn distant_scene(
    gpu: &GpuContext,
    extent: Extent2d,
    diagnostics: bool,
) -> DemoResult<(OffscreenRunner, SceneHandles, RenderImagePacket)> {
    let (mut builder, scene) = offscreen_scene(gpu, extent, Preset::Noon, Ocean::Fft, diagnostics)?;
    let image = builder.primary_image();
    builder
        .app_mut()
        .init_resource::<RebaseWitness>()?
        .add_systems(
            WorldOriginRebase,
            observe_rebase.in_set(WorldOriginRebaseSet),
        )?;
    scene::place_far_from_origin(builder.app_mut().world_mut()?);
    let mut runner = builder.start()?;
    runner.step_frames(WARMUP_FRAMES, FixedTime::DEFAULT_TIMESTEP)?;
    Ok((runner, scene, image))
}

pub fn verify_origin_rebase(
    gpu: &GpuContext,
    extent: Extent2d,
    out_dir: Option<&Path>,
) -> DemoResult {
    println!("\n50 km live rebase | {VERIFY_FRAMES} matched steady frames and GPU trace");
    let readback = FrameReadback::new(gpu, extent);
    let (mut control, _, _) = distant_scene(gpu, extent, true)?;
    let control_frames = (0..VERIFY_FRAMES)
        .map(|_| -> DemoResult<Vec<u8>> {
            let output = control.step(Duration::ZERO)?;
            readback.read(&control, &output)
        })
        .collect::<DemoResult<Vec<_>>>()?;
    control.finish()?;

    let (mut runner, scene, image) = distant_scene(gpu, extent, true)?;
    let target = RenderFrameTarget::Image(image);
    let mut trace = PerfettoProbe::new();
    let rebase_sample = (VERIFY_FRAMES / 2) as usize;
    let mut previous: Vec<u8> = Vec::new();
    let mut regions = [
        RebaseRegion::new(
            "full frame",
            [0, 0, extent.width as usize, extent.height as usize],
        ),
        RebaseRegion::new("sky", [80, 22, 1180, 226]),
        RebaseRegion::new("terrain", [105, 323, 560, 467]),
        RebaseRegion::new("ocean", [340, 565, 1060, 710]),
    ];
    for (index, expected) in control_frames.iter().enumerate() {
        let before = if index == rebase_sample {
            let positions = absolute_poses(runner.runtime().world(), &scene)?;
            edit_scene(&mut runner, |world| {
                world.resource_mut::<FloatingOriginSettings3d>().enabled = true;
                Ok(())
            })?;
            Some(positions)
        } else {
            None
        };
        let start_us = trace.now_us();
        let output = runner.step(Duration::ZERO)?;
        trace.record(&runner, &output.report, start_us, before.is_some())?;
        check_temporal_graph(&output.report, target)?;
        let pixels = readback.read(&runner, &output)?;
        for region in &mut regions {
            region.push(pixel_delta(expected, &pixels, extent, region.bounds));
        }
        if let Some(before) = before {
            verify_pose_parity(runner.runtime().world(), &scene, before)?;
            let adjacent = pixel_delta(&previous, &pixels, extent, regions[0].bounds).rgb_mean();
            let control_noise = pixel_delta(
                &control_frames[index - 1],
                expected,
                extent,
                regions[0].bounds,
            )
            .rgb_mean();
            println!(
                "Adjacent rebase frames: RGB MAE {adjacent:.4}/255 (unrebased temporal baseline {control_noise:.4}/255)"
            );
            if adjacent > control_noise + MAX_REBASE_CHANNEL_MAE {
                return Err(format!(
                    "rebase introduced more than {MAX_REBASE_CHANNEL_MAE} LSB beyond temporal variation"
                )
                .into());
            }
            save_capture(out_dir, "archipelago_rebase_before.png", extent, &previous)?;
            save_capture(out_dir, "archipelago_rebase_after.png", extent, &pixels)?;
        }
        previous = pixels;
    }
    let witness = runner.runtime().world().resource::<RebaseWitness>();
    if witness.count != 1 {
        return Err(format!(
            "expected exactly one WorldOriginRebase, observed {}",
            witness.count
        )
        .into());
    }
    for region in regions {
        region.verify()?;
    }
    println!("Rebase readback reused one staging buffer allocated before the measurement");
    runner.finish()?;
    trace.finish(out_dir)
}

fn absolute_poses(world: &World, scene: &SceneHandles) -> DemoResult<[[f64; 3]; 4]> {
    let origin = world.resource::<WorldOriginOffset3d>();
    let mut positions = [[0.0; 3]; 4];
    for (entity, position) in [scene.camera, scene.terrain, scene.water, scene.rocks]
        .into_iter()
        .zip(&mut positions)
    {
        let global = world
            .get::<GlobalTransform3d>(entity)
            .ok_or("missing rebase subject pose")?;
        *position = origin.local_to_world_f64(global.translation());
    }
    Ok(positions)
}

fn verify_pose_parity(world: &World, scene: &SceneHandles, before: [[f64; 3]; 4]) -> DemoResult {
    let offset = world.resource::<WorldOriginOffset3d>();
    let expected = Vec3::X * REBASE_METRES;
    let event = world
        .resource::<RebaseWitness>()
        .event
        .ok_or("rebase schedule was not invoked")?;
    if offset.generation != 1
        || offset.last_delta != expected
        || offset.accumulated_offset != expected.as_dvec3().to_array()
        || event.delta != expected
        || event.generation != offset.generation
        || event.accumulated_offset != offset.accumulated_offset
    {
        return Err(format!("expected a 50,000 m rebase; got {event:?}, {offset:?}").into());
    }
    let after = absolute_poses(world, scene)?;
    let error = before
        .into_iter()
        .zip(after)
        .map(|(before, after)| {
            before
                .into_iter()
                .zip(after)
                .map(|(before, after)| (before - after).powi(2))
                .sum::<f64>()
                .sqrt()
        })
        .fold(0.0, f64::max);
    if error > 0.004 {
        return Err(
            format!("absolute camera/terrain/ocean/basalt poses jumped {error:.6} m").into(),
        );
    }
    println!(
        "WorldOriginRebase: {} m, generation {}, absolute pose error {error:.6} m",
        expected.length(),
        offset.generation
    );
    Ok(())
}

struct PixelDelta {
    mae: [f64; 3],
    outlier_ratio: f64,
}

impl PixelDelta {
    fn rgb_mean(&self) -> f64 {
        self.mae.iter().sum::<f64>() / 3.0
    }
}

fn pixel_delta(
    first: &[u8],
    second: &[u8],
    extent: Extent2d,
    [left, top, right, bottom]: [usize; 4],
) -> PixelDelta {
    let stride = extent.width as usize * 4;
    let mut sums = [0u64; 3];
    let mut outliers = 0u64;
    for row in top..bottom {
        let range = row * stride + left * 4..row * stride + right * 4;
        for (before, after) in first[range.clone()]
            .as_chunks::<4>()
            .0
            .iter()
            .zip(second[range].as_chunks::<4>().0)
        {
            let delta =
                std::array::from_fn::<_, 3, _>(|channel| before[channel].abs_diff(after[channel]));
            for (sum, value) in sums.iter_mut().zip(delta) {
                *sum += u64::from(value);
            }
            outliers += u64::from(delta.into_iter().any(|value| value > 8));
        }
    }
    let count = ((right - left) * (bottom - top)) as f64;
    PixelDelta {
        mae: sums.map(|sum| sum as f64 / count),
        outlier_ratio: outliers as f64 / count,
    }
}

fn horizontal_edges(pixels: &[u8], extent: Extent2d) -> f64 {
    let [left, top, right, bottom] = LAND_DETAIL;
    let stride = extent.width as usize * 4;
    (top..bottom)
        .flat_map(|row| {
            pixels[row * stride + left * 4..row * stride + right * 4]
                .as_chunks::<4>()
                .0
                .windows(2)
        })
        .map(|pair| {
            (0..3)
                .map(|channel| f64::from(pair[0][channel].abs_diff(pair[1][channel])))
                .sum::<f64>()
        })
        .sum()
}

struct RebaseRegion {
    name: &'static str,
    bounds: [usize; 4],
    peak_mae: [f64; 3],
    peak_outlier_ratio: f64,
}

impl RebaseRegion {
    fn new(name: &'static str, bounds: [usize; 4]) -> Self {
        Self {
            name,
            bounds,
            peak_mae: [0.0; 3],
            peak_outlier_ratio: 0.0,
        }
    }

    fn push(&mut self, sample: PixelDelta) {
        for (peak, mae) in self.peak_mae.iter_mut().zip(sample.mae) {
            *peak = peak.max(mae);
        }
        self.peak_outlier_ratio = self.peak_outlier_ratio.max(sample.outlier_ratio);
    }

    fn verify(self) -> DemoResult {
        let [red, green, blue] = self.peak_mae;
        println!(
            "Same-phase rebase / {}: max R/G/B MAE [{red:.4}, {green:.4}, {blue:.4}]/255, {:.4}% pixels above 8 LSB",
            self.name,
            self.peak_outlier_ratio * 100.0,
        );
        if self
            .peak_mae
            .into_iter()
            .any(|value| value > MAX_REBASE_CHANNEL_MAE)
            || self.peak_outlier_ratio > MAX_REBASE_OUTLIERS
        {
            return Err(format!("{} jumped on the 50 km origin shift", self.name).into());
        }
        Ok(())
    }
}
