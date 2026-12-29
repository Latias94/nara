use super::*;
use crate::{
    ExtractedView,
    gpu::{ComputeBuffer, RenderPassContext, RenderViewPass},
};

/// Ordered phases of a custom view pipeline. Camera post-processing follows Overlay.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum RenderPhase {
    Opaque,
    Transparent,
    Overlay,
}

/// Reverse-Z depth access. The first writer clears the attachment in its draw callback.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum DepthUsage {
    #[default]
    None,
    Read,
    Write,
}

/// Depth binding shared by geometry and fullscreen callbacks.
pub const FEATURE_DEPTH: GraphResourceKey = GraphResourceKey::new("nara.view", "depth");
const COLOR: GraphResourceKey = GraphResourceKey::SCENE_COLOR;

/// A draw into the view color or a named, view-sized color attachment.
pub struct GeometryFeatureSpec {
    id: PassId,
    phase: RenderPhase,
    target: GraphResourceKey,
    depth: DepthUsage,
    reads: Vec<GraphResourceKey>,
}

impl GeometryFeatureSpec {
    pub fn new(name: &'static str, phase: RenderPhase) -> Self {
        Self {
            id: PassId(name),
            phase,
            target: COLOR,
            depth: DepthUsage::None,
            reads: Vec::new(),
        }
    }
    pub fn target(mut self, key: GraphResourceKey) -> Self {
        self.target = key;
        self
    }
    pub fn depth(mut self, usage: DepthUsage) -> Self {
        self.depth = usage;
        self
    }
    pub fn read(mut self, key: GraphResourceKey) -> Self {
        self.reads.push(key);
        self
    }
}

/// A fullscreen draw sampling scene color. The output defaults to a fresh scene
/// color version, so a shader never samples its own render attachment.
pub struct FullscreenEffectSpec {
    id: PassId,
    phase: RenderPhase,
    reads: Vec<GraphResourceKey>,
    output: GraphResourceKey,
}

impl FullscreenEffectSpec {
    pub fn after(name: &'static str, phase: RenderPhase) -> Self {
        Self {
            id: PassId(name),
            phase,
            reads: vec![COLOR],
            output: COLOR,
        }
    }
    pub fn depth(self) -> Self {
        self.aux(FEATURE_DEPTH)
    }
    pub fn aux(mut self, key: GraphResourceKey) -> Self {
        self.reads.push(key);
        self
    }
    pub fn output(mut self, key: GraphResourceKey) -> Self {
        self.output = key;
        self
    }
}

/// Dispatch with named texture inputs and view-sized storage texture outputs.
/// Reading and writing a texture key uses separate allocations. Storage buffers
/// imported with [`FeaturePipeline::storage`] are updated in place.
pub struct ComputeFeatureSpec {
    id: PassId,
    phase: RenderPhase,
    after: bool,
    reads: Vec<GraphResourceKey>,
    writes: Vec<(GraphResourceKey, wgpu::TextureFormat)>,
    buffers: Vec<GraphResourceKey>,
}

impl ComputeFeatureSpec {
    pub fn before(name: &'static str, phase: RenderPhase) -> Self {
        Self {
            id: PassId(name),
            phase,
            after: false,
            reads: Vec::new(),
            writes: Vec::new(),
            buffers: Vec::new(),
        }
    }
    pub fn after(name: &'static str, phase: RenderPhase) -> Self {
        Self {
            after: true,
            ..Self::before(name, phase)
        }
    }
    pub fn read(mut self, key: GraphResourceKey) -> Self {
        self.reads.push(key);
        self
    }
    /// Update an imported storage buffer. Also declare a read to consume its previous value.
    pub fn write_buffer(mut self, key: GraphResourceKey) -> Self {
        self.buffers.push(key);
        self
    }
    pub fn write(mut self, key: GraphResourceKey, format: wgpu::TextureFormat) -> Self {
        self.writes.push((key, format));
        self
    }
}

enum Spec {
    Draw(GeometryFeatureSpec),
    Effect(FullscreenEffectSpec),
    Dispatch(ComputeFeatureSpec),
}

