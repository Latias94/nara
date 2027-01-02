use super::*;
use nara_render_3d::{FeatureDescriptor, RenderFeature3d, RenderFeature3dStage};
use nara_render_core::gpu::ray_tracing::ActiveRtScene;
use nara_render_core::{RenderPresentationStamp, RenderTarget};
use std::sync::{Arc, Mutex};

// PostProcessPass has no per-target commit hook. Pair the pass with a passive
// feature on its owning 3D pipeline to settle the exact submission, including
// mixed batches where only a subset of outputs reach the queue.
#[derive(Default, Clone)]
pub(crate) struct SsrCommits(Arc<Mutex<Vec<Pending>>>);
struct Pending {
    target: RenderTarget,
    stamp: RenderPresentationStamp,
    status: SsrRuntimeStatus,
    backend: SsrTracingBackend,
}
impl SsrCommits {
    fn clear(&self) {
        lock(&self.0).clear();
    }
    fn stage(
        &self,
        frame: &RenderFramePacket,
        status: SsrRuntimeStatus,
        backend: SsrTracingBackend,
    ) {
        lock(&self.0).push(Pending {
            target: frame.logical_target(),
            stamp: frame.presentation_stamp(),
            status,
            backend,
        });
    }
}
impl RenderFeature3d for SsrCommits {
    fn name(&self) -> &'static str {
        "3d.post.ssr_commits"
    }

    fn descriptor(&self) -> FeatureDescriptor {
        FeatureDescriptor::new(RenderFeature3dStage::AfterOpaque)
    }
    fn is_active_for_view(&self, _: &nara_render_core::ExtractedView) -> bool {
        false
    }
    fn begin_frame_extraction(&mut self, _: &World, _: &[&RenderFramePacket], _: bool) {
        self.clear();
    }
    fn finish_frame_extraction(&mut self, submitted: bool) {
        if !submitted {
            self.clear();
        }
    }
    fn finish_target(&mut self, frame: &RenderFramePacket, submitted: bool) {
        let mut latest = None;
        lock(&self.0).retain(|p| {
            if p.target != frame.logical_target() || p.stamp != frame.presentation_stamp() {
                return true;
            }
            latest = Some((p.status.clone(), p.backend));
            false
        });
        if submitted
            && frame.image_registration().is_none_or(|r| r.is_live())
            && let Some((status, backend)) = latest
        {
            status.publish(backend);
        }
    }
}

// Pack the mask below the integer march count using the collector's high-only layer encoding.
fn steps_and_mask(steps: u32, bits: u64) -> f32 {
    let mask = match bits as u8 {
        0 if bits != 0 => u8::MAX,
        low => low,
    };
    steps.clamp(1, 128) as f32 + f32::from(mask) / 256.
}

