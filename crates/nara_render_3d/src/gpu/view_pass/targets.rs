use super::*;
use crate::gpu::frame::SharedSceneUpload;
use nara_render_core::gpu::GraphResourceKey;

/// Planning is shared across graph declarations. Recording has exclusive access
/// and can bypass the lock once all declarations have completed.
#[derive(Default)]
pub(in crate::gpu) struct PlanState<T>(Mutex<T>);

impl<T> From<T> for PlanState<T> {
    fn from(value: T) -> Self {
        Self(Mutex::new(value))
    }
}

impl<T> PlanState<T> {
    pub(in crate::gpu) fn borrow(&self) -> impl std::ops::Deref<Target = T> + '_ {
        self.borrow_mut()
    }

    pub(in crate::gpu) fn borrow_mut(&self) -> MutexGuard<'_, T> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub(in crate::gpu) fn get_mut(&mut self) -> &mut T {
        self.0
            .get_mut()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

#[derive(Default)]
pub(in crate::gpu) struct FrameTargets {
    pub(super) stamp: Option<(WorldId, Tick)>,
    active: Option<RenderTarget>,
    world: Option<WorldId>,
    pub(in crate::gpu) shared_upload: Option<SharedSceneUpload>,
    pub(super) targets: HashMap<RenderTarget, Box<CapturedTarget>>,
}

#[derive(Default)]
pub(in crate::gpu) struct CapturedTarget {
    target: Option<RenderFrameTarget>,
    pub(super) views: Option<Arc<[ExtractedView]>>,
    outlines: bool,
    // Only successful image submissions replace this snapshot. Planning can
    // discard the recording multiple times before a single submission.
    committed_fields: Vec<GraphResourceKey>,
    retained: bool,
    pub(in crate::gpu) camera_layers: bool,
    override_generation: u64,
    pub(in crate::gpu) scene: CapturedScene,
    pub(in crate::gpu) draws: ViewDraws,
    pub(in crate::gpu) material_requests: PlanState<MaterialRequests>,
    pub(in crate::gpu) plans: PlanState<HashMap<RenderViewId, schedule::PlannedView>>,
    pub(in crate::gpu) wind: crate::wind::ExtractedWind3d,
    pub(in crate::gpu) uploaded: Option<crate::gpu::FrameData>,
    #[cfg(not(target_family = "wasm"))]
    pub(in crate::gpu) depth_stats:
        HashMap<RenderViewId, Arc<std::sync::OnceLock<crate::gpu::MaterialSubmissionStats>>>,
    pub(in crate::gpu) selected: bool,
    pub(in crate::gpu) selection: Arc<crate::gpu::pipeline::MaterialSelection>,
    pub(in crate::gpu) active_features_for_target: bool,
}

impl CapturedTarget {
    pub(in crate::gpu) fn matches(&self, target: RenderFrameTarget) -> bool {
        self.target == Some(target) && self.views.is_some()
    }
    fn reset(&mut self) {
        self.views = None;
        self.scene.clear();
        self.plans.get_mut().clear();
        #[cfg(not(target_family = "wasm"))]
        self.depth_stats.clear();
        self.active_features_for_target = false;
        self.selected = false;
        self.uploaded = None;
        self.draws.inspected_image_reads = None;
        let requests = self.material_requests.get_mut();
        requests.begin();
        requests.concrete = None;
    }
}

impl FrameTargets {
    pub(in crate::gpu) fn probe_demands(
        &mut self,
    ) -> impl Iterator<Item = crate::gpu::pipeline::ProbeDemand> {
        self.targets
            .values_mut()
            .filter(|t| t.views.is_some())
            .flat_map(|target| target.material_requests.get_mut().probes.drain())
    }

    pub(in crate::gpu) fn concrete(
        &mut self,
    ) -> impl Iterator<Item = &mut crate::gpu::pipeline::Concrete> {
        self.targets
            .values_mut()
            .filter(|t| t.views.is_some())
            .filter_map(|target| target.material_requests.get_mut().concrete.as_mut())
    }

    pub(in crate::gpu) fn current(&self) -> Option<&CapturedTarget> {
        self.targets.get(&self.active?).map(Box::as_ref)
    }

    pub(in crate::gpu) fn for_recording(
        &self,
        target: RenderFrameTarget,
    ) -> GpuResult<&CapturedTarget> {
        self.current()
            .filter(|capture| capture.matches(target))
            .required("missing 3D target capture")
    }

    pub(in crate::gpu) fn active(&self) -> &CapturedTarget {
        self.current()
            .expect("3D target selected during extraction")
    }

    pub(in crate::gpu) fn active_mut(&mut self) -> &mut CapturedTarget {
        self.recording_parts().0
    }

    pub(in crate::gpu) fn recording_parts(
        &mut self,
    ) -> (&mut CapturedTarget, &mut Option<SharedSceneUpload>) {
        let capture = self
            .targets
            .get_mut(&self.active.expect("selected target"))
            .expect("captured target");
        (capture, &mut self.shared_upload)
    }

    pub(in crate::gpu) fn discard_shared_if_owner(
        &mut self,
        owner: (RenderTarget, RenderPresentationStamp),
    ) {
        if self
            .shared_upload
            .as_ref()
            .is_some_and(|upload| upload.owner == owner)
        {
            self.shared_upload = None;
        }
    }

