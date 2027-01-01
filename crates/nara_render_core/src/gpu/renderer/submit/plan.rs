//! Admission, graph planning and surface acquisition before command recording.

use super::*;

/// One texture for each image output or exclusive slot, plus the largest working set of
/// each reusable descriptor across the sequential target graphs.
#[derive(Default)]
struct SubmissionLeases {
    backing_bytes: u64,
    reusable: HashMap<PooledTextureDescriptor, usize>,
    required: HashMap<PooledTextureDescriptor, usize>,
    count: usize,
}

impl SubmissionLeases {
    fn include_target(&mut self, slots: &[PooledTextureDescriptor], memoryless: bool) {
        self.required.clear();
        for slot in slots {
            let descriptor = slot.normalized();
            if descriptor.can_alias() {
                let needed = self.required.entry(descriptor).or_default();
                *needed += 1;
                let peak = self.reusable.entry(descriptor).or_default();
                if *needed <= *peak {
                    continue;
                }
                *peak = *needed;
            }
            self.count += 1;
            self.backing_bytes = self
                .backing_bytes
                .saturating_add(descriptor.backing_bytes(memoryless));
        }
    }
}

#[test]
fn graph_and_history_reservations_reduce_the_shared_attachment_budget() {
    let mut budget = AttachmentBudget::new(32 << 20, 6 << 20);
    budget.history = 2 << 20;
    let layer = 1280 * 1280 * 8;
    assert!(2 * layer < budget.limit);
    budget.charge(layer).unwrap();
    let remaining = (24 << 20) - layer;
    assert_eq!(budget.remaining(), remaining);
    assert!(
        matches!(budget.charge(layer), Err(WgpuRenderError::ByteBudget { requested, used, limit, .. }) if requested == layer && used == (8 << 20) + layer && limit == 32 << 20)
    );
    budget.charge(remaining).unwrap();
    assert_eq!(budget.remaining(), 0);
    assert!(budget.charge(1).is_err());
}
impl Renderer {
    pub(super) fn plan_submission<A, E>(
        &mut self,
        world: &World,
        jobs: &[(&RenderInput, Option<JobTarget<'_>>)],
        (prepare_overlays, commit_empty, submission_id): (bool, bool, NonZeroU64),
        (selected_images, (prewarm_budget, prewarm)): (SelectedImages<'_>, PrewarmSlice<'_, '_>),
        (context, owner): (&GpuContext, crate::gpu::work::GpuBoundary<'_>),
        acquire: impl FnOnce(crate::gpu::work::GpuBoundary<'_>, &[WindowId]) -> Result<A, E>,
    ) -> Result<(Option<Result<ExtractedPipelinedFrame, WgpuRenderError>>, A), E>
    where
        A: AcquiredSurfaceFrames,
    {
        let mut requirements =
            self.inspect_requirements(world, jobs.iter().map(|(input, _)| *input));
        let order = match self.resolve_frame_image_order(
            world,
            jobs.iter().map(|(input, _)| input.packet()),
            &requirements,
        ) {
            Ok(order) => order,
            Err(error) => return Ok((Some(Err(error)), A::default())),
        };
        let ordered_inputs = order.map(|order| {
            order
                .into_iter()
                .map(|(index, images)| {
                    let mut input = jobs[index].0.clone();
                    input.packet = input.packet.with_image_inputs(images);
                    (index, input)
                })
                .collect::<Vec<_>>()
        });
        let reordered_jobs = ordered_inputs.as_ref().map(|inputs| {
            inputs
                .iter()
                .map(|(index, input)| (input, jobs[*index].1))
                .collect::<Vec<_>>()
        });
        let jobs = reordered_jobs.as_deref().unwrap_or(jobs);
        let mut needs_fresh_extraction = HashSet::new();
        if selected_images.is_none() {
            let mut ready = HashSet::with_capacity(jobs.len());
            for (input, _) in jobs {
                if let Some(&missing) = input
                    .packet
                    .image_inputs()
                    .iter()
                    .find(|id| !ready.contains(*id))
                {
                    return Ok((
                        Some(Err(WgpuRenderError::IncompleteImage(missing))),
                        A::default(),
                    ));
                }
                if let RenderFrameTarget::Image(image) = input.packet.target() {
                    ready.insert(image.image());
                }
                if let RenderFrameTarget::Image(image) = input.packet.target()
                    && !registration_matches(world, input.packet())
                {
                    return Ok((
                        Some(Err(WgpuRenderError::IncompleteImage(image.image()))),
                        A::default(),
                    ));
                }
            }
        }
        let filtered_jobs = selected_images
            .map(|images| retry_jobs(world, jobs, images, &mut needs_fresh_extraction));
        let jobs = filtered_jobs.as_deref().unwrap_or(jobs);
        for (input, target) in jobs {
            if target.is_none()
                && let Err(error) = self.validate_extent(input, input.packet.target().extent())
            {
                return Ok((Some(Err(error)), A::default()));
            }
        }

        let jobs: Vec<_> = jobs
            .iter()
            .map(|&(frame, target)| {
                let mut frame = frame.clone();
                frame.packet.set_submission(
                    submission_id,
                    crate::frame::PresentationEpoch::new(Arc::downgrade(
                        context.unavailable_signal(),
                    ))
                    .with_gpu_epoch(context.epoch().nonzero())
                    .with_window_generation(
                        frame.packet.presentation_window().and_then(|window| {
                            let state = world
                                .get_resource::<nara_window::LifecycleStateMachine>()?
                                .window(window.id)?;
                            Some((
                                state.generation.get(),
                                state.surface_generation,
                                state.geometry_revision,
                            ))
                        }),
                    ),
                );
                (frame, target)
            })
            .collect();
        let frames: Vec<_> = jobs.iter().map(|(frame, _)| frame.packet()).collect();
        self.passes.begin_view_frame(world, &frames);
        let mut leases = SubmissionLeases::default();
        // Validate every graph, submission field update, and the combined lease budget before
        // acquiring any swapchain surface texture, preparing overlays, or recording commands.
        self.plans.ensure_capacity(jobs.len());
        let plans = (|| {
            nara_app::profile_scope!("nara.render.plan");
            context.callbacks().check_submission_capacity()?;
            let submission = self.passes.plan_submission(world, &frames)?;
            leases.backing_bytes =
                submission.check_updates(&mut self.resources, world.id(), context.epoch())?;
            let mut plans = Vec::with_capacity(jobs.len());
            for (frame, target) in &jobs {
                let format = match target {
                    Some(JobTarget::Attached(view)) => view.format,
                    Some(JobTarget::Deferred { format, .. }) => *format,
                    None => match frame.packet.target() {
                        RenderFrameTarget::Image(image) => WgpuImageOutput::format_for(image),
                        RenderFrameTarget::Window(_) => WgpuImageOutput::FORMAT,
                    },
                };
                let plan = self.compile_target_plan(
                    world,
                    frame,
                    format,
                    Some(&submission),
                    requirements
                        .remove(&frame.packet().target().logical_id())
                        .ok_or(WgpuRenderError::InvalidTarget("missing frame requirements"))?,
                )?;
                match &plan {
                    TargetPlan::Graph(graph) => {
                        if target.is_none() {
                            let RenderFrameTarget::Image(image) = frame.packet.target() else {
                                return Err(WgpuRenderError::InvalidTarget(
                                    "missing window attachment for frame",
                                ));
                            };
                            let output = PooledTextureDescriptor::image_output(image);
                            leases.backing_bytes = leases
                                .backing_bytes
                                .saturating_add(output.backing_bytes(false));
                            leases.count += 1;
                        }
                        leases.include_target(
                            graph.graph.slot_descriptors(),
                            context.memoryless_attachments(),
                        );
                    }
                    TargetPlan::Producer(plan) => {
                        leases.backing_bytes =
                            leases.backing_bytes.saturating_add(plan.new_lease_bytes);
                        leases.count = leases
                            .count
                            .checked_add(plan.new_leases)
                            .ok_or(WgpuRenderError::Capacity("image producer leases"))?;
                        self.resources.textures.check_available(leases.count)?;
                    }
                }
                plans.push(plan);
            }
            let budget = self.effective_memory_budget(world);
            self.resources
                .admit_submission_bytes(leases.backing_bytes, budget.max_active_texture_bytes)?;
            self.resources.textures.check_available(leases.count)?;
            self.resources.plan_history(
                context,
                world.id(),
                plans
                    .iter()
                    .filter_map(TargetPlan::graph)
                    .flat_map(|plan| &plan.declaration.history),
            )?;
            let attachments = self.resources.images.attachments.clone();
            Ok((submission, plans, attachments))
        })();
        let (submission_plan, plans, attachment_budget) = match plans {
            Ok(plans) => plans,
            Err(error) => {
                return Ok((Some(Err(self.abort_pre_record_error(error))), A::default()));
            }
        };
        if let Some(budget) = prewarm_budget {
            let progress = match crate::gpu::prewarm::run_slice(budget, || {
                self.passes.step_startup_prewarm(context, Some(1))
            }) {
                Ok(progress) => progress,
                Err(err) => {
                    return Ok((Some(Err(self.abort_pre_record_error(err))), A::default()));
                }
            };
            if let Some(state) = progress.filter(|state| state.blocking != 0) {
                *prewarm = Some(state);
                self.passes.abort_frame();
                return Ok((None, A::default()));
            }
        }
        if let Err(error) = self.passes.prepare_draw_pipelines(context) {
            return Ok((Some(Err(self.abort_pre_record_error(error))), A::default()));
        }
        let needed: Vec<WindowId> = jobs
            .iter()
            .filter_map(|(_, target)| match *target {
                Some(JobTarget::Deferred { window, .. }) => Some(window),
                _ => None,
            })
            .collect();
        let acquired = match acquire(owner, &needed) {
            Ok(acquired) => acquired,
            Err(error) => {
                self.passes.abort_frame();
                return Err(error);
            }
        };
        let views = acquired.create_views();
        let mut active_jobs = Vec::with_capacity(jobs.len());
        let mut active_plans = Vec::with_capacity(plans.len());
        for ((frame, target), plan) in jobs.into_iter().zip(plans) {
            let resolved = match target {
                None => Some(None),
                Some(JobTarget::Attached(view)) => Some(Some(view)),
                Some(JobTarget::Deferred { window, .. }) => {
                    A::target_view(&views, window).map(Some)
                }
            };
            if let Some(view) = resolved {
                active_jobs.push((frame, view));
                active_plans.push(plan);
            } else {
                self.passes.finish_unpresented_target(frame.packet(), false);
            }
        }
        if active_jobs.is_empty() && !commit_empty {
            self.passes.abort_frame();
            drop(active_jobs);
            drop(views);
            return Ok((None, acquired));
        }
        #[cfg(feature = "gpu-resource-stats")]
        let requested = profile::serial_status(world).requested;
        #[cfg(not(feature = "gpu-resource-stats"))]
        let requested = world
            .get_resource::<nara_render_settings::RenderThreadingConfig>()
            .copied()
            .unwrap_or_default()
            .mode;
        #[cfg(feature = "timestamp-support")]
        let profiling = world.get_resource::<crate::gpu::GpuProfilerConfig>();
        #[cfg(feature = "timestamp-support")]
        let profiling = {
            let pass_profiling = profiling.is_some_and(|config| config.pass_profiling)
                || nara_app::with_telemetry!(
                    {
                        world
                            .get_resource::<nara_app::RuntimeTelemetry>()
                            .is_some_and(|t| t.frame.is_some())
                    },
                    false
                );
            #[cfg(feature = "render-diagnostics")]
            let pass_profiling = pass_profiling
                || world
                    .get_resource::<crate::gpu::RenderDiagnostics>()
                    .is_some_and(crate::gpu::RenderDiagnostics::is_enabled);
            (
                pass_profiling,
                profiling.is_some_and(|c| c.scope_profiling),
                profiling.is_some_and(crate::gpu::GpuProfilerConfig::uses_counters),
            )
        };
        self.resources
            .images
            .set_asset_source(world.get_resource::<RuntimeAssetSource>());
        self.resources.scope_history(world.id());

        for (frame, _) in &mut active_jobs {
            if let Some(registration) = frame.packet.image_registration_mut() {
                registration.bind_presentation_to_epoch(context.unavailable_signal());
            }

            frame.routes = frame
                .packet
                .views()
                .iter()
                .map(|v| v.pipeline(world))
                .collect();
            if frame
                .routes
                .iter()
                .any(|route| Some(route) != frame.routes.first())
            {
                for &route in &frame.routes {
                    frame
                        .scoped
                        .entry(route)
                        .or_insert_with(|| frame.packet.for_pipeline(world, route).into_owned());
                }
            }
        }
        let jobs = active_jobs
            .into_iter()
            .map(|(input, target)| {
                (
                    input,
                    target.map(|view| (view.view.clone(), view.format, view.extent)),
                )
            })
            .collect();
        drop(views);
        self.extraction = Some(submission_id);
        Ok((
            Some(Ok(ExtractedPipelinedFrame {
                renderer: self.identity.clone(),
                epoch: context.epoch(),
                pass_revision: self.pass_revision,
                extraction: submission_id,
                jobs,
                active_plans,
                attachment_budget,
                submission_plan,
                prepare_overlays,
                commit_empty,
                needs_fresh_extraction,
                world_id: world.id(),
                requested,
                #[cfg(feature = "timestamp-support")]
                profiling,
                #[cfg(feature = "debug-draw")]
                debug_shadows: world
                    .get_resource::<crate::gpu::DebugDrawLayers>()
                    .is_some_and(|layers| layers.shadow_frustums),
                work: WgpuNativeWorkStats::default(),
            })),
            acquired,
        ))
    }
}

#[test]
fn graph_backing_admission_precedes_checkout_and_counts_physical_slots_once() {
    use wgpu::{TextureFormat, TextureUsages};
    let mut color =
        PooledTextureDescriptor::target(Extent2d::new(64, 32).unwrap(), TextureFormat::Rgba16Float);
    color.mip_level_count = 2;
    let transient = PooledTextureDescriptor {
        mip_level_count: 1,
        sample_count: 4,
        usage: TextureUsages::RENDER_ATTACHMENT | TextureUsages::TRANSIENT_ATTACHMENT,
        ..color
    };
    let mut leases = SubmissionLeases::default();
    leases.include_target(&[color, transient], true);
    leases.include_target(&[color, color], true);
    assert_eq!(leases.count, 3);
    assert_eq!(transient.backing_bytes(true), 0);
    assert_eq!(transient.backing_bytes(false), 65536);
    assert!(matches!(
        GpuFrameResources::check_backing(leases.backing_bytes, Some(40959)),
        Err(WgpuRenderError::ByteBudget {
            requested: 40960,
            used: 0,
            limit: 40959,
            ..
        })
    ));
    GpuFrameResources::check_backing(leases.backing_bytes, Some(40960)).unwrap();
    GpuFrameResources::check_backing(leases.backing_bytes, None).unwrap();
    color.usage |= TextureUsages::COPY_DST;
    leases.include_target(&[color], true);
    leases.include_target(&[color], true);
    assert_eq!(leases.backing_bytes, 81920);
}
