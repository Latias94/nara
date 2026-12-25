use super::*;
use nara_editor_core::DocumentStamp;
use nara_editor_core::viewport::{SceneIssue, SceneReadinessReport};

pub(super) struct SceneChecks {
    stamp: DocumentStamp,
    spatial: bool,
    model_camera: Option<nara_core::EntityUuid>,
    report: SceneReadinessReport,
}

fn describe(issue: SceneIssue) -> (&'static str, &'static str, &'static str) {
    match issue {
        SceneIssue::MissingCamera2d => {
            ("camera2d", "Add Camera", "Add Camera · No active 2D camera")
        }
        SceneIssue::MissingCamera3d => {
            ("camera3d", "Add Camera", "Add Camera · No active 3D camera")
        }
        SceneIssue::MissingLighting => (
            "sun",
            "Add Sun Light",
            "Add Sun Light · No visible light with nonzero radiance",
        ),
        SceneIssue::MissingGround => (
            "floor",
            "Add Ground Floor",
            "Add Ground Floor · Create a static collision surface",
        ),
        SceneIssue::MissingSprite => (
            "sprite",
            "Add Sprite",
            "Add Sprite · No visible sprite or tilemap",
        ),
    }
}

impl EditorApp {
    fn scene_for_setup(&self) -> Option<&Workspace> {
        self.workspace.as_ref().filter(|ws| {
            ws.status == JobStatus::Idle
                && !ws.post_play_review_open
                && !ws.active_tab().is_prefab()
        })
    }

    fn resolved_model_camera(&self, spatial: bool) -> Option<nara_core::EntityUuid> {
        match self.viewport.preview_3d_parity().camera {
            nara_editor_core::viewport::Preview3dCameraStatus::ModelEmbedded { entity, .. }
                if spatial =>
            {
                Some(entity)
            }
            _ => None,
        }
    }

    pub(super) fn sync_readiness(&mut self, store: &mut DataStore) {
        let Some(ws) = self.scene_for_setup() else {
            self.readiness = None;
            set_value(store, "nara.scene.fixes", list([]));
            return;
        };
        let stamp = ws.session().stamp();
        let spatial = self.viewport.mode == crate::viewport::ViewportMode::ThreeD;
        let model_camera = self.resolved_model_camera(spatial);
        // Do not rescan a scene for camera motion, renderer ticks or gesture samples.
        if ws.session().gesture_active()
            || self.readiness.as_ref().is_some_and(|c| {
                c.stamp == stamp && c.spatial == spatial && c.model_camera == model_camera
            })
        {
            return;
        }
        let report = SceneReadinessReport::inspect_with_model_camera(
            ws.session().preview_scene(),
            spatial,
            model_camera,
        );
        let rows = report.issues.iter().map(|&issue| {
            let (key, label, reason) = describe(issue);
            obj([
                ("key_name", key.into()),
                ("label", label.into()),
                ("reason", reason.into()),
            ])
        });
        set_value(store, "nara.scene.fixes", list(rows));
        self.readiness = Some(SceneChecks {
            stamp,
            spatial,
            model_camera,
            report,
        });
    }

    pub(super) fn apply_scene_fix(&mut self, key: &str) -> bool {
        let Some(ws) = self.scene_for_setup() else {
            return false;
        };
        let Some(checks) = &self.readiness else {
            return false;
        };
        if self.viewport.dragging()
            || ws.session().gesture_active()
            || checks.stamp != ws.session().stamp()
            || checks.model_camera != self.resolved_model_camera(checks.spatial)
            || checks.spatial != (self.viewport.mode == crate::viewport::ViewportMode::ThreeD)
        {
            return false;
        }
        let Some(issue) = checks
            .report
            .issues
            .iter()
            .find(|&&issue| describe(issue).0 == key)
        else {
            return false;
        };
        let Ok(id) = nara_core::EntityUuid::try_from_uuid(uuid::Uuid::new_v4()) else {
            return false;
        };
        let ws = self.workspace.as_mut().expect("scene checked above");
        match issue.quick_fix(id) {
            Ok(edit) => {
                if ws.apply(edit) {
                    ws.select([id]);
                    self.inspector_panel.follow_selection();
                    self.viewport.sync_workspace(ws);
                }
            }
            Err(error) => ws.warn(error.to_string()),
        }
        true
    }
}
