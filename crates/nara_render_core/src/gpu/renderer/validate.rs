use super::*;

pub(super) const PLAN_CACHE_MIN_CAPACITY: usize = 32;

/// LRU cache of compiled frame plans sized for active multi-target working sets.
pub(super) struct FramePlanCache<K, V = K> {
    slots: HashMap<Arc<K>, usize>,
    entries: Vec<Entry<K, V>>,
    oldest: Option<usize>,
    newest: Option<usize>,
    capacity: usize,
}
struct Entry<K, V> {
    key: Arc<K>,
    plan: Arc<V>,
    older: Option<usize>,
    newer: Option<usize>,
}
impl<K, V> Default for FramePlanCache<K, V> {
    fn default() -> Self {
        Self {
            slots: HashMap::new(),
            entries: Vec::new(),
            oldest: None,
            newest: None,
            capacity: PLAN_CACHE_MIN_CAPACITY,
        }
    }
}
impl<K: Eq + std::hash::Hash, V> FramePlanCache<K, V> {
    pub(super) fn ensure_capacity(&mut self, active_targets: usize) {
        self.capacity = self.capacity.max(active_targets);
    }
    fn promote(&mut self, slot: usize) {
        if self.newest == Some(slot) {
            return;
        }
        let Entry { older, newer, .. } = self.entries[slot];
        if let Some(i) = older {
            self.entries[i].newer = newer;
        }
        if let Some(i) = newer {
            self.entries[i].older = older;
        }
        if self.oldest == Some(slot) {
            self.oldest = newer;
        }
        if let Some(i) = self.newest {
            self.entries[i].newer = Some(slot);
        }
        self.entries[slot].older = self.newest;
        self.entries[slot].newer = None;
        self.oldest.get_or_insert(slot);
        self.newest = Some(slot);
    }
    pub(super) fn get(&mut self, key: &K) -> Option<Arc<V>> {
        let slot = *self.slots.get(key)?;
        self.promote(slot);
        Some(self.entries[slot].plan.clone())
    }
    pub(super) fn insert(&mut self, key: Arc<K>, plan: Arc<V>) {
        let slot = if let Some(&slot) = self.slots.get(&key) {
            self.entries[slot].plan = plan;
            slot
        } else if self.entries.len() == self.capacity {
            let slot = self.oldest.expect("full cache");
            let entry = &mut self.entries[slot];
            self.slots.remove(&entry.key);
            entry.key = key.clone();
            entry.plan = plan;
            slot
        } else {
            self.entries.push(Entry {
                key: key.clone(),
                plan,
                older: None,
                newer: None,
            });
            self.entries.len() - 1
        };
        self.slots.insert(key, slot);
        self.promote(slot);
    }
    #[cfg(test)]
    pub(super) fn len(&self) -> usize {
        self.entries.len()
    }
}

impl Renderer {
    /// Resolves image-target dependency order when re-driving redraws on an existing frame.
    pub fn redraw_packets(
        &mut self,
        world: &World,
        frame: &RenderFrame,
    ) -> Result<Option<Vec<RenderFramePacket>>, WgpuRenderError> {
        self.cancel_extraction();
        let context = self.context.clone();
        let _owner = context.owner()?;
        let frames: Vec<_> = frame.packets().iter().collect();
        self.passes
            .begin_frame_extraction(&context, world, &frames, true);
        let inputs = RenderInput::capture_batch(world, frame);
        let requirements = self.inspect_requirements(world, inputs.iter());
        let result = self.resolve_frame_image_order(world, frames.iter().copied(), &requirements);
        self.passes.finish_frame_extraction(false);
        Ok(result?.map(|ordered| {
            ordered
                .into_iter()
                .map(|(index, inputs)| frames[index].clone().with_image_inputs(inputs))
                .collect()
        }))
    }

    pub(super) fn validate_attachment(
        &self,
        input: &RenderInput,
        target: RenderTargetView<'_>,
    ) -> Result<(), WgpuRenderError> {
        if let RenderFrameTarget::Image(image) = input.packet.target()
            && self.passes.producers.contains_key(&image.image())
        {
            return Err(WgpuRenderError::InvalidTarget(
                "persistent producer cannot render to an external attachment",
            ));
        }
        if target.view.texture().sample_count() != 1 {
            return Err(WgpuRenderError::InvalidTarget(
                "external render attachments must be single-sampled",
            ));
        }
        self.validate_extent(input, target.extent)
    }