/// Replaces environment specular with traced reflections on visible surfaces.
pub struct SsrPass(CameraPostAdapter<SsrInputs, 4, Option<SsrCommits>>);
delegate_camera_post_pass!(SsrPass);
impl SsrPass {
    pub(crate) fn with_commits(mut self, commits: SsrCommits) -> Self {
        self.0.state = Some(commits);
        self
    }
    #[must_use]
    pub const fn new(labels: [&'static str; 4]) -> Self {
        Self(CameraPostAdapter::build(labels, None, Kernel::Ssr, None))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SsrTracingBackend {
    HybridScreenAndRayQuery {
        instance_count: u32,
        blas_count: u32,
    },
    ScreenSpaceFallback {
        reason: &'static str,
    },
}

/// World-local diagnostics shared with the renderer during read-only extraction.
#[derive(Clone, Default, nara_ecs::Resource)]
pub struct SsrRuntimeStatus(Arc<Mutex<Option<SsrTracingBackend>>>);

impl SsrRuntimeStatus {
    /// Backend of the last submitted dispatch across views, or None before first use.
    pub fn backend(&self) -> Option<SsrTracingBackend> {
        *lock(&self.0)
    }

    fn publish(&self, backend: SsrTracingBackend) {
        *lock(&self.0) = Some(backend);
    }
}

// Decide before publishing surface demands or requesting a history pair. The
// graph still accounts for the exact shared slots and any other active effects.
fn ssr_admitted(world: &World, extent: Extent2d, msaa: bool) -> bool {
    let policy = nara_render_core::gpu::ResolvedRenderConfig::for_world(world);
    if !policy.allows_ssr(msaa) {
        return false;
    }
    let budget = policy.memory;
    budget.max_active_texture_bytes.is_none_or(|limit| {
        let pixels = u64::from(extent.width) * u64::from(extent.height);
        let hdr = u64::from(HDR_SCENE_FORMAT.block_copy_size(None).unwrap());
        // AfterOpaque writers can prevent center-sample replay. Reserve the full
        // color + three reflectance MRTs, their resolves, depth and both histories.
        let samples = if msaa { 4 } else { 1 };
        let bytes = 4 * hdr * (samples + u64::from(msaa)) + 4 * samples + 2 * hdr;
        pixels.saturating_mul(bytes) <= limit
    })
}

fn ssr_mrt_supported(limits: &wgpu::Limits) -> bool {
    use nara_render_core::gpu::{PipelineRequirementsExt, PipelineTarget};
    PipelineTarget::Raster {
        colors: &[HDR_SCENE_FORMAT; 3],
        depth: None,
        samples: 1,
        vertex_buffers: 0,
    }
    .requirements(&[])
    .check_against_device(
        limits,
        wgpu::DownlevelFlags::empty(),
        wgpu::Features::empty(),
    )
    .is_ok()
}

#[test]
fn ssr_policy_precedes_surface_demand_and_recovers() {
    use nara_render_core::gpu::{RenderBudgetPreset, RenderMemoryBudget, RenderQualityTier};
    let mut world = World::new();
    let small = Extent2d::new(320, 180).unwrap();
    world.insert_resource(RenderMemoryBudget::for_preset(
        RenderBudgetPreset::CompactTbdr,
    ));
    assert!(!ssr_admitted(&world, small, true));
    assert!(ssr_admitted(&world, small, false));
    world.insert_resource(RenderMemoryBudget::for_preset(RenderBudgetPreset::Desktop));
    world.insert_resource(RenderQualityTier::Low);
    assert!(!ssr_admitted(&world, small, false));
    assert!(!ssr_admitted(&world, small, true));
    world.insert_resource(RenderQualityTier::High);
    let uhd = Extent2d::new(3840, 2160).unwrap();
    assert!(!ssr_admitted(&world, uhd, true));
    assert!(ssr_admitted(&world, uhd, false));
    assert!(ssr_admitted(
        &world,
        Extent2d::new(1920, 1080).unwrap(),
        true
    ));
    world
        .resource_mut::<RenderMemoryBudget>()
        .max_active_texture_bytes = Some(96 << 20);
    assert!(ssr_admitted(&world, small, true));
    world.insert_resource(RenderMemoryBudget::for_preset(
        RenderBudgetPreset::BalancedUma,
    ));
    assert!(!ssr_admitted(
        &world,
        Extent2d::new(2560, 1440).unwrap(),
        true
    ));
    for (targets, bytes, ok) in [(2, 32, false), (3, 23, false), (3, 24, true)] {
        assert_eq!(
            ssr_mrt_supported(&wgpu::Limits {
                max_color_attachments: targets,
                max_color_attachment_bytes_per_sample: bytes,
                ..Default::default()
            }),
            ok
        );
    }
    world
        .resource_mut::<RenderMemoryBudget>()
        .max_active_texture_bytes = Some(1);
    assert!(!ssr_admitted(&world, small, false));
}
fn ssr_storage(extent: Extent2d) -> PooledTextureDescriptor {
    let mut descriptor = PooledTextureDescriptor::target(extent, HDR_SCENE_FORMAT);
    descriptor.usage |= wgpu::TextureUsages::STORAGE_BINDING;
    descriptor
}

const SSR_HISTORY: &str = "nara.ssr.virtual_image";
struct SsrInputs {
    settings: SsrSettings,
    scene: Option<ActiveRtScene>,
    anchor: nara_render_3d::RtSceneAnchor,
    status: Option<SsrRuntimeStatus>,
}
impl CameraEffect<SsrInputs> for CameraPostAdapter<SsrInputs, 4, Option<SsrCommits>> {
    type Settings = SsrSettings;
    const KIND: Kernel = Kernel::Ssr;
    const LABEL: &'static str = "3d.ssr";
    fn plan_reconstruction(
        &self,
        world: &World,
        _: &nara_render_core::ExtractedView,
        plan: &ResolvedViewPlan,
    ) -> bool {
        ssr_admitted(
            world,
            plan.resolution.render_allocation,
            plan.sample_count > 1,
        )
    }
    fn active(settings: &SsrSettings) -> bool {
        settings.is_active()
    }
    fn capture(world: &World, settings: SsrSettings) -> SsrInputs {
        SsrInputs {
            settings,
            scene: world.get_resource().cloned(),
            anchor: nara_render_3d::RtSceneAnchor::capture(world),
            status: world.get_resource().cloned(),
        }
    }
    fn scratch(&self, _: SsrSettings, _: Extent2d, gpu: &GpuContext) -> Option<Plan> {
        ssr_mrt_supported(&gpu.device().limits()).then(Vec::new)
    }
    fn history(extent: Extent2d) -> History {
        vec![(SSR_HISTORY, ssr_storage(extent))]
    }
    fn abort(&mut self) {
        if let Some(commits) = &self.state {
            commits.clear();
        }
    }
    fn record_view(
        &mut self,
        context: &mut RenderPassContext<'_>,
        graph: GraphPass<'_>,
        id: RenderViewId,
        inputs: SsrInputs,
        view: ViewFrameContext3d,
    ) -> Result<(), WgpuRenderError> {
        let settings = inputs.settings;
        let cutoff = bounded(settings.roughness_cutoff, 0.0, 1.0);
        let intensity = bounded(settings.intensity, 0.0, 8.0);
        let distance = bounded(settings.max_distance, 0.0, 1e5);
        let extent = view.viewport.extent();
        let scaled = context
            .resolved_view_plan()
            .filter(|p| p.reconstruction != ReconstructionMode::Identity);
        let capacity = context
            .resolved_view_plan()
            .map_or(extent, |p| p.resolution.render_allocation);
        let previous_size = scaled
            .and_then(|p| p.sampling.previous)
            .map_or(extent, |s| s.resolution.render_rect.extent());
        let (current, current_id, previous, previous_id, valid) = {
            let [pair] = context.prepare_history_group(
                id,
                [(
                    SSR_HISTORY,
                    ssr_storage(capacity),
                    view.temporal.reset_geometry || view.temporal.reset_lighting,
                )],
            )?;
            (
                pair.current.clone(),
                pair.current_residency,
                pair.prev.cloned(),
                pair.prev_residency,
                pair.history_valid
                    && scaled.is_none_or(|p| p.sampling.previous.is_some() && !p.reset.lighting),
            )
        };
        let gpu = context.gpu_context();
        let mut rt = if !gpu.supports_inline_ray_query() {
            Err("inline ray queries unavailable on this device")
        } else {
            inputs
                .scene
                .as_ref()
                .ok_or("no active ray tracing scene")
                .and_then(|active| {
                    active
                        .snapshot(gpu.epoch())
                        .ok_or("empty scene or mismatched GPU epoch")
                })
        };
        let mut uniform = CameraUniform::new(
            view,
            [
                steps_and_mask(
                    settings.max_steps,
                    context
                        .active_view()
                        .ok_or(WgpuRenderError::InvalidTarget("missing SSR camera"))?
                        .view_layers
                        .bits(),
                ),
                bounded(settings.thickness, 0.0001, distance.max(0.0001)),
                distance,
                cutoff,
            ],
            [intensity, f32::from(valid), 0.0, 0.0],
        );
        // SSR stores local texels at (0,0) in the maximum R allocation. The projection
        // already includes previous jitter, so only the previous active size changes.
        uniform.previous = nara_render_core::ImageRegion::new(
            ViewportRect::from_extent(previous_size)
                .ok_or(WgpuRenderError::InvalidTarget("empty SSR history"))?,
            capacity,
        )
        .and_then(|r| r.try_into().ok())
        .ok_or(WgpuRenderError::InvalidTarget("invalid SSR region"))?;
        if rt.is_ok() {
            // Use the captured camera basis to avoid cancellation far from the origin.
            let pose = context
                .active_view()
                .and_then(|v| v.mapping_3d())
                .and_then(|m| m.world_to_view_normal_matrix())
                .map(|m| Mat4::from_mat3(m.transpose()))
                .unwrap_or_else(|| {
                    (view.inv_view_proj.as_dmat4() * view.projection.as_dmat4()).as_mat4()
                });
            if !uniform.set_ssr_pose(pose, inputs.anchor.relative(view.camera_position)) {
                rt = Err("invalid SSR camera pose");
            }
        }
        let scene = CameraTexture::from(graph.read(0)?);
        let surface = CameraTexture::from(graph.read(2)?);
        let material = CameraTexture::from(graph.read(3)?);
        let environment = CameraTexture::from(graph.read(4)?);
        let depth_read = graph.read(1)?;
        let depth = CameraTexture::from(depth_read);
        let hiz_allocation = scaled.map_or(extent, |p| p.resolution.render_allocation);
        let mut kernel = self.kernel.upload(context, &uniform)?;
        let hardware = kernel.dispatch_ssr(
            context,
            id,
            (view.viewport, hiz_allocation),
            (depth_read.target.view, depth_read.allocation_id),
            rt.as_ref().ok(),
            [
                scene,
                depth,
                surface,
                material,
                environment,
                previous
                    .as_ref()
                    .map_or(scene, |prev| CameraTexture::new(prev, previous_id)),
                CameraTexture::new(&current, Some(current_id)),
            ],
        )?;
        kernel.draw(
            context,
            false,
            (
                graph.write(0)?.target.view,
                uniform.scissor(),
                crate::Coverage::for_target(view.viewport, view.attachment_extent),
            ),
            [
                scene,
                depth,
                surface,
                material,
                environment,
                CameraTexture::new(&current, Some(current_id)),
            ],
        );
        context.mark_history_written(id, SSR_HISTORY);
        if let Some(status) = inputs.status {
            let backend = match rt {
                Ok(scene) if hardware => SsrTracingBackend::HybridScreenAndRayQuery {
                    instance_count: scene.instance_count,
                    blas_count: scene.blas_count,
                },
                _ => SsrTracingBackend::ScreenSpaceFallback {
                    reason: rt
                        .err()
                        .unwrap_or("SSR ray query layout exceeds the device contract"),
                },
            };
            if let Some(commits) = &self.state {
                commits.stage(context.frame, status, backend);
            } else {
                // A standalone pass has no pipeline feature to observe submission. An
                // encoder callback runs only when this command buffer reaches the queue.
                context
                    .encoder
                    .on_submitted_work_done(move || status.publish(backend));
            }
        }
        Ok(())
    }
}

#[test]
fn ssr_mask_does_not_change_the_march_count() {
    for steps in 1..=128 {
        for bits in 0..=255 {
            let packed = steps_and_mask(steps, bits);
            assert_eq!(packed.floor() as u32, steps);
            assert_eq!((packed.fract() * 256.) as u64, bits);
        }
    }
    assert_eq!(steps_and_mask(128, 256), steps_and_mask(128, 255));
    assert_eq!(steps_and_mask(1, 257), steps_and_mask(1, 1));
}

#[test]
fn ssr_backend_publishes_only_for_the_submitted_packet() {
    use nara_render_core::{
        RenderFrameBuilder, RenderFrameSourceGeneration, RenderImage2d, RenderImagePacket,
    };
    let source = RenderFrameSourceGeneration::try_acquire().unwrap();
    let image = RenderImagePacket::new(
        RenderImage2d::allocate_handle().unwrap(),
        Extent2d::new(4, 4).unwrap(),
    )
    .unwrap();
    let packet = |index| {
        let views = Default::default();
        let mut builder = RenderFrameBuilder::new(source, index, &views);
        builder.add_image(image);
        builder.build().unwrap().packets()[0].clone()
    };
    let status = SsrRuntimeStatus::default();
    let mut commits = SsrCommits::default();
    let first = packet(1);
    let next = packet(2);
    let backend = SsrTracingBackend::ScreenSpaceFallback { reason: "test" };
    let mut pass =
        SsrPass::new(["depth", "surface", "material", "environment"]).with_commits(commits.clone());
    for abort in [true, false] {
        pass.0.prepared.push(
            &first,
            PostProcessInvocation {
                view: None,
                index: 0,
            },
            SsrInputs {
                settings: SsrSettings::default(),
                scene: None,
                anchor: Default::default(),
                status: Some(status.clone()),
            },
        );
        assert_eq!(Arc::strong_count(&status.0), 2);
        if abort {
            pass.abort_frame();
        } else {
            pass.begin_planning();
        }
        assert_eq!(Arc::strong_count(&status.0), 1);
    }
    commits.stage(&first, status.clone(), backend);
    pass.abort_frame();
    commits.finish_target(&first, true);
    assert_eq!(status.backend(), None);
    commits.stage(&first, status.clone(), backend);
    commits.finish_target(&next, true);
    assert_eq!(status.backend(), None);
    commits.finish_target(&first, false);
    commits.finish_target(&first, true);
    assert_eq!(status.backend(), None);
    commits.stage(&next, status.clone(), backend);
    commits.finish_target(&next, true);
    assert_eq!(status.backend(), Some(backend));
    commits.stage(
        &first,
        status.clone(),
        SsrTracingBackend::HybridScreenAndRayQuery {
            instance_count: 1,
            blas_count: 1,
        },
    );
    commits.finish_frame_extraction(false);
    commits.finish_target(&first, true);
    assert_eq!(status.backend(), Some(backend));
}

#[test]
fn ssr_poison_discards_interrupted_publication() {
    let status = SsrRuntimeStatus::default();
    let backend = SsrTracingBackend::ScreenSpaceFallback { reason: "test" };
    let _ = std::panic::catch_unwind(|| {
        let mut pending = lock(&status.0);
        *pending = Some(backend);
        panic!("interrupted");
    });
    assert_eq!(status.backend(), None);
    assert!(!status.0.is_poisoned());
    status.publish(backend);
    assert_eq!(status.backend(), Some(backend));
}
