use super::*;

impl ViewGraph<'_> {
    /// Whether a compiled submission pass publishes this texture before destination recording.
    pub fn has_submission_texture(&self, key: GraphResourceKey) -> bool {
        self.submission.is_some_and(|plan| plan.has_texture(key))
    }

    pub fn has_submission_textures(&self) -> bool {
        self.submission.is_some_and(|plan| !plan.is_empty())
    }

    /// Imports a published texture as a read-only input to this destination's graph.
    pub fn submission_texture(&mut self, key: GraphResourceKey) -> Option<GraphTextureHandle> {
        if !self.has_submission_texture(key) {
            return None;
        }
        let resource = if let Some(&(_, resource)) =
            self.submission_textures.iter().find(|entry| entry.0 == key)
        {
            resource
        } else {
            let resource = self.graph.import_read_only(key.name);
            self.submission_textures.push((key, resource));
            resource
        };
        Some(GraphTextureHandle { resource, key })
    }

    /// Declares a group of ping-pong histories required by this view's nodes.
    /// Optional groups are admitted together and may fall back without temporal accumulation.
    pub fn history_textures(
        &mut self,
        requests: impl IntoIterator<Item = (&'static str, PooledTextureDescriptor)>,
        optional: bool,
    ) {
        self.history.push(history_group(
            self.packet,
            self.packet.views()[self.view].id,
            requests,
            optional,
        ));
    }

    /// Runs camera effects that consume the opaque raster before transparent geometry.
    pub fn process_opaque_color(
        &mut self,
        color: GraphTextureHandle,
        reads: &[(&str, GraphTextureHandle)],
    ) -> Result<GraphTextureHandle, WgpuRenderError> {
        let mut result = color;
        for candidate in self.effects.iter().filter(|effect| {
            effect.view == Some(self.view) && effect.stage == PostProcessStage::BeforeTransparent
        }) {
            let Some(effect) = candidate.resolve_reads(|label| {
                reads
                    .iter()
                    .find(|(name, _)| *name == label)
                    .map(|(_, handle)| handle.resource)
                    .or_else(|| shared_resource(self.shared_transients, label, Some(self.view)))
            })?
            else {
                continue;
            };
            self.history.extend(candidate.history.clone());
            let (resource, pass) = append_effect(
                self.graph,
                result.resource,
                self.last.as_slice(),
                &effect,
                Some(self.view),
            );
            self.last = Some(pass);
            result = GraphTextureHandle {
                resource,
                key: color.key,
            };
        }
        Ok(result)
    }

    pub const fn device(&self) -> &wgpu::Device {
        self.device
    }

    pub const fn extent(&self) -> Extent2d {
        self.extent
    }

    pub const fn format(&self) -> wgpu::TextureFormat {
        self.format
    }

    /// An isolated camera draws into its own layer before viewport composition.
    pub const fn is_isolated(&self) -> bool {
        self.isolated
    }

    pub const fn view_index(&self) -> usize {
        self.view
    }

    /// Index within the pipeline-specific packet passed to extraction and recording.
    pub const fn pipeline_view_index(&self) -> usize {
        self.pipeline_view_index
    }

    pub const fn has_view_overlays(&self) -> bool {
        self.has_overlays
    }

    pub const fn scene_color(&self) -> GraphTextureHandle {
        GraphTextureHandle {
            resource: self.color,
            key: GraphResourceKey::SCENE_COLOR,
        }
    }

    /// Publishes the latest version of the shared scene color attachment.
    /// A version of another attachment rejects the frame plan.
    pub fn set_scene_color(&mut self, color: GraphTextureHandle) {
        self.replaced_scene |= !self.graph.same_root(self.color, color.resource);
        self.color = color.resource;
    }

    /// Supplies the version of view depth read by subsequent overlays.
    pub fn set_view_depth(&mut self, depth: GraphTextureHandle) {
        self.depth = Some(depth.resource);
    }

    pub fn transient(
        &mut self,
        key: GraphResourceKey,
        descriptor: PooledTextureDescriptor,
    ) -> GraphTextureHandle {
        GraphTextureHandle {
            resource: self.graph.transient(key.name, descriptor.normalized()),
            key,
        }
    }

    /// Whether an active post-process plan requests this named view attachment.
    pub fn has_shared_transient_consumer(&self, label: &'static str) -> bool {
        self.shared_consumers.contains(&label)
    }

    /// Whether an effect needs this view's opaque version before transparency.
    pub fn has_opaque_consumer(&self, label: &'static str) -> bool {
        self.effects.iter().any(|effect| {
            effect.view == Some(self.view)
                && effect.stage == PostProcessStage::BeforeTransparent
                && (effect.labels.contains(&label)
                    || effect.optional_label == Some(label)
                    || effect.view_demands.contains(&label))
        })
    }

    fn shared_scope(&self, label: &'static str) -> Option<usize> {
        let reconstruction_input = self.plan.reconstruction
            != crate::gpu::ReconstructionMode::Identity
            && matches!(
                label,
                crate::gpu::post_process::DEPTH_LABEL
                    | crate::gpu::post_process::VELOCITY_LABEL
                    | crate::gpu::post_process::NORMAL_LABEL
            );
        (reconstruction_input
            || (self.isolated
                && self.shared_consumers.contains(&label)
                && !self.target_consumers.contains(&label)))
        .then_some(self.view)
    }

    /// Whether a preceding declaration scheduled a writer for the named attachment.
    pub fn has_shared_transient_producer(&self, label: &'static str) -> bool {
        self.shared_transients.iter().any(|entry| {
            entry.label == label
                && entry.scope == self.shared_scope(label)
                && !entry.writers.is_empty()
        })
    }

    /// Declares or reuses the attachment with this shared label on the current target.
    /// When the returned flag is true, declare its first producer. Reusing the label returns
    /// the latest written version. To update it in place, write a `next_version` of that ID.
    ///
    /// # Errors
    ///
    /// Returns [`WgpuRenderError::InvalidTarget`] if the label already has a different descriptor.
    pub fn shared_transient(
        &mut self,
        label: &'static str,
        key: GraphResourceKey,
        descriptor: PooledTextureDescriptor,
    ) -> Result<(GraphTextureHandle, bool), WgpuRenderError> {
        let descriptor = descriptor.normalized();
        let scope = self.shared_scope(label);
        if let Some(shared) = self
            .shared_transients
            .iter()
            .find(|shared| shared.label == label && shared.scope == scope)
        {
            if shared.descriptor != descriptor {
                return Err(WgpuRenderError::InvalidTarget(
                    "shared transient uses conflicting texture descriptors",
                ));
            }
            return Ok((
                GraphTextureHandle {
                    resource: shared.resource,
                    key,
                },
                shared.writers.is_empty(),
            ));
        }
        let resource = self.graph.transient(label, descriptor);
        self.shared_transients.push(SharedTransient {
            label,
            descriptor,
            resource,
            writers: Vec::new(),
            scope,
        });
        Ok((GraphTextureHandle { resource, key }, true))
    }

    pub fn next_version(&mut self, previous: GraphTextureHandle) -> GraphTextureHandle {
        GraphTextureHandle {
            resource: self.graph.next_version(previous.resource),
            ..previous
        }
    }

    /// Schedules a view step that reads the completed scene color after the view's overlays.
    pub fn read_final_color(&mut self, id: PassId, step: ViewStepId) {
        self.final_color_reads.push((id, step));
    }

    /// A view records its steps in declaration order within the destination's graph.
    pub fn add_pass(
        &mut self,
        id: PassId,
        step: ViewStepId,
        reads: &[GraphTextureHandle],
        writes: &[GraphTextureHandle],
    ) {
        self.add_typed_pass(id, step, RenderGraphPassKind::View, reads, writes);
    }

    pub(super) fn add_typed_pass(
        &mut self,
        id: PassId,
        step: ViewStepId,
        kind: RenderGraphPassKind,
        reads: &[GraphTextureHandle],
        writes: &[GraphTextureHandle],
    ) {
        let keys_start = self.keys.len();
        for handles in [reads, writes] {
            self.invalid_bindings |= handles.iter().enumerate().any(|(index, handle)| {
                handles[..index].iter().any(|other| other.key == handle.key)
            });
            self.keys.extend(handles.iter().map(|handle| handle.key));
        }
        let reads: Vec<_> = reads.iter().map(|handle| handle.resource).collect();
        let writes: Vec<_> = writes.iter().map(|handle| handle.resource).collect();
        self.append(
            id,
            FrameNode::View {
                view: self.view,
                pipeline: self.pipeline,
                step,
                kind,
                keys_start,
                scene: self.scene,
            },
            &reads,
            &writes,
        );
    }

    pub(super) fn append(
        &mut self,
        id: PassId,
        node: FrameNode,
        reads: &[ResourceId],
        writes: &[ResourceId],
    ) {
        if let Some(mask) = self.pending_mask
            && writes.contains(&mask.output().texture.resource)
        {
            self.invalid_bindings |= mask
                .previous()
                .is_some_and(|p| !reads.contains(&p.texture.resource));
            self.reactive = Some(mask.output());
            self.pending_mask = None;
        }
        for entry in &mut *self.shared_transients {
            if let Some(resource) = writes
                .iter()
                .rev()
                .find(|&&resource| self.graph.same_root(entry.resource, resource))
            {
                entry.resource = *resource;
                if entry.writers.last() != Some(&self.view) {
                    entry.writers.push(self.view);
                }
            }
        }
        self.last = Some(
            self.graph
                .add_pass(id, node, reads, writes, self.last.as_slice()),
        );
    }

    pub(super) fn clear(&mut self, preserve_outside: bool) {
        let next = self.graph.next_version(self.color);
        let previous = (preserve_outside && self.last.is_some()).then_some(self.color);
        self.append(
            PassId("nara.view.clear"),
            FrameNode::Clear(Some(self.view)),
            previous.as_slice(),
            &[next],
        );
        self.color = next;
    }

    pub(super) fn overlay(
        &mut self,
        overlay: usize,
        id: PassId,
        scratch: &[PooledTextureDescriptor],
        reactive: bool,
    ) -> Result<(), WgpuRenderError> {
        let next = self.graph.next_version(self.color);
        let mut writes = vec![next];
        let mut reads = vec![self.color];
        reads.extend(self.depth);
        append_overlay_scratch(self.graph, &mut writes, scratch);
        let mask = if reactive {
            self.final_reactive_mask()?;
            let write = self.reactive_mask_write()?;
            reads.extend(write.previous().map(|p| p.texture.resource));
            writes.push(write.output().texture.resource);
            let index = self.extras.overlays.len();
            self.extras.overlays.push(write);
            Some(index)
        } else {
            None
        };
        self.append(
            id,
            FrameNode::ViewOverlay {
                mask,
                view: self.view,
                overlay,
                depth: self.depth.is_some(),
            },
            &reads,
            &writes,
        );
        self.color = next;
        Ok(())
    }
}