impl Spec {
    fn order(&self) -> (RenderPhase, u8) {
        match self {
            Self::Draw(s) => (s.phase, 1),
            Self::Effect(s) => (s.phase, 2),
            Self::Dispatch(s) => (s.phase, if s.after { 2 } else { 0 }),
        }
    }
    fn id(&self) -> PassId {
        match self {
            Self::Draw(s) => s.id,
            Self::Effect(s) => s.id,
            Self::Dispatch(s) => s.id,
        }
    }
}

#[cfg(not(target_family = "wasm"))]
type Callback = dyn FnMut(&mut RenderPassContext<'_>, ViewPassResources<'_>) -> Result<(), WgpuRenderError>
    + Send;
#[cfg(target_family = "wasm")]
type Callback =
    dyn FnMut(&mut RenderPassContext<'_>, ViewPassResources<'_>) -> Result<(), WgpuRenderError>;

/// Register with RenderPassRegistry::register_view_pass for a custom camera pipeline.
/// Equal phase positions retain registration order. Reads must follow their producer.
/// Raster callbacks receive the declared output as context.target. Use the named
/// bindings to sample inputs or attach depth. Scope draws to the active viewport.
///
/// ```no_run
/// # use nara_render_core::{ViewPipelineId, gpu::*};
/// # fn setup(registry: &mut RenderPassRegistry, pipeline: wgpu::RenderPipeline) -> Result<(), WgpuRenderError> {
/// let mut features = FeaturePipeline::default();
/// features.geometry(GeometryFeatureSpec::new("rocks", RenderPhase::Opaque), move |ctx, _| {
///     let mut pass = ctx.begin_color_pass("nara_rocks", wgpu::LoadOp::Load);
///     pass.set_pipeline(&pipeline);
///     pass.draw(0..3, 0..1);
///     Ok(())
/// })?;
/// registry.register_view_pass(ViewPipelineId::new("island"), features)?;
/// # Ok(()) }
/// ```
#[derive(Default)]
pub struct FeaturePipeline {
    steps: Vec<(Spec, Box<Callback>)>,
    buffers: Vec<(GraphResourceKey, ComputeBuffer)>,
}

impl FeaturePipeline {
    /// Import persistent storage for compute and raster steps. Declare reads with
    /// the same key and obtain the buffer from [`ViewPassResources::storage`].
    pub fn storage(
        &mut self,
        key: GraphResourceKey,
        buffer: ComputeBuffer,
    ) -> Result<(), WgpuRenderError> {
        if key == COLOR
            || key == FEATURE_DEPTH
            || !buffer
                .buffer()
                .usage()
                .contains(wgpu::BufferUsages::STORAGE)
            || self
                .buffers
                .iter()
                .any(|(k, b)| *k == key || b.buffer() == buffer.buffer())
        {
            return Err(WgpuRenderError::InvalidTarget(
                "invalid or duplicate feature storage buffer",
            ));
        }
        self.buffers.push((key, buffer));
        Ok(())
    }

    fn register(&mut self, spec: Spec, callback: Box<Callback>) -> Result<(), WgpuRenderError> {
        if self.steps.iter().any(|(s, _)| s.id() == spec.id()) {
            return Err(crate::graph::GraphError::DuplicatePass(spec.id()).into());
        }
        let index = self
            .steps
            .partition_point(|(s, _)| s.order() <= spec.order());
        self.steps.insert(index, (spec, callback));
        Ok(())
    }

    pub fn geometry(
        &mut self,
        spec: GeometryFeatureSpec,
        draw: impl FnMut(
            &mut RenderPassContext<'_>,
            ViewPassResources<'_>,
        ) -> Result<(), WgpuRenderError>
        + crate::gpu::post_process::MaybeSend
        + 'static,
    ) -> Result<(), WgpuRenderError> {
        self.register(Spec::Draw(spec), Box::new(draw))
    }
    pub fn fullscreen(
        &mut self,
        spec: FullscreenEffectSpec,
        draw: impl FnMut(
            &mut RenderPassContext<'_>,
            ViewPassResources<'_>,
        ) -> Result<(), WgpuRenderError>
        + crate::gpu::post_process::MaybeSend
        + 'static,
    ) -> Result<(), WgpuRenderError> {
        self.register(Spec::Effect(spec), Box::new(draw))
    }
    pub fn compute(
        &mut self,
        spec: ComputeFeatureSpec,
        dispatch: impl FnMut(
            &mut RenderPassContext<'_>,
            ViewPassResources<'_>,
        ) -> Result<(), WgpuRenderError>
        + crate::gpu::post_process::MaybeSend
        + 'static,
    ) -> Result<(), WgpuRenderError> {
        self.register(Spec::Dispatch(spec), Box::new(dispatch))
    }
}

