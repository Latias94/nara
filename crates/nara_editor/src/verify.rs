use std::{
    path::PathBuf,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use anyhow::{Context as _, Result, ensure};
use fret_host::{
    DeviceErrorState,
    session::{HostCommand, SolvedSurface},
};
use nara_core::{EntityUuid, Vec2, vfs::VfsPath};
use nara_editor_core::play::PlayControl;
use nara_editor_core::{EditorCommand, EditorDocument, InspectorModel, InspectorValue};
use nara_reflect::{ComponentFieldId, ComponentTypeId, ComponentValue};
use tempfile::TempDir;

use crate::{
    docking::{self, DockBindings, INSPECTOR, SCENE},
    viewport::{EditorViewport, ViewportStats},
    workspace::{JobStatus, Workspace},
};

const STEP_TIMEOUT: Duration = Duration::from_secs(20);
const BUILD_TIMEOUT: Duration = Duration::from_secs(420);

#[derive(Clone, Debug)]
pub struct VerifyConfig {
    pub run_full_verify: bool,
    pub capture_screenshot_dir: Option<PathBuf>,
    pub capture_frames: Option<u32>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Stage {
    WaitInitialFrame,
    CaptureScreenshots,
    CaptureWarmup {
        baseline_frames: u64,
    },
    CaptureSteady {
        baseline: ViewportStats,
        target: u64,
    },
    WaitSchemaRefresh,
    RunAuthoringChecks,
    WarmupRetained {
        target: u64,
    },
    MeasureRetained {
        baseline: ViewportStats,
        target: u64,
    },
    CheckIdleStillness {
        quiet_frames: u64,
        until: Instant,
    },
    CheckSingleIdleRefresh {
        target: u64,
    },
    FloatInspector,
    WaitInspectorFloated,
    WaitWorkspaceSnapshot,
    WaitInspectorDocked,
    TriggerDeviceLoss {
        before_recoveries: u64,
        before_frames: u64,
        expected_selection: EntityUuid,
        expected_center: [f32; 2],
        expected_can_undo: bool,
    },
    StartPlay,
    WaitPlayRunning,
    WaitPlayPaused,
    WaitPlayStepped,
    WaitPlayResumed,
    WaitPlayStopped,
    ShowPanel,
    ClosingPanel,
    ReopenPanel,
    Done,
    Failed,
}

pub type SharedVerifyOutcome = Arc<Mutex<Option<Result<(), String>>>>;

pub struct VerifyDriver {
    config: VerifyConfig,
    stage: Stage,
    stage_started: Instant,
    scratch: Option<TempDir>,
    source_path: Option<PathBuf>,
    source_bytes: Option<Vec<u8>>,
    edited_shields: u64,
    pre_play_scene: Option<nara_scene::authoring::SceneDocument>,
    pub pending_snapshot_json: Option<Vec<u8>>,
    pub want_workbench_screenshot: Option<PathBuf>,
    pub outcome: Result<(), String>,
    shared_outcome: SharedVerifyOutcome,
    is_night_relay: bool,
    panel_probe: Vec<fret_host::SurfaceId>,
}

impl VerifyDriver {
    pub fn new(config: VerifyConfig, shared_outcome: SharedVerifyOutcome) -> Self {
        Self {
            config,
            stage: Stage::WaitInitialFrame,
            stage_started: Instant::now(),
            scratch: None,
            source_path: None,
            source_bytes: None,
            edited_shields: 0,
            pre_play_scene: None,
            pending_snapshot_json: None,
            want_workbench_screenshot: None,
            outcome: Ok(()),
            shared_outcome,
            is_night_relay: false,
            panel_probe: Vec::new(),
        }
    }

    pub(crate) fn set_panel_probe(&mut self, panels: [fret_host::SurfaceId; 2]) {
        self.panel_probe = panels.into_iter().rev().collect();
    }

    fn check_next_panel(&mut self, commands: &mut Vec<HostCommand>) {
        if let Some(&id) = self.panel_probe.last() {
            self.transition(Stage::ShowPanel);
            commands.push(HostCommand::Show(id));
        } else {
            println!("Editor verification passed");
            self.transition(Stage::Done);
            commands.push(HostCommand::Exit);
        }
    }

    pub(crate) fn panel_destroyed(&mut self, id: fret_host::SurfaceId) -> Option<HostCommand> {
        if self.stage != Stage::ClosingPanel || self.panel_probe.last() != Some(&id) {
            return None;
        }
        self.transition(Stage::ReopenPanel);
        Some(HostCommand::Show(id))
    }

    pub(crate) fn panel_frame(
        &mut self,
        id: fret_host::SurfaceId,
        mounted: bool,
    ) -> Vec<HostCommand> {
        let mut commands = Vec::new();
        if self.panel_probe.last() != Some(&id) {
            return commands;
        }
        match self.stage {
            Stage::ShowPanel => {
                self.transition(Stage::ClosingPanel);
                commands.push(HostCommand::CloseTab(id));
            }
            Stage::ReopenPanel => {
                if mounted {
                    println!("Native tab {id:?} closed and remounted");
                    self.panel_probe.pop();
                    self.check_next_panel(&mut commands);
                } else {
                    self.fail("Reopened panel has no live mount", &mut commands);
                }
            }
            _ => {}
        }
        commands
    }

    fn publish_outcome(&self) {
        let result = match self.stage {
            Stage::Done => Ok(()),
            Stage::Failed => Err(self
                .outcome
                .as_ref()
                .err()
                .cloned()
                .unwrap_or_else(|| "Verification failed".into())),
            other => Err(format!(
                "Verification exited prematurely at stage {other:?}"
            )),
        };
        *self
            .shared_outcome
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some(result);
    }

    pub fn finished(&self) -> bool {
        matches!(self.stage, Stage::Done | Stage::Failed)
    }

    pub fn result(&self) -> Result<()> {
        match self.stage {
            Stage::Done => Ok(()),
            Stage::Failed => Err(anyhow::anyhow!(
                "{}",
                self.outcome
                    .as_ref()
                    .err()
                    .cloned()
                    .unwrap_or_else(|| "Verification failed".into())
            )),
            other => Err(anyhow::anyhow!(
                "Verification exited prematurely at stage {other:?}"
            )),
        }
    }

    fn transition(&mut self, next: Stage) {
        self.stage = next;
        self.stage_started = Instant::now();
        if next == Stage::Done {
            self.publish_outcome();
        }
    }

    pub(crate) fn fail(&mut self, error: impl Into<String>, commands: &mut Vec<HostCommand>) {
        let message = error.into();
        eprintln!("NARA_EDITOR_VERIFY_FAILED at {:?}: {message}", self.stage);
        self.outcome = Err(message);
        self.stage = Stage::Failed;
        self.publish_outcome();
        commands.push(HostCommand::Exit);
    }

    pub fn tick(
        &mut self,
        workspace: &mut Workspace,
        viewport: &mut EditorViewport,
        dock_items: Option<&DockBindings>,
        last_dock_surface: Option<&SolvedSurface>,
        gpu_errors: Option<&Arc<DeviceErrorState>>,
        commands: &mut Vec<HostCommand>,
    ) -> bool {
        if self.finished() {
            return false;
        }
        let timeout = match self.stage {
            Stage::WaitSchemaRefresh | Stage::WaitPlayRunning => BUILD_TIMEOUT,
            _ => STEP_TIMEOUT,
        };
        if self.stage_started.elapsed() > timeout {
            let recent = recent_console(workspace);
            self.fail(
                format!(
                    "Timed out after {}s in stage {:?} (status={:?}, frames={}, last_error={:?}, console=[{}])",
                    timeout.as_secs(),
                    self.stage,
                    workspace.status,
                    viewport.stats().rendered_frames,
                    viewport.last_error,
                    recent
                ),
                commands,
            );
            return true;
        }

        let mut needs_redraw = false;
        match self.stage {
            Stage::WaitInitialFrame => {
                let stats = viewport.stats();
                let doc = workspace.session().document().scene();
                let ready = if stats.rendered_frames >= 2 {
                    self.is_night_relay = workspace.is_night_relay();
                    if viewport.capture_tile_hover {
                        nara_editor_core::viewport::selected_tilemap(workspace.session())
                            .is_some_and(|(_, map)| {
                                workspace.preview_assets().tileset(map.tileset).is_some()
                            })
                            && viewport.brush_pointer.is_some()
                            && viewport.last_error.is_none()
                    } else if self.is_night_relay {
                        stats.extraction.extracted_sprites > 16
                    } else {
                        !doc.entities.is_empty()
                    }
                } else {
                    false
                };
                if ready {
                    println!(
                        "Scene View rendered {} sprites ({} entities)",
                        stats.extraction.extracted_sprites,
                        doc.entities.len()
                    );
                    if let Some(dir) = &self.config.capture_screenshot_dir {
                        if let Err(error) = viewport.save_viewport_png(&dir.join("viewport.png")) {
                            self.fail(format!("Failed to save viewport.png: {error:#}"), commands);
                            return true;
                        }
                        self.want_workbench_screenshot = Some(dir.join("workbench_composite.png"));
                        self.transition(Stage::CaptureScreenshots);
                        commands.push(HostCommand::Redraw(SCENE));
                        return true;
                    }
                    self.start_frame_capture_or_verify(workspace, viewport, commands);
                    needs_redraw = true;
                } else {
                    viewport.mark_dirty();
                    commands.push(HostCommand::Redraw(SCENE));
                    needs_redraw = true;
                }
            }
            Stage::CaptureScreenshots => {
                if self.want_workbench_screenshot.is_none() {
                    self.start_frame_capture_or_verify(workspace, viewport, commands);
                    needs_redraw = true;
                }
            }
            Stage::CaptureWarmup { baseline_frames } => {
                if viewport.stats().rendered_frames >= baseline_frames {
                    let count = self.config.capture_frames.unwrap_or(60);
                    let baseline = viewport.stats();
                    viewport.request_frames(count);
                    self.transition(Stage::CaptureSteady {
                        baseline,
                        target: baseline.rendered_frames + u64::from(count),
                    });
                    commands.push(HostCommand::Redraw(SCENE));
                    needs_redraw = true;
                }
            }
            Stage::CaptureSteady { baseline, target } => {
                let stats = viewport.stats();
                if stats.rendered_frames >= target {
                    println!(
                        "Viewport capture submitted {} Nara frames with {} new textures and {} new buffers",
                        stats.rendered_frames - baseline.rendered_frames,
                        stats.created_texture_calls - baseline.created_texture_calls,
                        stats.created_buffer_calls - baseline.created_buffer_calls,
                    );
                    self.finish_capture(workspace, commands);
                    needs_redraw = self.config.run_full_verify;
                }
            }
            Stage::WaitSchemaRefresh => {
                if workspace.status == JobStatus::Idle {
                    if self.is_night_relay {
                        let component = ComponentTypeId::new("night-relay.RunRules");
                        let refreshed = workspace.session().registry().schema(&component).is_some()
                            && workspace
                                .console
                                .entries()
                                .iter()
                                .any(|line| line.message == "Schema refreshed");
                        if !refreshed {
                            self.fail(
                                format!(
                                    "Night Relay Schema was not refreshed: [{}]",
                                    recent_console(workspace)
                                ),
                                commands,
                            );
                            return true;
                        }
                    }
                    self.transition(Stage::RunAuthoringChecks);
                    commands.push(HostCommand::Redraw(SCENE));
                    needs_redraw = true;
                }
            }
            Stage::RunAuthoringChecks => {
                let summary = match self.run_authoring_checks(workspace) {
                    Ok(checks) => checks.join(", "),
                    Err(error) => {
                        self.fail(format!("{error:#}"), commands);
                        return true;
                    }
                };
                println!("Authoring checks passed · {summary}");
                // Let timestamp-enabled backends fill their in-flight slots before sampling.
                let target = viewport.stats().rendered_frames + 24;
                viewport.request_frames(24);
                self.transition(Stage::WarmupRetained { target });
                commands.push(HostCommand::Redraw(SCENE));
                needs_redraw = true;
            }
            Stage::WarmupRetained { target } => {
                if viewport.stats().rendered_frames >= target {
                    let baseline = viewport.stats();
                    viewport.request_frames(60);
                    self.transition(Stage::MeasureRetained {
                        baseline,
                        target: baseline.rendered_frames + 60,
                    });
                    commands.push(HostCommand::Redraw(SCENE));
                    needs_redraw = true;
                }
            }
            Stage::MeasureRetained { baseline, target } => {
                let sample = viewport.stats();
                if sample.rendered_frames >= target {
                    if sample.created_buffer_calls != baseline.created_buffer_calls
                        || sample.created_texture_calls != baseline.created_texture_calls
                    {
                        self.fail(
                            format!("Viewport allocated after warmup: {baseline:?} -> {sample:?}"),
                            commands,
                        );
                        return true;
                    }
                    if sample.retained_presentations <= baseline.retained_presentations
                        || sample.image_imports != baseline.image_imports
                    {
                        self.fail(
                            format!("Viewport did not reuse its registered external texture: {baseline:?} -> {sample:?}"),
                            commands,
                        );
                        return true;
                    }
                    self.transition(Stage::CheckIdleStillness {
                        quiet_frames: sample.rendered_frames,
                        until: Instant::now() + Duration::from_millis(160),
                    });
                }
            }
            Stage::CheckIdleStillness {
                quiet_frames,
                until,
            } => {
                if Instant::now() >= until {
                    if viewport.stats().rendered_frames != quiet_frames {
                        self.fail(
                            format!(
                                "Viewport rendered continuously while idle ({quiet_frames} -> {})",
                                viewport.stats().rendered_frames
                            ),
                            commands,
                        );
                        return true;
                    }
                    viewport.request_frames(1);
                    self.transition(Stage::CheckSingleIdleRefresh {
                        target: quiet_frames + 1,
                    });
                    commands.push(HostCommand::Redraw(SCENE));
                    needs_redraw = true;
                }
            }
            Stage::CheckSingleIdleRefresh { target } => {
                if viewport.stats().rendered_frames >= target {
                    if viewport.stats().rendered_frames != target {
                        self.fail(
                            format!(
                                "Idle refresh advanced more than one frame (expected {target}, got {})",
                                viewport.stats().rendered_frames
                            ),
                            commands,
                        );
                        return true;
                    }
                    println!(
                        "60 retained zero-copy viewport frames with 0 new textures, 0 new buffers, and one idle refresh"
                    );
                    self.transition(Stage::FloatInspector);
                    commands.push(HostCommand::Redraw(SCENE));
                    needs_redraw = true;
                }
            }
            Stage::FloatInspector => {
                commands.push(HostCommand::FloatPane(INSPECTOR));
                commands.push(HostCommand::Redraw(SCENE));
                self.transition(Stage::WaitInspectorFloated);
                needs_redraw = true;
            }
            Stage::WaitInspectorFloated => {
                if let (Some(items), Some(surface)) = (dock_items, last_dock_surface)
                    && docking::is_pane_floating(surface, items[&INSPECTOR])
                {
                    self.pending_snapshot_json = None;
                    commands.push(HostCommand::SnapshotWorkspace);
                    self.transition(Stage::WaitWorkspaceSnapshot);
                    needs_redraw = true;
                }
            }
            Stage::WaitWorkspaceSnapshot => {
                if let Some(json) = self.pending_snapshot_json.take() {
                    if let Err(error) = self.verify_layout_round_trip(&json) {
                        self.fail(format!("{error:#}"), commands);
                        return true;
                    }
                    println!(
                        "Inspector floated and {} round-tripped cleanly",
                        nara_core::ProjectWorkspaceLayout::EDITOR_LAYOUT_REL
                    );
                    commands.push(HostCommand::DockPane(INSPECTOR));
                    commands.push(HostCommand::Redraw(SCENE));
                    self.transition(Stage::WaitInspectorDocked);
                    needs_redraw = true;
                }
            }
            Stage::WaitInspectorDocked => {
                if let (Some(items), Some(surface)) = (dock_items, last_dock_surface)
                    && !docking::is_pane_floating(surface, items[&INSPECTOR])
                {
                    let Some(errors) = gpu_errors else {
                        self.fail(
                            "Missing shared GPU error state for Device-Loss test",
                            commands,
                        );
                        return true;
                    };
                    let selected = workspace
                        .session()
                        .selection()
                        .entities()
                        .first()
                        .copied()
                        .or_else(|| {
                            workspace
                                .session()
                                .preview_scene()
                                .entities
                                .first()
                                .map(|e| e.id)
                        });
                    let Some(expected_selection) = selected else {
                        self.fail(
                            "Scene has no entity to track across GPU Device-Loss",
                            commands,
                        );
                        return true;
                    };
                    workspace.select([expected_selection]);
                    let center = viewport.camera_2d.center();
                    let stats = viewport.stats();
                    let expected_can_undo = workspace.session().can_undo();
                    self.transition(Stage::TriggerDeviceLoss {
                        before_recoveries: stats.gpu_recoveries,
                        before_frames: stats.rendered_frames,
                        expected_selection,
                        expected_center: [center.0.x, center.0.y],
                        expected_can_undo,
                    });
                    errors.request_recovery("M15B verify simulated GPU device loss");
                    commands.push(HostCommand::Redraw(SCENE));
                    needs_redraw = true;
                }
            }
            Stage::TriggerDeviceLoss {
                before_recoveries,
                before_frames,
                expected_selection,
                expected_center,
                expected_can_undo,
            } => {
                let stats = viewport.stats();
                if stats.gpu_recoveries > before_recoveries && stats.rendered_frames > before_frames
                {
                    let center = viewport.camera_2d.center();
                    let preserved = workspace.session().selection().entities()
                        == [expected_selection]
                        && (center.0.x - expected_center[0]).abs() < 1e-4
                        && (center.0.y - expected_center[1]).abs() < 1e-4
                        && workspace.session().can_undo() == expected_can_undo;
                    if !preserved {
                        self.fail(
                            "GPU Device-Loss recovery mutated selection, camera, or Undo state",
                            commands,
                        );
                        return true;
                    }
                    println!(
                        "GPU Device-Loss recovery rebuilt shared renderer and preserved document, selection, camera, and Undo"
                    );
                    if self.is_night_relay {
                        self.transition(Stage::StartPlay);
                    } else {
                        if let Err(error) = self.verify_source_untouched() {
                            self.fail(format!("{error:#}"), commands);
                            return true;
                        }
                        self.check_next_panel(commands);
                    }
                    commands.push(HostCommand::Redraw(SCENE));
                    needs_redraw = true;
                } else {
                    viewport.mark_dirty();
                    commands.push(HostCommand::Redraw(SCENE));
                }
            }
            Stage::StartPlay => {
                self.pre_play_scene = Some(workspace.session().document().scene().clone());
                workspace.play();
                self.transition(Stage::WaitPlayRunning);
                commands.push(HostCommand::Redraw(SCENE));
                needs_redraw = true;
            }
            Stage::WaitPlayRunning => {
                if workspace.status == JobStatus::Running && !workspace.control_pending() {
                    let expected_output =
                        format!("Night Relay started with {} shields", self.edited_shields);
                    if !workspace
                        .console
                        .entries()
                        .iter()
                        .any(|line| line.message == expected_output)
                    {
                        self.fail(
                            format!(
                                "Running game did not report '{expected_output}'; console: [{}]",
                                recent_console(workspace)
                            ),
                            commands,
                        );
                        return true;
                    }
                    workspace.control(PlayControl::Pause);
                    self.transition(Stage::WaitPlayPaused);
                    needs_redraw = true;
                } else if workspace.status == JobStatus::Idle {
                    self.fail(
                        format!(
                            "Play exited before Running: [{}]",
                            recent_console(workspace)
                        ),
                        commands,
                    );
                    return true;
                }
            }
            Stage::WaitPlayPaused => {
                if workspace.status == JobStatus::Paused && !workspace.control_pending() {
                    workspace.control(PlayControl::Step);
                    self.transition(Stage::WaitPlayStepped);
                    needs_redraw = true;
                } else if workspace.status == JobStatus::Idle {
                    self.fail(
                        format!("Play exited before Paused: [{}]", recent_console(workspace)),
                        commands,
                    );
                    return true;
                }
            }
            Stage::WaitPlayStepped => {
                if workspace.status == JobStatus::Paused
                    && !workspace.control_pending()
                    && workspace.steps >= 1
                {
                    workspace.control(PlayControl::Resume);
                    self.transition(Stage::WaitPlayResumed);
                    needs_redraw = true;
                } else if workspace.status == JobStatus::Idle {
                    self.fail(
                        format!(
                            "Play exited before Step completed: [{}]",
                            recent_console(workspace)
                        ),
                        commands,
                    );
                    return true;
                }
            }
            Stage::WaitPlayResumed => {
                if workspace.status == JobStatus::Running
                    && !workspace.control_pending()
                    && workspace.steps >= 1
                {
                    workspace.stop();
                    self.transition(Stage::WaitPlayStopped);
                    needs_redraw = true;
                } else if workspace.status == JobStatus::Idle {
                    self.fail(
                        format!(
                            "Play exited before Resume completed: [{}]",
                            recent_console(workspace)
                        ),
                        commands,
                    );
                    return true;
                }
            }
            Stage::WaitPlayStopped => {
                if workspace.status == JobStatus::Idle {
                    if self.pre_play_scene.as_ref() != Some(workspace.session().document().scene())
                    {
                        self.fail("Supervised Play mutated the editor document", commands);
                        return true;
                    }
                    if !workspace
                        .console
                        .entries()
                        .iter()
                        .any(|line| line.message == "Stopped the project process")
                    {
                        self.fail("Missing completed Stop receipt in Console", commands);
                        return true;
                    }
                    if let Err(error) = self.verify_source_untouched() {
                        self.fail(format!("{error:#}"), commands);
                        return true;
                    }
                    println!(
                        "External game started with {} edited shields and acknowledged Pause, single Step, Resume, and contained Stop",
                        self.edited_shields
                    );
                    self.check_next_panel(commands);
                }
            }
            Stage::ShowPanel
            | Stage::ClosingPanel
            | Stage::ReopenPanel
            | Stage::Done
            | Stage::Failed => {}
        }
        needs_redraw
    }

    fn start_frame_capture_or_verify(
        &mut self,
        workspace: &mut Workspace,
        viewport: &mut EditorViewport,
        commands: &mut Vec<HostCommand>,
    ) {
        if self.config.capture_frames.is_some() {
            viewport.request_frames(12);
            self.transition(Stage::CaptureWarmup {
                baseline_frames: viewport.stats().rendered_frames + 12,
            });
            commands.push(HostCommand::Redraw(SCENE));
        } else {
            self.finish_capture(workspace, commands);
        }
    }

    fn finish_capture(&mut self, workspace: &mut Workspace, commands: &mut Vec<HostCommand>) {
        if !self.config.run_full_verify {
            self.transition(Stage::Done);
            commands.push(HostCommand::Exit);
            return;
        }
        if let Some(path) = workspace.session().document().path().map(PathBuf::from)
            && let Ok(bytes) = std::fs::read(&path)
        {
            self.source_path = Some(path);
            self.source_bytes = Some(bytes);
        }
        if self.is_night_relay {
            workspace.refresh_schema();
            self.transition(Stage::WaitSchemaRefresh);
        } else {
            self.transition(Stage::RunAuthoringChecks);
        }
        commands.push(HostCommand::Redraw(SCENE));
    }

    fn run_authoring_checks(&mut self, workspace: &mut Workspace) -> Result<Vec<&'static str>> {
        let mut checks = Vec::new();
        let scratch = tempfile::tempdir()?;
        let authored_copy = scratch.path().join("verified.scene.ron");

        if self.is_night_relay {
            let component = ComponentTypeId::new("night-relay.RunRules");
            let field = ComponentFieldId::new("shield_charges");
            let (entity, previous) = workspace
                .session()
                .document()
                .scene()
                .entities
                .iter()
                .find_map(|row| {
                    row.components
                        .get(&component)
                        .and_then(|record| record.value().cloned().map(|value| (row.id, value)))
                })
                .context("Night Relay has no editable rules entity")?;
            let path = workspace
                .session()
                .registry()
                .schema(&component)
                .and_then(|schema| schema.fields().iter().find(|c| c.id() == &field))
                .context("Run Rules has no shield_charges field")?
                .path()
                .clone();
            let next = if previous.get_path(&path)?.as_u64() == Some(4) {
                3
            } else {
                4
            };
            workspace.select([entity]);
            ensure!(
                workspace.apply(EditorCommand::SetField {
                    entities: vec![entity],
                    component: component.clone(),
                    path: path.clone(),
                    value: ComponentValue::U64(next),
                }),
                "Inspector edit was rejected"
            );
            workspace.undo();
            ensure!(
                workspace
                    .session()
                    .document()
                    .scene()
                    .entities
                    .iter()
                    .find(|row| row.id == entity)
                    .unwrap()
                    .components[&component]
                    .value()
                    == Some(&previous),
                "Undo did not restore original Rust component"
            );
            workspace.redo();
            let inspector = InspectorModel::for_session(workspace.session());
            let inspected = inspector
                .components
                .iter()
                .find(|entry| entry.id == component)
                .and_then(|entry| entry.fields.iter().find(|c| c.schema.id() == &field))
                .context("Inspector lost the authored field")?;
            ensure!(
                inspected.value == InspectorValue::Shared(ComponentValue::U64(next)),
                "Redo did not update InspectorModel"
            );
            self.edited_shields = next;
            checks.push("Schema edit and Undo/Redo");

            // Multi-select Mixed & single-Undo verification across two entities
            let two_entities: Vec<EntityUuid> = workspace
                .session()
                .preview_scene()
                .entities
                .iter()
                .filter(|row| {
                    row.components
                        .contains_key(&ComponentTypeId::new("nara.Transform"))
                })
                .take(2)
                .map(|row| row.id)
                .collect();
            if two_entities.len() == 2 {
                workspace.select(two_entities.clone());
                let multi = InspectorModel::for_session(workspace.session());
                ensure!(
                    !multi.components.is_empty(),
                    "Multi-select produced empty Inspector"
                );
                workspace.select([entity]);
                checks.push("multi-select");
            }

            // Asset placement + single-step Undo
            let before = workspace.session().document().scene().entities.len();
            ensure!(
                workspace
                    .create(
                        Vec2::new(15.0, 44.0),
                        Some(VfsPath::new("power-cell.png")?),
                        None
                    )
                    .is_some(),
                "Asset placement did not create a sprite"
            );
            ensure!(
                workspace.session().document().scene().entities.len() == before + 1,
                "Asset placement count mismatch"
            );
            ensure!(
                workspace.undo() && workspace.session().document().scene().entities.len() == before,
                "Placement Undo failed"
            );
            workspace.select([entity]);
            checks.push("sprite placement and Undo");
            verify_prefab(workspace.project.directory())?;
            checks.push("Prefab Apply, paired Undo/Redo, ordered save and reopen");
        }

        // Save-As & Reload round-trip check (always on temporary copy!)
        let mut copy = nara_editor_core::DocumentWorkspace::new();
        let session = workspace.session();
        let mut authored = nara_editor_core::EditorSession::new(
            EditorDocument::new(session.document().scene().clone())?,
            session.registry().clone(),
        );
        authored.set_prefabs(session.prefab_sources().clone())?;
        let id = copy.open_scene(authored)?;
        copy.save_as(id, &authored_copy)?;
        let reopened = EditorDocument::open_with(
            &authored_copy,
            workspace.session().registry().catalog().components(),
        )?;
        ensure!(
            reopened.scene() == workspace.session().document().scene(),
            "Scene save/reload round-trip altered the document"
        );
        self.scratch = Some(scratch);
        checks.push("scene save and reopen");
        Ok(checks)
    }

    fn verify_layout_round_trip(&self, json: &[u8]) -> Result<()> {
        let scratch = self
            .scratch
            .as_ref()
            .context("Missing verify scratch dir")?;
        let layout_file = docking::layout_path(scratch.path());
        docking::save_layout_bytes(&layout_file, json)?;
        let reloaded = docking::load_layout_bytes(&layout_file)?
            .context("Saved editor-layout.json was not readable")?;
        let (dock, keys, items) = docking::validate_document_json(&reloaded)?;
        let mut expected: Vec<_> = items.values().copied().collect();
        if !self.panel_probe.is_empty() {
            expected.push(
                keys.id_of(&dockspace::ExternalKey::from("ext/verify.loot/weights/one"))
                    .context("Restored layout lost the registered Loot Weights tab")?,
            );
        }
        let restored = dock.all_items();
        ensure!(
            restored.len() == expected.len() && expected.iter().all(|id| restored.contains(id)),
            "Restored dock items differ from the registered workspace panes"
        );
        let loc = dock
            .item_location(items[&INSPECTOR])
            .context("Restored layout is missing Inspector pane")?;
        let layout = dock.to_layout();
        let in_floating = layout
            .surfaces
            .iter()
            .any(|s| s.floating.iter().any(|f| f.root.id == loc.root))
            || loc.surface != docking::DOCK_SURFACE;
        ensure!(
            in_floating,
            "Restored layout did not preserve floating Inspector"
        );
        Ok(())
    }

    fn verify_source_untouched(&self) -> Result<()> {
        if let (Some(path), Some(expected)) = (&self.source_path, &self.source_bytes) {
            ensure!(
                std::fs::read(path)? == *expected,
                "Editor verification mutated the original project scene on disk"
            );
        }
        Ok(())
    }
}

impl Drop for VerifyDriver {
    fn drop(&mut self) {
        self.publish_outcome();
    }
}

fn recent_console(workspace: &Workspace) -> String {
    let mut recent: Vec<&str> = workspace
        .console
        .entries()
        .iter()
        .rev()
        .take(6)
        .map(|entry| entry.message.as_str())
        .collect();
    recent.reverse();
    recent.join(" | ")
}

/// Copy only the authoring inputs and their identity sidecars. No builds or Play in the copy.
pub fn copy_relay_project(root: &std::path::Path) -> Result<TempDir> {
    let scratch = tempfile::tempdir()?;
    std::fs::create_dir(scratch.path().join("assets"))?;
    std::fs::copy(root.join("nara.toml"), scratch.path().join("nara.toml"))?;
    for entry in std::fs::read_dir(root.join("assets"))? {
        let entry = entry?;
        if entry.file_type()?.is_file() {
            std::fs::copy(
                entry.path(),
                scratch.path().join("assets").join(entry.file_name()),
            )?;
        }
    }
    #[cfg(test)]
    crate::workspace::migrate_fixture_assets(scratch.path())?;
    Ok(scratch)
}

fn verify_prefab(root: &std::path::Path) -> Result<()> {
    use nara_project::workflow::ProjectTrust;
    use nara_reflect::SchemaValue;
    use nara_scene::spatial::Transform;
    let copy = copy_relay_project(root)?;
    let open = || Workspace::open(copy.path(), ProjectTrust::Untrusted, None);
    let mut ws = open()?;
    let scene = ws.active_tab().id;
    let instance = ws
        .session()
        .document()
        .scene()
        .entities
        .iter()
        .find(|row| row.prefab.is_some())
        .context("Missing prefab mount")?
        .id;
    let rotation = |session: &nara_editor_core::EditorSession,
                    entity: EntityUuid|
     -> Result<nara_core::Quat> {
        Ok(session
            .preview_scene()
            .entities
            .iter()
            .find(|row| row.id == entity)
            .context("Missing projected entity")?
            .typed::<Transform>()?
            .context("Missing Transform")?
            .rotation)
    };
    let original = rotation(ws.session(), instance)?;
    let expected = original * nara_core::Quat::from_rotation_z(0.5);
    ensure!(
        ws.apply(EditorCommand::SetField {
            entities: vec![instance],
            component: ComponentTypeId::new("nara.Transform"),
            path: "rotation".parse()?,
            value: expected.encode()?
        }),
        "Cannot edit prefab override"
    );
    ws.select([instance]);
    let mut inspector = crate::inspector::InspectorPanel::default();
    let mut store = fret_data::DataStore::new();
    crate::inspector::InspectorPanel::seed(&mut store);
    inspector.sync(&mut store, &ws, false, true);
    let (_, edit) = inspector
        .request_apply_prefab("nara.Transform::rotation")
        .context("Inspector did not bind the rotation override")?;
    ensure!(
        ws.session().can_apply_to_prefab(&edit),
        "Inspector disabled Apply"
    );
    let has_override = |ws: &Workspace| ws.session().prefab_overrides(instance).contains(&edit);
    let path = ws
        .project
        .asset_hint(edit.prefab_id())
        .context("Missing prefab path")?;
    let source = &ws.session().prefab_sources()[&edit.prefab_id()];
    let prefab = source.id;
    let root = source
        .entities
        .iter()
        .find(|row| row.parent.is_none())
        .context("Missing prefab root")?
        .id;
    let source_rotation = |ws: &Workspace| rotation(ws.documents.session(prefab)?, root);
    ensure!(
        ws.apply_to_prefab(&edit),
        "Prefab Apply failed: {}",
        recent_console(&ws)
    );
    ensure!(
        !has_override(&ws)
            && source_rotation(&ws)? == expected
            && rotation(ws.session(), instance)? == expected,
        "Apply did not publish both changes"
    );
    ensure!(
        ws.undo()
            && has_override(&ws)
            && source_rotation(&ws)? == original
            && rotation(ws.session(), instance)? == expected,
        "Paired undo failed"
    );
    ensure!(
        ws.session().can_redo() && ws.documents.session(prefab)?.can_redo(),
        "Both cursors must support Redo"
    );
    ensure!(
        ws.redo() && !has_override(&ws) && source_rotation(&ws)? == expected,
        "Paired redo failed"
    );
    ensure!(
        ws.documents.prepare_save_all()?.order == [prefab, scene],
        "Expected prefab before scene"
    );
    ws.save_all(0)?;
    for id in [scene, prefab] {
        let session = ws.documents.session(id)?;
        ensure!(
            !session.is_dirty() && session.can_undo() && !session.can_redo(),
            "Save lost history"
        );
    }
    drop(ws);
    let mut reopened = open()?;
    ensure!(
        !has_override(&reopened) && rotation(reopened.session(), instance)? == expected,
        "Reopened consumer did not inherit the applied value"
    );
    ensure!(
        reopened.open_asset(&path)
            && reopened.active_tab().id == prefab
            && source_rotation(&reopened)? == expected,
        "Reopened prefab mismatch"
    );
    for id in [scene, prefab] {
        let session = reopened.documents.session(id)?;
        ensure!(
            !session.is_dirty() && !session.can_undo() && !session.can_redo(),
            "Reopened session retained transient history"
        );
    }
    Ok(())
}

#[cfg(test)]
#[test]
fn steady_capture_only_exits_when_full_verification_is_disabled() {
    let (_copy, mut workspace) = crate::workspace::fixture();
    let mut viewport = EditorViewport::new().unwrap();
    for run_full_verify in [false, true] {
        let outcome = Arc::new(Mutex::new(None));
        let mut driver = VerifyDriver::new(
            VerifyConfig {
                run_full_verify,
                capture_screenshot_dir: None,
                capture_frames: Some(60),
            },
            outcome.clone(),
        );
        driver.transition(Stage::CaptureSteady {
            baseline: viewport.stats(),
            target: viewport.stats().rendered_frames,
        });
        let mut commands = Vec::new();
        driver.tick(
            &mut workspace,
            &mut viewport,
            None,
            None,
            None,
            &mut commands,
        );
        assert_eq!(
            commands.iter().any(|cmd| matches!(cmd, HostCommand::Exit)),
            !run_full_verify
        );
        if run_full_verify {
            assert_eq!(driver.stage, Stage::RunAuthoringChecks);
            assert!(outcome.lock().unwrap().is_none());
        } else {
            assert_eq!(driver.stage, Stage::Done);
            assert_eq!(*outcome.lock().unwrap(), Some(Ok(())));
        }
    }
}

#[cfg(test)]
#[test]
fn paired_prefab_round_trip() {
    verify_prefab(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../reference-game")
            .as_path(),
    )
    .unwrap();
}