impl crate::gpu::RenderPassContext<'_> {
    /// Whether extra render pass boundaries may be introduced for subpass timing.
    pub fn profiles_subpasses(&self) -> bool {
        #[cfg(feature = "timestamp-support")]
        {
            self.timing
                .as_deref()
                .is_some_and(|t| t.profiles_subpasses())
        }
        #[cfg(not(feature = "timestamp-support"))]
        {
            false
        }
    }

    /// Match a worker interval when using the serial implementation of a step.
    /// Without subpass profiling this emits no extra commands or debug groups.
    pub fn record_sampled_scope<R>(
        &mut self,
        _label: &'static str,
        record: impl FnOnce(&mut Self) -> R,
    ) -> R {
        if self.profiles_subpasses() {
            return self.record_scope(_label, record);
        }
        record(self)
    }
}

#[cfg(not(target_family = "wasm"))]
pub(in crate::gpu) use parallel::ParallelCommandBatch;
#[cfg(not(target_family = "wasm"))]
pub use parallel::ParallelCommandEncoder;

#[cfg(not(target_family = "wasm"))]
mod parallel {
    use super::*;
    #[cfg(feature = "timestamp-support")]
    use crate::gpu::timing::{CompletedParallelTiming, ParallelTimestampRange, TimestampRecording};
    use crate::gpu::{
        RenderPassContext, WgpuNativeWorkStats, debug,
        debug::ScopeContext,
        work::{merge_work_stats, record_with_work_scope},
    };