impl RenderViewPass for FeaturePipeline {
    #[cfg(not(target_family = "wasm"))]
    fn pipelined_transfer(&self) -> Option<crate::gpu::post_process::RenderViewPassTransfer> {
        Some(|pass| {
            let pass: Box<dyn std::any::Any> = pass;
            pass.downcast::<Self>().expect("registered pass type")
        })
    }

    fn requires_linear_scene(&self) -> bool {
        true
    }

    fn plan(&self, graph: &mut ViewGraph<'_>, view: &ExtractedView) -> Result<(), WgpuRenderError> {
        if !matches!(view.load, ViewLoadOp::Load) {
            graph.clear(matches!(view.load, ViewLoadOp::ClearViewport(_)));
        }
        let mut scene = graph.scene_color();
        let mut slots = HashMap::from([(COLOR, scene)]);
        for (key, _) in &self.buffers {
            slots.insert(
                *key,
                GraphTextureHandle {
                    resource: graph.graph.import(key.name),
                    key: *key,
                },
            );
        }
        let is_buffer = |key| self.buffers.iter().any(|(k, _)| *k == key);
        let color = PooledTextureDescriptor::target(graph.extent(), graph.format());
        for phase in [
            RenderPhase::Opaque,
            RenderPhase::Transparent,
            RenderPhase::Overlay,
        ] {
            for (spec, _) in self.steps.iter().filter(|(s, _)| s.order().0 == phase) {
                let (kind, inputs) = match spec {
                    Spec::Draw(s) => (RenderGraphPassKind::Geometry, &s.reads),
                    Spec::Effect(s) => (RenderGraphPassKind::Fullscreen, &s.reads),
                    Spec::Dispatch(s) => (RenderGraphPassKind::Compute, &s.reads),
                };
                let mut reads = Vec::new();
                let mut writes = Vec::new();
                for key in inputs {
                    reads.push(*slots.get(key).ok_or_else(|| {
                        WgpuRenderError::Validation(format!(
                            "{} reads unbound {key:?}",
                            spec.id().0
                        ))
                    })?);
                }
                match spec {
                    Spec::Draw(s) => {
                        if s.target == FEATURE_DEPTH
                            || is_buffer(s.target)
                            || inputs.contains(&s.target)
                        {
                            return Err(WgpuRenderError::InvalidTarget(
                                "invalid geometry color attachment",
                            ));
                        }
                        let mut attachment = |key, desc| {
                            if let Some(&old) = slots.get(&key) {
                                reads.push(old);
                                graph.next_version(old)
                            } else {
                                graph.transient(key, desc)
                            }
                        };
                        writes.push(attachment(s.target, color));
                        match s.depth {
                            DepthUsage::None => (),
                            DepthUsage::Read => reads.push(*slots.get(&FEATURE_DEPTH).ok_or(
                                WgpuRenderError::InvalidTarget("depth read before first draw"),
                            )?),
                            DepthUsage::Write => writes.push(attachment(
                                FEATURE_DEPTH,
                                PooledTextureDescriptor {
                                    format: wgpu::TextureFormat::Depth32Float,
                                    ..color
                                },
                            )),
                        }
                    }
                    Spec::Effect(s) => {
                        if s.output == FEATURE_DEPTH || is_buffer(s.output) {
                            return Err(WgpuRenderError::InvalidTarget(
                                "fullscreen color cannot replace depth",
                            ));
                        }
                        writes.push(graph.transient(s.output, color));
                    }
                    Spec::Dispatch(s) => {
                        for &key in &s.buffers {
                            if !is_buffer(key) {
                                return Err(WgpuRenderError::InvalidTarget(
                                    "unknown feature storage buffer",
                                ));
                            }
                            writes.push(graph.next_version(slots[&key]));
                        }
                        for &(key, format) in &s.writes {
                            if is_buffer(key)
                                || key == FEATURE_DEPTH
                                || key == COLOR && format != color.format
                            {
                                return Err(WgpuRenderError::InvalidTarget(
                                    "incompatible storage output",
                                ));
                            }
                            let mut desc = PooledTextureDescriptor::target(graph.extent(), format);
                            desc.usage |= wgpu::TextureUsages::STORAGE_BINDING;
                            writes.push(graph.transient(key, desc));
                        }
                    }
                }
                for handle in &writes {
                    // Resolve back into the latest scene version, even after a draw
                    // followed by one or more ping-pong fullscreen or compute steps.
                    if handle.key == COLOR && graph.graph.same_root(scene.resource, handle.resource)
                    {
                        scene = *handle;
                    }
                    slots.insert(handle.key, *handle);
                }
                graph.add_typed_pass(
                    spec.id(),
                    ViewStepId::new(spec.id().0),
                    kind,
                    &reads,
                    &writes,
                );
            }
            if phase == RenderPhase::Opaque {
                let next = graph.process_opaque_color(slots[&COLOR], &[])?;
                slots.insert(COLOR, next);
            }
        }
        if let Some(&depth) = slots.get(&FEATURE_DEPTH) {
            graph.set_view_depth(depth);
        }
        let result = slots[&COLOR];
        if graph.graph.same_root(scene.resource, result.resource) {
            graph.set_scene_color(result);
        } else {
            let next = graph.next_version(scene);
            graph.append(
                PassId("nara.view.resolve"),
                FrameNode::PostProcess {
                    step: PostProcessStep::Copy,
                    view: Some(graph.view),
                },
                &[result.resource, scene.resource],
                &[next.resource],
            );
            graph.set_scene_color(next);
        }
        Ok(())
    }