    pub(in crate::gpu) fn invalidate_materials(&mut self, retired: impl Fn(RenderTarget) -> bool) {
        for (&key, capture) in &mut self.targets {
            if retired(key) {
                capture.material_requests.get_mut().invalidate();
            }
        }
    }

    // Device handles must never survive a pipeline epoch change. Retain the CPU
    // capture and graph inputs in case device initialization occurs during recording.
    pub(in crate::gpu) fn invalidate_pipelines(&mut self) {
        self.shared_upload = None;
        for capture in self.targets.values_mut() {
            capture.material_requests.get_mut().invalidate();
            capture.uploaded = None;
            capture.selection = Default::default();
            capture.selected = false;
            for view in capture.plans.get_mut().values_mut() {
                view.recording = Default::default();
            }
        }
    }

    pub(super) fn commit_fields(&mut self, frame: &RenderFramePacket) {
        let target = frame.target();
        if let RenderFrameTarget::Image(_) = target
            && let Some(capture) = self.targets.get_mut(&target.logical_id())
            && capture.matches(target)
        {
            capture.committed_fields.clear();
            for plan in capture.plans.get_mut().values() {
                // Only the local scope belongs to this view. Metadata also lists
                // scopes visible to other consumers in the same submission.
                let metadata = &plan.shared.metadata;
                capture
                    .committed_fields
                    .extend(metadata.scopes.keys().map(|&key| metadata.field_key(key)));
            }
        }
    }

    pub(in crate::gpu) fn reset_fields(&mut self) {
        for capture in self.targets.values_mut() {
            capture.committed_fields.clear();
        }
    }

    pub(super) fn retain_fields(&self, graph: &mut SubmissionGraph<'_>) {
        for capture in self.targets.values().filter(|capture| capture.retained) {
            for &key in &capture.committed_fields {
                graph.retain_field(key);
            }
        }
    }

    pub(super) fn clear_retaining(
        &mut self,
        world: WorldId,
        retained: impl Fn(RenderTarget) -> bool,
    ) {
        if self.world.replace(world).is_some_and(|old| old != world) {
            self.targets.clear();
        }
        self.targets.retain(|&target, capture| {
            let resuming = capture.retained;
            capture.retained = retained(target);
            if !capture.retained {
                capture.committed_fields.clear();
            }
            capture.views.is_some() || capture.retained || resuming
        });
        self.clear();
    }

    pub(in crate::gpu) fn clear(&mut self) {
        self.shared_upload = None;
        for capture in self.targets.values_mut() {
            capture.reset();
        }
        self.stamp = None;
        self.active = None;
    }

    pub(super) fn prepare(&mut self, frame: &RenderFramePacket, outlines: bool) -> bool {
        let key = frame.target().logical_id();
        self.active = Some(key);
        let capture = self.targets.entry(key).or_default();
        capture.camera_layers =
            frame.post_process_mode() == nara_render_core::PostProcessMode::Inherit;
        let same = capture.target == Some(frame.target())
            && capture.override_generation == frame.override_generation()
            && capture.views.as_deref() == Some(frame.views());
        if !same {
            capture.reset();
            capture.target = Some(frame.target());
            capture.override_generation = frame.override_generation();
            capture.views = Some(frame.shared_views());
        }
        let reused = same && capture.outlines == outlines;
        capture.outlines = outlines;
        reused
    }

    pub(in crate::gpu) fn scenes(&self) -> impl Iterator<Item = &CapturedScene> {
        self.targets
            .values()
            .filter(|capture| capture.views.is_some())
            .map(|capture| &capture.scene)
    }

    pub(super) fn select(&mut self, target: RenderFrameTarget) {
        let key = target.logical_id();
        self.active = self
            .targets
            .get(&key)
            .filter(|t| t.matches(target))
            .map(|_| key);
    }

    pub(super) fn discard(&mut self, target: RenderFrameTarget) {
        let key = target.logical_id();
        if let Some(capture) = self.targets.get_mut(&key)
            && capture.target == Some(target)
        {
            capture.reset();
            if self.active == Some(key) {
                self.active = None;
            }
        }
    }
}

#[test]
fn retained_fields_survive_planning_retry_until_image_resumes() {
    use nara_render_core::{Extent2d, RenderImagePacket, RenderImageTargets};
    let mut world = World::new();
    let image = RenderImage2d::allocate_handle().unwrap();
    let target = RenderTarget::Image(image);
    let mut images = RenderImageTargets::default();
    images.insert(RenderImagePacket::new(image, Extent2d::new(32, 32).unwrap()).unwrap());
    images.retain_target(image);
    world.insert_resource(images);
    let mut pass = Gpu3dPass::default();
    let field = GraphResourceKey::new("test", "reflection.accumulation");
    pass.target_captures
        .targets
        .entry(target)
        .or_default()
        .committed_fields
        .push(field);
    // The retry has no view or plan from which to reconstruct this field.
    pass.begin_frame_extraction(&world, &[], true);
    pass.abort_frame();
    pass.finish_frame_extraction(false);
    pass.begin_frame_extraction(&world, &[], true);
    let capture = &pass.target_captures.targets[&target];
    assert!(capture.retained);
    assert_eq!(capture.committed_fields, [field]);
    pass.finish_frame_extraction(true);
    world
        .resource_mut::<RenderImageTargets>()
        .release_retained_target(image);
    pass.begin_frame_extraction(&world, &[], true);
    let capture = &pass.target_captures.targets[&target];
    assert!(!capture.retained);
    assert!(capture.committed_fields.is_empty());
}