    /// Pass encoder shared by worker jobs and their serial fallback.
    pub struct ParallelCommandEncoder<'a> {
        encoder: &'a mut wgpu::CommandEncoder,
        #[cfg(feature = "timestamp-support")]
        timing: Option<ParallelTiming<'a>>,
    }

    #[cfg(feature = "timestamp-support")]
    enum ParallelTiming<'a> {
        Worker(&'a mut ParallelTimestampRange),
        Serial(&'a mut TimestampRecording),
    }

    #[cfg(feature = "timestamp-support")]
    impl ParallelTiming<'_> {
        fn allocate_pass_timestamps(&mut self) -> Option<(&wgpu::QuerySet, u32, u32)> {
            match self {
                Self::Worker(range) => range.allocate_pass_timestamps(),
                Self::Serial(recording) => recording.allocate_pass_timestamps(),
            }
        }
    }

    crate::gpu::descriptor::impl_pass_encoder!(ParallelCommandEncoder<'_>);

    impl ParallelCommandEncoder<'_> {
        /// Access non-pass commands such as texture copies.
        pub fn encoder(&mut self) -> &mut wgpu::CommandEncoder {
            self.encoder
        }
        pub fn insert_debug_marker(&mut self, label: &str) {
            self.encoder.insert_debug_marker(label);
        }
    }

    // Only renderers with the tasks feature provide a scoped compute pool.
    type Dispatch = for<'a> fn(Vec<Box<dyn FnOnce() + Send + 'a>>);
    type Record<'a, T> =
        Box<dyn FnOnce(&mut ParallelCommandEncoder<'_>) -> Result<T, WgpuRenderError> + Send + 'a>;
    const MIN_COMMANDS: usize = 32;

    struct Job<'a, T> {
        label: &'static str,
        record: Record<'a, T>,
        #[cfg(feature = "timestamp-support")]
        range: Option<ParallelTimestampRange>,
    }

    struct Completed<T> {
        buffer: wgpu::CommandBuffer,
        value: T,
        stats: WgpuNativeWorkStats,
        #[cfg(feature = "timestamp-support")]
        timing: Option<CompletedParallelTiming>,
    }

    impl<'a, T> Job<'a, T> {
        fn new(
            _context: &mut RenderPassContext<'_>,
            label: &'static str,
            record: Record<'a, T>,
        ) -> Self {
            Self {
                label,
                record,
                #[cfg(feature = "timestamp-support")]
                range: _context
                    .scope_parts()
                    .timing
                    .and_then(|t| t.reserve_parallel_range(label)),
            }
        }

        fn run(self, device: &wgpu::Device) -> Result<Completed<T>, WgpuRenderError> {
            let (result, stats) = record_with_work_scope(device, || {
                let mut encoder = debug::create_command_encoder(device, "nara_parallel_pass");
                #[cfg(feature = "timestamp-support")]
                let mut range = self.range;
                #[cfg(feature = "timestamp-support")]
                if let Some(range) = &mut range {
                    range.begin(&mut encoder);
                }
                let value = debug::encoder_group(&mut encoder, self.label, |encoder| {
                    (self.record)(&mut ParallelCommandEncoder {
                        encoder,
                        #[cfg(feature = "timestamp-support")]
                        timing: range.as_mut().map(ParallelTiming::Worker),
                    })
                })?;
                #[cfg(feature = "timestamp-support")]
                let timing = range.map(|range| range.finish(&mut encoder));
                Ok::<_, WgpuRenderError>((
                    encoder.finish(),
                    value,
                    #[cfg(feature = "timestamp-support")]
                    timing,
                ))
            });
            #[cfg(feature = "timestamp-support")]
            let (buffer, value, timing) = result?;
            #[cfg(not(feature = "timestamp-support"))]
            let (buffer, value) = result?;
            Ok(Completed {
                buffer,
                value,
                stats,
                #[cfg(feature = "timestamp-support")]
                timing,
            })
        }
    }

    // Each task borrows a different result slot. Neither scheduling nor completion
    // order influences submission, error selection, timing indices or counters.
    fn run<T: Send>(
        device: &wgpu::Device,
        dispatch: Dispatch,
        jobs: Vec<Job<'_, T>>,
    ) -> Result<Vec<Completed<T>>, WgpuRenderError> {
        let mut slots: Vec<_> = (0..jobs.len()).map(|_| None).collect();
        dispatch(
            jobs.into_iter()
                .zip(&mut slots)
                .map(|(job, slot)| {
                    Box::new(move || *slot = Some(job.run(device))) as Box<dyn FnOnce() + Send>
                })
                .collect(),
        );
        slots
            .into_iter()
            .map(|slot| {
                slot.ok_or(WgpuRenderError::InvalidTarget(
                    "incomplete parallel recording",
                ))?
            })
            .collect()
    }

    #[derive(Default)]
    pub(in crate::gpu) struct ParallelCommandBatch {
        buffers: Vec<wgpu::CommandBuffer>,
        views: Vec<(usize, Job<'static, usize>)>,
        dispatch: Option<Dispatch>,
        stats: WgpuNativeWorkStats,
        encoders: u32,
    }

    impl ParallelCommandBatch {
        // A panic can leave a split encoder without its prefix. Reject the entire recording.
        pub(in crate::gpu) fn lock(
            batch: &std::sync::Mutex<Self>,
        ) -> Result<std::sync::MutexGuard<'_, Self>, WgpuRenderError> {
            batch
                .lock()
                .map_err(|_| WgpuRenderError::Validation("parallel command batch poisoned".into()))
        }

        fn split(&mut self, context: &mut RenderPassContext<'_>) {
            let next = debug::create_command_encoder(context.device, "nara_frame_continuation");
            self.buffers
                .push(std::mem::replace(context.encoder, next).finish());
        }

        fn merge<T>(&mut self, _context: &mut RenderPassContext<'_>, job: Completed<T>) -> T {
            self.buffers.push(job.buffer);
            merge_work_stats(&mut self.stats, job.stats);
            #[cfg(feature = "timestamp-support")]
            if let Some(scope) = job.timing {
                _context
                    .scope_parts()
                    .timing
                    .expect("reserved timestamp recorder")
                    .merge_parallel_scope(scope);
            }
            job.value
        }

        pub(in crate::gpu) fn finish(
            mut self,
            context: &mut RenderPassContext<'_>,
        ) -> Result<(Vec<wgpu::CommandBuffer>, u32, WgpuNativeWorkStats), WgpuRenderError> {
            if let Some(dispatch) = self.dispatch {
                let (positions, jobs): (Vec<_>, Vec<_>) =
                    std::mem::take(&mut self.views).into_iter().unzip();
                let completed = if jobs.len() == 1 {
                    vec![jobs.into_iter().next().unwrap().run(context.device)?]
                } else {
                    self.encoders += jobs.len() as u32;
                    run(context.device, dispatch, jobs)?
                };
                // Interleave deferred views with the serial prefixes and cascade batches.
                let mut prefixes = std::mem::take(&mut self.buffers).into_iter();
                let mut previous = 0;
                for (position, job) in positions.into_iter().zip(completed) {
                    self.buffers
                        .extend(prefixes.by_ref().take(position - previous));
                    previous = position;
                    let draws = self.merge(context, job);
                    context.record_draw_calls(draws);
                }
                self.buffers.extend(prefixes);
            }
            Ok((self.buffers, self.encoders, self.stats))
        }
    }

    impl ViewPassResources<'_> {
        /// Check the threshold before constructing costly worker snapshots.
        pub fn can_record_parallel(&self, independent: usize, commands: usize) -> bool {
            self.commands.is_some() && independent >= 2 && commands >= MIN_COMMANDS
        }

        /// Record disjoint layers now, borrowing prepared state through the pool scope.
        /// Call at the top level of a view step, outside nested debug groups. None
        /// leaves the encoder untouched and asks the owner to use its serial path.
        pub fn record_parallel<T: Send>(
            &self,
            context: &mut RenderPassContext<'_>,
            labels: &[&'static str],
            commands: usize,
            dispatch: Dispatch,
            record: impl Fn(usize, &mut ParallelCommandEncoder<'_>) -> Result<T, WgpuRenderError> + Sync,
        ) -> Result<Option<Vec<T>>, WgpuRenderError> {
            let Some(batch) = self
                .commands
                .filter(|_| self.can_record_parallel(labels.len(), commands))
            else {
                return Ok(None);
            };
            let record = &record;
            let jobs = labels
                .iter()
                .enumerate()
                .map(|(i, &label)| {
                    Job::new(context, label, Box::new(move |encoder| record(i, encoder)))
                })
                .collect();
            let completed = run(context.device, dispatch, jobs)?;
            let mut batch = ParallelCommandBatch::lock(batch)?;
            batch.split(context);
            batch.encoders += completed.len() as u32;
            Ok(Some(
                completed
                    .into_iter()
                    .map(|job| batch.merge(context, job))
                    .collect(),
            ))
        }

        /// Defer an immutable camera draw list to the target's same-frame recording wave.
        /// The owner must identify at least two eligible views. GPU dependencies and
        /// aliased attachments remain ordered by the original compiled pass sequence.
        /// Call outside nested encoder groups. Return the actual number of draws.
        pub fn record_view_commands(
            &self,
            context: &mut RenderPassContext<'_>,
            label: &'static str,
            eligible_views: usize,
            commands: usize,
            dispatch: Dispatch,
            record: impl FnOnce(&mut ParallelCommandEncoder<'_>) -> Result<usize, WgpuRenderError>
            + Send
            + 'static,
        ) -> Result<(), WgpuRenderError> {
            let Some(batch) = self
                .commands
                .filter(|_| eligible_views >= 2 && commands >= MIN_COMMANDS / 2)
            else {
                let draws = context.record_scope(label, |context| {
                    let parts = context.scope_parts();
                    record(&mut ParallelCommandEncoder {
                        encoder: parts.encoder,
                        #[cfg(feature = "timestamp-support")]
                        timing: parts.timing.map(ParallelTiming::Serial),
                    })
                })?;
                context.record_draw_calls(draws);
                return Ok(());
            };
            let job = Job::new(context, label, Box::new(record));
            let mut batch = ParallelCommandBatch::lock(batch)?;
            batch.split(context);
            let position = batch.buffers.len();
            batch.views.push((position, job));
            batch.dispatch = Some(dispatch);
            Ok(())
        }
    }

    #[test]
    fn poisoned_batch_cannot_publish_partial_commands() {
        let batch = std::sync::Mutex::new(ParallelCommandBatch::default());
        let _ = std::panic::catch_unwind(|| {
            let _guard = ParallelCommandBatch::lock(&batch).unwrap();
            panic!("interrupted recording");
        });
        assert!(matches!(
            ParallelCommandBatch::lock(&batch),
            Err(WgpuRenderError::Validation(_))
        ));
    }
}