    fn record(
        &mut self,
        context: &mut RenderPassContext<'_>,
        _: &ExtractedView,
        step: ViewStepId,
        pass: ViewPassResources<'_>,
    ) -> Result<(), WgpuRenderError> {
        let (_, callback) = self
            .steps
            .iter_mut()
            .find(|(s, _)| ViewStepId::new(s.id().0) == step)
            .ok_or(WgpuRenderError::InvalidTarget("unknown feature step"))?;
        if self.buffers.iter().any(|(_, b)| b.epoch() != context.epoch) {
            return Err(WgpuRenderError::StaleSubmission);
        }
        let mut bindings = pass;
        bindings.buffers = &self.buffers;
        callback(context, bindings)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn phases_are_stable_and_step_ids_are_unique() {
        use RenderPhase::*;
        let mut p = FeaturePipeline::default();
        p.fullscreen(FullscreenEffectSpec::after("post", Overlay), |_, _| Ok(()))
            .unwrap();
        p.geometry(
            GeometryFeatureSpec::new("glass", Transparent),
            |_, _| Ok(()),
        )
        .unwrap();
        p.compute(ComputeFeatureSpec::after("lighting", Opaque), |_, _| Ok(()))
            .unwrap();
        p.geometry(GeometryFeatureSpec::new("solid", Opaque), |_, _| Ok(()))
            .unwrap();
        p.geometry(GeometryFeatureSpec::new("more", Opaque), |_, _| Ok(()))
            .unwrap();
        p.compute(ComputeFeatureSpec::before("seed", Opaque), |_, _| Ok(()))
            .unwrap();
        assert!(
            p.compute(ComputeFeatureSpec::before("glass", Overlay), |_, _| Ok(()))
                .is_err()
        );
        assert_eq!(
            p.steps
                .iter()
                .map(|(spec, _)| spec.id().0)
                .collect::<Vec<_>>(),
            ["seed", "solid", "more", "lighting", "glass", "post"]
        );
    }
}
