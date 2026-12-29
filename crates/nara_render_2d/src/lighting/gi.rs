//! Camera-local GI capture and render-thread feedback.
use super::{
    Entity, LightingSnapshot2d, LightingSources, RenderLayers, RenderTarget, RenderViewId, Vec2,
};
use crate::{Gi2dFallbackReason, Gi2dSettings, Gi2dSolver, Gi2dStatus, Gi2dViewStatus};
use nara_ecs::{Res, ResMut, Resource};
use std::{
    collections::HashMap,
    sync::{Arc, Mutex, PoisonError},
};

/// Maximum combined field, seed, probe and radiance working set for one GI view.
#[derive(Debug, Copy, Clone, Resource)]
pub struct Gi2dBudget {
    pub bytes_per_view: u64,
}
impl Default for Gi2dBudget {
    fn default() -> Self {
        Self {
            bytes_per_view: if cfg!(target_family = "wasm") {
                128
            } else {
                384
            } << 20,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Gi2dViewDiagnostics {
    pub status: Gi2dViewStatus,
    pub cascade_count: u8,
    pub probe_extent: [u32; 2],
}
impl Default for Gi2dViewDiagnostics {
    fn default() -> Self {
        Self {
            status: Gi2dViewStatus {
                solver: Gi2dSolver::RadianceCascades,
                fallback: Some(Gi2dFallbackReason::Disabled),
            },
            cascade_count: 0,
            probe_extent: [0; 2],
        }
    }
}

type Views = HashMap<(RenderTarget, RenderViewId), Gi2dViewDiagnostics>;
/// Latest submitted results, including submissions from a pipelined render worker.
/// The ECS Gi2dStatus snapshot is synchronized at the next extraction.
#[derive(Resource, Clone, Debug, Default)]
pub struct Gi2dDiagnostics(Arc<Mutex<Views>>);
impl Gi2dDiagnostics {
    fn lock(&self) -> std::sync::MutexGuard<'_, Views> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
    pub fn view(&self, target: RenderTarget, view: RenderViewId) -> Option<Gi2dViewDiagnostics> {
        self.lock().get(&(target, view)).copied()
    }
    pub(crate) fn replace(
        &self,
        target: RenderTarget,
        views: impl Iterator<Item = (RenderViewId, Gi2dViewDiagnostics)>,
    ) {
        let mut state = self.lock();
        state.retain(|(id, _), _| *id != target);
        state.extend(views.map(|(view, info)| ((target, view), info)));
    }
    pub(crate) fn retire(&self, matches: impl Fn(RenderTarget) -> bool) {
        self.lock().retain(|(id, _), _| !matches(*id));
    }
    pub(crate) fn sync(&self, status: &mut Gi2dStatus) {
        let views = self.lock();
        status.views.clear();
        status
            .views
            .extend(views.iter().map(|(&key, value)| (key, value.status)));
    }
}
pub(crate) fn publish_gi(diagnostics: Res<Gi2dDiagnostics>, mut status: ResMut<Gi2dStatus>) {
    diagnostics.sync(&mut status);
}

/// World-space affine basis. Local coordinates span [-1,1] for quads and
/// ellipses, or the unit simplex for indexed mesh triangles.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct GiEmitter {
    pub origin: Vec2,
    pub x: Vec2,
    pub y: Vec2,
    pub shape: [f32; 2],
    pub corners: [f32; 4],
    pub color: [f32; 4],
}
#[derive(Debug, Default)]
pub(crate) struct GiCapture {
    pub settings: Gi2dSettings,
    pub emitters: Arc<[GiEmitter]>,
    pub budget: Gi2dBudget,
    pub outcome: Gi2dViewDiagnostics,
}
impl GiCapture {
    pub fn requests_field(&self) -> bool {
        self.settings.enabled && self.outcome.status.fallback.is_none()
    }
    pub fn active(&self) -> bool {
        self.requests_field() && self.outcome.cascade_count > 0
    }
}
impl LightingSnapshot2d {
    pub(crate) fn gi(&self) -> &GiCapture {
        &self.0.gi
    }
    pub(crate) fn set_gi_outcome(&mut self, outcome: Gi2dViewDiagnostics) {
        let capture = &mut Arc::get_mut(&mut self.0)
            .expect("configure GI before sharing the capture")
            .gi;
        capture.outcome = outcome;
    }
}
impl LightingSources {
    pub(super) fn select_gi(
        &self,
        mut settings: Gi2dSettings,
        layers: RenderLayers,
        bounds: Option<(Vec2, Vec2)>,
        place: impl Fn(Entity, Vec2) -> Vec2,
    ) -> GiCapture {
        let mut result = GiCapture::default();
        if !settings.enabled {
            return result;
        }
        settings.cascade_count = settings.cascade_count.clamp(4, 6);
        let channel = |value: f32| {
            if value.is_finite() {
                value.clamp(0., super::MAX_HDR_CHANNEL)
            } else {
                0.
            }
        };
        settings.intensity = channel(settings.intensity);
        settings.max_radiance = channel(settings.max_radiance);
        result.settings = settings;
        result.budget = self.gi_budget;
        result.outcome.status.fallback = None;
        let mut emitters = Vec::new();
        for source in self
            .emitters
            .iter()
            .filter(|source| layers.intersects(source.layers))
        {
            for mut e in source.value.iter().copied() {
                e.origin = place(source.entity, e.origin);
                let half = e.x.abs() + e.y.abs();
                if e.origin.is_finite()
                    && half.is_finite()
                    && bounds.is_none_or(|(min, max)| {
                        (e.origin + half).cmpge(min).all() && (e.origin - half).cmple(max).all()
                    })
                {
                    emitters.push(e);
                }
            }
        }
        result.emitters = emitters.into();
        result
    }
}