    pub(super) fn validate_extent(
        &self,
        input: &RenderInput,
        target: Extent2d,
    ) -> Result<(), WgpuRenderError> {
        if target.is_empty() || input.packet.target().extent() != target {
            return Err(WgpuRenderError::InvalidTarget(
                "attachment extent differs from the extracted frame",
            ));
        }
        let limit = self.context.device().limits().max_texture_dimension_2d;
        let too_large = |extent: Extent2d| extent.width > limit || extent.height > limit;
        if too_large(target)
            || input
                .packet
                .world_canvas()
                .is_some_and(|canvas| too_large(canvas.extent()))
        {
            return Err(WgpuRenderError::Capacity("scene attachment size"));
        }
        Ok(())
    }

    pub(super) fn compile_target_plan(
        &mut self,
        world: &World,
        frame: &RenderInput,
        format: wgpu::TextureFormat,
        submission: Option<&SubmissionPlan>,
        requirements: FrameRequirements,
    ) -> Result<TargetPlan, WgpuRenderError> {
        if let RenderFrameTarget::Image(image) = frame.packet.target()
            && let Some(entry) = self.passes.producers.get(&image.image())
        {
            if entry.state.verifying() {
                return Ok(TargetPlan::Producer(Default::default()));
            }
            let mut plan = entry.producer.plan(&super::super::ImagePlanContext {
                world,
                frame: frame.packet(),
                image,
                epoch: self.context.epoch(),
                committed: entry.state.committed.as_ref().map(|(output, _)| output),
            })?;
            if entry.state.committed.is_none() {
                let fallback = crate::gpu::ImageProducerPlan::outputs(image, 1);
                plan.new_leases = plan.new_leases.max(1);
                plan.new_lease_bytes = plan.new_lease_bytes.max(fallback.new_lease_bytes);
            }
            return Ok(TargetPlan::Producer(plan));
        }
        let declaration = FrameDeclaration::new(
            world,
            frame,
            &self.context,
            format,
            &mut self.passes,
            submission,
            requirements,
        )?;
        if let Some(plan) = self.plans.get(&declaration) {
            return Ok(TargetPlan::Graph(plan));
        }
        let plan = declaration.compile()?;
        for slot in plan.graph.slot_descriptors() {
            slot.validate_on(&self.context)?;
        }
        let plan = Arc::new(plan);
        self.plans
            .insert(plan.declaration.clone(), Arc::clone(&plan));
        Ok(TargetPlan::Graph(plan))
    }

    pub(super) fn inspect_requirements<'a>(
        &self,
        world: &World,
        inputs: impl Iterator<Item = &'a RenderInput>,
    ) -> HashMap<RenderTarget, FrameRequirements> {
        inputs
            .map(|input| {
                (
                    input.packet().target().logical_id(),
                    FrameRequirements::inspect(world, input, &self.context, &self.passes),
                )
            })
            .collect()
    }

    pub(super) fn resolve_frame_image_order<'a>(
        &mut self,
        world: &World,
        packets: impl Iterator<Item = &'a RenderFramePacket> + Clone,
        requirements: &HashMap<RenderTarget, FrameRequirements>,
    ) -> Result<Option<FrameImageOrder>, WgpuRenderError> {
        let mut reads = Vec::new();
        let mut seen = HashSet::new();
        for frame in packets.clone() {
            if let RenderFrameTarget::Image(image) = frame.target()
                && let Some(entry) = self.passes.producers.get_mut(&image.image())
            {
                if !frame.views().is_empty() || !frame.image_inputs().is_empty() {
                    return Err(WgpuRenderError::InvalidTarget(
                        "persistent image must be a source without scene views",
                    ));
                }
                if ((entry.state.registration.is_some() || entry.state.committed.is_some())
                    && entry.state.registration.as_ref() != frame.image_registration())
                    || entry
                        .state
                        .committed
                        .as_ref()
                        .is_some_and(|(output, packet)| {
                            !output.matches_target(&self.context, image)
                                || packet.image_registration().is_some_and(|r| !r.is_live())
                        })
                {
                    entry.clear();
                }
            }
            let consumer = frame.target().logical_id();
            self.passes.frame_image_reads(
                world,
                frame,
                &self.context,
                &requirements[&consumer].shared_consumers,
                |producer| {
                    let dependency = RenderTargetDependency { producer, consumer };
                    if seen.insert(dependency) {
                        reads.push(dependency);
                    }
                },
            )?;
        }
        if reads.is_empty() {
            return Ok(None);
        }
        Ok(Some(order_target_dependencies(
            packets,
            reads.into_iter().map(Ok),
        )?))
    }
}

type FrameImageOrder = Vec<(usize, Vec<RenderImagePacket>)>;
