use std::collections::HashMap;

use nara_app::diagnostics::emit_diagnostic_to_tracing;
use nara_core::{Diagnostic, DiagnosticSeverity};
use nara_ecs::{Entity, World};
use nara_render_core::{RenderFramePacket, RenderPresentationStamp, RenderTarget, RenderViewId};
use nara_render_data::{DdgiVolume3d, SscsSettings};

use crate::{Camera3d, CameraShading3d, Gpu3dPass, Render3dShared};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Gi3dIssue {
    MissingContactShadowsFeature,
    MissingDiffuseProbesFeature,
    InvalidAmbientCubeGrid,
    AmbientCubeBudget,
    DdgiHistoryBudget,
    SsilHistoryExhausted,
}

impl Gi3dIssue {
    fn warning(self, view: RenderViewId) -> Diagnostic {
        let (code, message) = match self {
            Self::MissingContactShadowsFeature => (
                "missing_sscs",
                "SscsSettings requires Gi3dPlugin or install_gi_3d",
            ),
            Self::MissingDiffuseProbesFeature => (
                "missing_ddgi",
                "DdgiVolume3d requires Gi3dPlugin or install_gi_3d",
            ),
            Self::InvalidAmbientCubeGrid => (
                "invalid_ambient_grid",
                "Ignored an ambient cube grid with invalid bounds, resolution, or voxel data",
            ),
            Self::AmbientCubeBudget => (
                "ambient_grid_budget",
                "Ambient cube grid admission exceeded the per-view count or shared buffer budget",
            ),
            Self::DdgiHistoryBudget => (
                "ddgi_history_budget",
                "DDGI could not reserve all probe or opaque radiance history textures",
            ),
            Self::SsilHistoryExhausted => (
                "ssil_history_exhausted",
                "SSIL could not reserve its opaque radiance, depth, and indirect history textures",
            ),
        };
        Diagnostic {
            severity: DiagnosticSeverity::Warning,
            code: Some(format!("render3d.gi.{code}")),
            message: format!("{message} for {view:?}"),
            location: None,
        }
    }
}

/// Effects recorded for a view's latest submitted frame and reasons for degraded lighting.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Gi3dViewStatus {
    /// SSIL has reserved its history textures and can accumulate across submissions.
    pub ssil_active: bool,
    pub contact_shadows_active: bool,
    pub diffuse_probes_active: bool,
    pub ambient_cube_grids: usize,
    pub issues: Vec<Gi3dIssue>,
}

impl Gi3dViewStatus {
    pub(super) fn degrade(&mut self, issue: Gi3dIssue) {
        if !self.issues.contains(&issue) {
            self.issues.push(issue);
        }
    }
}

pub(crate) struct DdgiHistoryBudget(pub(crate) bool);

#[derive(Default)]
pub(super) struct GiDiagnostics {
    pub(super) pending: HashMap<RenderViewId, Gi3dViewStatus>,
    committed: HashMap<RenderViewId, GiSample>,
}

struct GiSample {
    target: RenderTarget,
    camera: Entity,
    stamp: RenderPresentationStamp,
    status: Gi3dViewStatus,
}

impl Gpu3dPass {
    /// Inspects the latest submitted GI status for a 3D view on this pass.
    pub fn gi_status(&self, view: RenderViewId) -> Option<&Gi3dViewStatus> {
        self.gi.committed.get(&view).map(|sample| &sample.status)
    }

    pub(super) fn prepare_gi_status(&mut self, world: &World, frame: &RenderFramePacket) {
        let has_feature = |key| {
            self.features.iter().flatten().any(|feature| {
                feature
                    .descriptor()
                    .shared_writes
                    .iter()
                    .any(|output| output.key == key)
            })
        };
        let has_contact = has_feature(Render3dShared::CONTACT_SHADOWS);
        let has_probes = has_feature(Render3dShared::SCREEN_INDIRECT);
        for (i, &id) in self.scene.view_order.iter().enumerate() {
            let Some(camera) = frame
                .views()
                .iter()
                .find(|view| view.id == id)
                .map(|view| view.camera_entity)
            else {
                continue;
            };
            let lit = world
                .get::<Camera3d>(camera)
                .is_none_or(|camera| camera.shading == CameraShading3d::Lit);
            let mut status = Gi3dViewStatus::default();
            if lit
                && !has_contact
                && world
                    .get::<SscsSettings>(camera)
                    .is_some_and(|settings| settings.is_active())
            {
                status.degrade(Gi3dIssue::MissingContactShadowsFeature);
            }
            if lit
                && !has_probes
                && world
                    .get::<DdgiVolume3d>(camera)
                    .is_some_and(|volume| volume.enabled && volume.sanitized().intensity > 0.0)
            {
                status.degrade(Gi3dIssue::MissingDiffuseProbesFeature);
            }
            if self.scene.ambient_issues.invalid & (1 << i) != 0 {
                status.degrade(Gi3dIssue::InvalidAmbientCubeGrid);
            }
            if self.scene.ambient_issues.capacity & (1 << i) != 0 {
                status.degrade(Gi3dIssue::AmbientCubeBudget);
            }
            self.gi.pending.insert(id, status);
        }
    }
}

impl GiDiagnostics {
    pub(super) fn prune_dead(&mut self, world: &World) {
        self.committed
            .retain(|_, sample| world.get_entity(sample.camera).is_ok());
    }

    pub(super) fn retire(
        &mut self,
        predicate: impl Fn(RenderTarget, RenderPresentationStamp) -> bool,
    ) {
        self.committed
            .retain(|_, sample| !predicate(sample.target, sample.stamp));
    }

    pub(super) fn finish(&mut self, frame: &RenderFramePacket, submitted: bool) {
        let target = frame.temporal_target();
        if submitted {
            self.committed.retain(|id, sample| {
                sample.target != target || frame.views().iter().any(|view| view.id == *id)
            });
        }
        for view in frame.views() {
            let Some(status) = self.pending.remove(&view.id).filter(|_| submitted) else {
                continue;
            };
            let previous = self.committed.insert(
                view.id,
                GiSample {
                    target,
                    camera: view.camera_entity,
                    stamp: frame.presentation_stamp(),
                    status,
                },
            );
            let status = &self.committed[&view.id].status;
            for &issue in new_issues(previous.as_ref().map(|sample| &sample.status), status) {
                emit_diagnostic_to_tracing(&issue.warning(view.id));
            }
        }
    }
}

fn new_issues<'a>(
    previous: Option<&Gi3dViewStatus>,
    status: &'a Gi3dViewStatus,
) -> impl Iterator<Item = &'a Gi3dIssue> {
    status
        .issues
        .iter()
        .filter(move |issue| previous.is_none_or(|sample| !sample.issues.contains(issue)))
}

#[cfg(test)]
#[test]
fn issues_are_emitted_once_until_the_view_recovers() {
    let mut status = Gi3dViewStatus::default();
    for _ in 0..2 {
        status.degrade(Gi3dIssue::DdgiHistoryBudget);
        status.degrade(Gi3dIssue::InvalidAmbientCubeGrid);
    }
    assert_eq!(new_issues(None, &status).count(), 2);
    assert_eq!(new_issues(Some(&status), &status).count(), 0);
    assert_eq!(
        new_issues(Some(&Gi3dViewStatus::default()), &status).count(),
        2
    );
}
