use super::*;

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
    pub(super) targets: HashMap<RenderTarget, Box<CapturedTarget>>,
}

#[derive(Default)]
pub(in crate::gpu) struct CapturedTarget {
    target: Option<RenderFrameTarget>,
    pub(super) views: Option<Arc<[ExtractedView]>>,
    outlines: bool,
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
        self.targets
            .get_mut(&self.active.expect("selected target"))
            .expect("captured target")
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

    pub(in crate::gpu) fn clear(&mut self) {
        // Retain allocations and material history for one extraction, keyed by identity.
        self.targets.retain(|_, capture| {
            let used = capture.views.is_some();
            capture.reset();
            used
        });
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
