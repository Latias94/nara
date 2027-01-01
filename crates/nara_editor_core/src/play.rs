//! Supervised external Play, with an isolated authoring snapshot for opt-in games.

use std::{
    collections::BTreeMap,
    ffi::OsString,
    io,
    path::Path,
    process::ExitStatus,
    sync::{
        Arc, Weak,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use nara_cook::project::{CargoPackage, ProjectCheckError, read_project_manifest};
use nara_core::AssetId;
use nara_dev_protocol::dev_channel::{DevControlCommand, DevControlEvent, TOPIC_CONTROL};
use nara_manifest::EditorPlayMode;
use nara_reflect::{ComponentSchema, ComponentSchemaCatalog};
use nara_scene::authoring::{
    SceneComponent, SceneDocument, SceneDocumentError,
    prefab::{PrefabError, expand_prefab_variant_for_editor, expand_prefabs_for_editor},
};
use tempfile::TempDir;
use thiserror::Error;

pub use nara_dev_protocol::dev_channel::{DevChannelFrame, PerfSummaryV2};
pub use nara_dev_protocol::session_rpc::{PerfObservation, PerfQuery};
pub mod process;
pub use process::{
    BuildDiagnostic, BuildError, BuildEvent, BuildRequest, DiagnosticSpan, OutputLine,
    OutputStream, PlayChannelState, PlayControl, PlayProcess, ProjectTrust, build,
    build_interruptible,
};

mod live;
pub use live::*;

const RESPONSE_TIMEOUT: Duration = Duration::from_secs(30);
const FINAL_REPLY_GRACE: Duration = Duration::from_millis(75);
const STOPPED_EXIT_GRACE: Duration = Duration::from_millis(750);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlayState {
    Starting,
    Running,
    Paused,
    Exited(ExitStatus),
}

#[derive(Debug, Error)]
pub enum PlayError {
    #[error(transparent)]
    Project(#[from] ProjectCheckError),
    #[error(transparent)]
    Build(#[from] BuildError),
    #[error(transparent)]
    Scene(#[from] SceneDocumentError),
    #[error(transparent)]
    Prefab(#[from] PrefabError),
    #[error(transparent)]
    PrefabProject(#[from] crate::ProjectError),
    #[error(transparent)]
    Schema(#[from] nara_reflect::ComponentRegistryError),
    #[error("the Play snapshot cannot preserve prefab provenance")]
    PrefabProvenance,
    #[error(transparent)]
    Io(#[from] io::Error),
    #[error("launching a game requires a trusted project")]
    Untrusted,
    #[error("Play was cancelled")]
    Cancelled,
    #[error("{0:?} requires a project that opts into snapshot Play")]
    SnapshotControlRequired(PlayControl),
    #[error("{0:?} is unavailable while Play is {1:?} or awaiting an acknowledgment")]
    ControlUnavailable(PlayControl, PlayState),
    #[error("the game did not acknowledge the editor control")]
    NoAcknowledgment,
    #[error("the game rejected the editor control: {0}")]
    ControlRejected(String),
    #[error("the game disconnected its development channel")]
    ChannelDisconnected,
    #[error("Shutdown requires a ready snapshot Play session with no pending control")]
    ShutdownUnavailable,
}

/// Flattens the captured authoring inputs so a later prefab edit cannot change this Play launch.
///
/// `None` means that prefab-local opaque values still need a project Schema before their
/// expanded forms can be serialized with a single asset table.
pub fn flatten_snapshot(
    captured: &SceneDocument,
    prefabs: &BTreeMap<AssetId, SceneDocument>,
    catalog: &ComponentSchemaCatalog,
) -> Result<Option<SceneDocument>, PlayError> {
    if captured.variant.is_none()
        && !captured
            .entities
            .iter()
            .any(|entity| entity.prefab.is_some())
    {
        return Ok(Some(captured.clone()));
    }
    let mut source = captured.clone();
    source.resolve_unknown_components(catalog.components())?;
    let load = |id: AssetId| {
        let mut doc = prefabs
            .get(&id)
            .cloned()
            .ok_or_else(|| format!("prefab {id} was not captured"))?;
        doc.resolve_unknown_components(catalog.components())
            .map_err(|error| error.to_string())?;
        Ok::<_, String>(doc)
    };
    let expanded = if source.variant.is_some() {
        let synthetic_id =
            AssetId::try_from_uuid(source.id.as_uuid()).map_err(|_| PlayError::PrefabProvenance)?;
        expand_prefab_variant_for_editor(synthetic_id, &source, catalog, load)?
    } else {
        expand_prefabs_for_editor(&source, catalog, load)?
    };
    if !expanded.deferred_overrides.is_empty()
        || expanded.document.entities.iter().any(|row| {
            expanded.provenance.contains_key(&row.id)
                && row
                    .components
                    .values()
                    .any(|component| matches!(component, SceneComponent::Unknown(_)))
        })
    {
        return Ok(None);
    }
    let origins =
        live::prefab_origins(&source, prefabs, &expanded).ok_or(PlayError::PrefabProvenance)?;
    let mut document = expanded.document;
    live::attach_prefab_origins(&mut document, &origins)?;
    Ok(Some(document))
}

/// Owns a supervised game and any temporary authoring snapshot it opens.
pub struct PlayModeSession {
    local_id: u64,
    process: PlayProcess,
    mode: EditorPlayMode,
    snapshot: Option<Snapshot>,
    state: PlayState,
    completed_steps: u64,
    policy_paused: bool,
    live_reply: Option<live::PendingLiveReply>,
    play_sample: Option<PendingPlaySample>,
    post_play_review: Option<PostPlayReview>,
}

/// Owns the right to collect one fresh runtime sample from its originating Play session.
/// Dropping the request releases it.
pub struct PlaySampleRequest(Arc<()>);

struct PendingPlaySample {
    owner: Weak<()>,
    reply: live::PendingLiveReply,
}

struct Snapshot {
    _directory: TempDir,
    reply: SnapshotReply,
    baseline: PlayBaselineSnapshot,
    samples: live::LiveSampleCache,
    writes: live::PendingWrites,
    stop: StopFacts,
}

#[derive(Clone)]
enum SnapshotReply {
    Ready(Instant),
    Control {
        control: DevControlCommand,
        sequence: u64,
        deadline: Instant,
    },
    Idle,
    Stopping,
    Closed,
}

#[derive(Default)]
struct StopFacts {
    requested_while_running: bool,
    shutdown_sequence: Option<u64>,
    stopped_ack: bool,
    unexpected_disconnect: bool,
    force_stop_requested: bool,
}

impl StopFacts {
    fn ended_unexpectedly(&self, status: ExitStatus) -> bool {
        if self.unexpected_disconnect {
            return true;
        }
        if status.success() {
            return !(self.requested_while_running || self.stopped_ack);
        }
        self.stopped_ack || !self.force_stop_requested || !status_matches_termination(status)
    }
}

#[cfg(windows)]
fn status_matches_termination(status: ExitStatus) -> bool {
    // PlayProcess terminates Windows jobs with exit code 1.
    status.code() == Some(1)
}

#[cfg(unix)]
fn status_matches_termination(status: ExitStatus) -> bool {
    use std::os::unix::process::ExitStatusExt;

    // PlayProcess sends SIGTERM (15), then SIGKILL (9), on the supported Unix targets.
    matches!(status.signal(), Some(15 | 9))
}

impl PlayModeSession {
    /// Builds and launches the project's default binary according to its Play setting.
    /// Call on a background worker. `poll` delivers game output and handles snapshot replies.
    pub fn start(
        project: &Path,
        scene: &SceneDocument,
        schemas: &[ComponentSchema],
        trust: ProjectTrust,
        mut cancel: impl FnMut() -> bool,
        emit: impl FnMut(BuildEvent),
    ) -> Result<Self, PlayError> {
        if trust != ProjectTrust::Trusted {
            return Err(PlayError::Untrusted);
        }
        let manifest = read_project_manifest(project)?;
        let mode = manifest.editor.play;
        let entry_asset =
            manifest
                .delivery
                .as_ref()
                .and_then(|delivery| match delivery.scenes.as_slice() {
                    [entry] => Some(*entry),
                    _ => None,
                });
        let prepared = if mode == EditorPlayMode::Snapshot {
            let catalog = ComponentSchemaCatalog::from_components(schemas.to_vec())?;
            let snapshot = if scene.variant.is_some()
                || scene.entities.iter().any(|row| row.prefab.is_some())
            {
                let prefabs = crate::EditorProject::open(project)?.load_prefabs(scene, schemas)?;
                flatten_snapshot(scene, &prefabs, &catalog)?.ok_or(PlayError::PrefabProvenance)?
            } else {
                scene.clone()
            };
            Some(PlayBaselineSnapshot::for_launch(
                snapshot,
                catalog,
                entry_asset,
            ))
        } else {
            None
        };
        let package = CargoPackage::read(project)?;
        let binary = package.default_binary();
        let mut features: Vec<_> = package
            .required_features(binary)
            .iter()
            .map(String::as_str)
            .collect();
        if mode == EditorPlayMode::Snapshot
            && package.has_feature("editor-play")
            && !features.contains(&"editor-play")
        {
            features.push("editor-play");
        }
        let request = BuildRequest {
            features: &features,
            ..BuildRequest::new(project, package.name(), binary)
        };
        let executable = match build_interruptible(&request, trust, &mut cancel, emit) {
            Err(BuildError::Interrupted) => return Err(PlayError::Cancelled),
            result => result?,
        };
        if cancel() {
            return Err(PlayError::Cancelled);
        }
        match prepared {
            None => Self::launch_external(project, &executable, &[], trust),
            Some(baseline) => {
                Self::launch_snapshot(project, &executable, trust, baseline, |path| {
                    vec![OsString::from("--editor-play"), path.as_os_str().to_owned()]
                })
            }
        }
    }

    /// Supervise an already built external game using the same trust and process
    /// lifetime rules as the project build workflow.
    pub fn launch_external(
        project: &Path,
        executable: &Path,
        arguments: &[OsString],
        trust: ProjectTrust,
    ) -> Result<Self, PlayError> {
        if trust != ProjectTrust::Trusted {
            return Err(PlayError::Untrusted);
        }
        Ok(Self::new(
            PlayProcess::launch(project, executable, arguments, trust)?,
            None,
        ))
    }

    /// Stages a prepared baseline and supervises an existing executable on the Play channel.
    /// The argument builder receives the snapshot path, which stays valid until Play ends.
    pub fn launch_snapshot(
        project: &Path,
        executable: &Path,
        trust: ProjectTrust,
        baseline: PlayBaselineSnapshot,
        arguments: impl FnOnce(&Path) -> Vec<OsString>,
    ) -> Result<Self, PlayError> {
        if trust != ProjectTrust::Trusted {
            return Err(PlayError::Untrusted);
        }
        let snapshot = tempfile::Builder::new()
            .prefix("nara-editor-play-")
            .tempdir()?;
        let path = snapshot.path().join("play.scene.ron");
        baseline.write_scene(&path)?;
        let process =
            PlayProcess::launch_controlled(project, executable, &arguments(&path), trust)?;
        Ok(Self::new(process, Some((snapshot, baseline))))
    }

    fn new(process: PlayProcess, launch: Option<(TempDir, PlayBaselineSnapshot)>) -> Self {
        let snapshot = launch.map(|(directory, baseline)| Snapshot {
            _directory: directory,
            reply: SnapshotReply::Ready(Instant::now() + RESPONSE_TIMEOUT),
            baseline,
            samples: live::LiveSampleCache::default(),
            writes: live::PendingWrites::default(),
            stop: StopFacts::default(),
        });
        let (mode, state) = if snapshot.is_some() {
            (EditorPlayMode::Snapshot, PlayState::Starting)
        } else {
            (EditorPlayMode::External, PlayState::Running)
        };
        Self {
            local_id: {
                static NEXT_PLAY_ID: AtomicU64 = AtomicU64::new(1);
                NEXT_PLAY_ID.fetch_add(1, Ordering::Relaxed)
            },
            process,
            mode,
            snapshot,
            state,
            completed_steps: 0,
            policy_paused: false,
            live_reply: None,
            play_sample: None,
            post_play_review: None,
        }
    }

    pub fn mode(&self) -> EditorPlayMode {
        self.mode
    }

    pub fn state(&self) -> PlayState {
        self.state
    }

    pub fn local_session_id(&self) -> u64 {
        self.local_id
    }

    pub fn leader_exited(&mut self) -> io::Result<bool> {
        self.process.leader_exited()
    }

    pub fn pending_control(&self) -> Option<PlayControl> {
        match self.snapshot.as_ref()?.reply {
            SnapshotReply::Control { ref control, .. } => match control {
                DevControlCommand::Pause => Some(PlayControl::Pause),
                DevControlCommand::Resume => Some(PlayControl::Resume),
                DevControlCommand::StepFixed { ticks: 1 } => Some(PlayControl::Step),
                _ => None,
            },
            _ => None,
        }
    }

    pub fn completed_steps(&self) -> u64 {
        self.completed_steps
    }

    pub fn control(&mut self, control: PlayControl) -> Result<(), PlayError> {
        let Some(snapshot) = &mut self.snapshot else {
            return Err(match self.mode {
                EditorPlayMode::Snapshot => PlayError::ControlUnavailable(control, self.state),
                EditorPlayMode::External => PlayError::SnapshotControlRequired(control),
            });
        };
        if !matches!(snapshot.reply, SnapshotReply::Idle)
            || !(self.policy_paused && control == PlayControl::Pause
                || matches!(
                    (self.state, control),
                    (PlayState::Running, PlayControl::Pause)
                        | (PlayState::Paused, PlayControl::Resume | PlayControl::Step)
                ))
        {
            return Err(PlayError::ControlUnavailable(control, self.state));
        }
        let sequence = self.process.send_control(control)?;
        snapshot.reply = SnapshotReply::Control {
            control: control.into(),
            sequence,
            deadline: Instant::now() + RESPONSE_TIMEOUT,
        };
        Ok(())
    }

    /// Asks a ready snapshot game to retire at its runtime boundary.
    pub fn shutdown(&mut self) -> Result<(), PlayError> {
        let Some(snapshot) = &mut self.snapshot else {
            return Err(PlayError::ShutdownUnavailable);
        };
        if !matches!(snapshot.reply, SnapshotReply::Idle) {
            return Err(PlayError::ShutdownUnavailable);
        }
        let control = DevControlCommand::Stop;
        let sequence = self
            .process
            .send_channel_frame(control.clone().into_frame())?;
        snapshot.stop.shutdown_sequence = Some(sequence);
        snapshot.reply = SnapshotReply::Control {
            control,
            sequence,
            deadline: Instant::now() + RESPONSE_TIMEOUT,
        };
        Ok(())
    }

    pub fn send_channel_frame(&mut self, frame: DevChannelFrame) -> Result<u64, PlayError> {
        if frame.topic == TOPIC_CONTROL {
            return Err(
                io::Error::new(io::ErrorKind::InvalidInput, "use a typed Play control").into(),
            );
        }
        Ok(self.process.send_channel_frame(frame)?)
    }

    /// Delivers available frames and applies authenticated readiness and control acknowledgments.
    pub fn poll_channel_frames(
        &mut self,
        emit: impl FnMut(DevChannelFrame),
    ) -> Result<(), PlayError> {
        self.poll_inner(None, emit).map(|_| ())
    }

    pub fn poll(&mut self, emit: impl FnMut(OutputLine)) -> Result<PlayState, PlayError> {
        self.poll_with_channel_frames(emit, |_| {})
    }

    /// Polls output, process state and the development channel in one call.
    /// Use this in place of [`Self::poll`] to consume telemetry and plugin frames.
    pub fn poll_with_channel_frames(
        &mut self,
        mut emit_output: impl FnMut(OutputLine),
        emit_frame: impl FnMut(DevChannelFrame),
    ) -> Result<PlayState, PlayError> {
        self.poll_inner(Some(&mut emit_output), emit_frame)
    }

    fn poll_inner(
        &mut self,
        emit_output: Option<&mut dyn FnMut(OutputLine)>,
        mut emit_frame: impl FnMut(DevChannelFrame),
    ) -> Result<PlayState, PlayError> {
        let _ = self
            .play_sample
            .take_if(|sample| sample.owner.strong_count() == 0);
        let mut result = Ok(());
        let receive = |frame: DevChannelFrame| {
            if let Some(pending) = &mut self.live_reply {
                pending.receive(&frame, self.snapshot.as_mut());
            }
            if let Some(sample) = &mut self.play_sample {
                sample.reply.receive(&frame, None);
            }
            if self.policy_paused && PerfSummaryV2::decode(&frame).is_some_and(|s| !s.paused) {
                self.state = PlayState::Running;
                self.policy_paused = false;
            }
            if frame.topic == TOPIC_CONTROL
                && let Some(snapshot) = &mut self.snapshot
            {
                if let SnapshotReply::Control {
                    sequence,
                    control: DevControlCommand::Resume | DevControlCommand::Pause,
                    ..
                } = &snapshot.reply
                    && *sequence == frame.sequence
                {
                    match DevControlEvent::from_frame(&frame) {
                        Ok(DevControlEvent::ResumedPolicyPaused) => self.policy_paused = true,
                        Ok(DevControlEvent::Paused | DevControlEvent::Running) => {
                            self.policy_paused = false
                        }
                        _ => {}
                    }
                }
                let control =
                    snapshot.receive_control(&frame, &mut self.state, &mut self.completed_steps);
                if result.is_ok() {
                    result = control;
                }
            }
            emit_frame(frame);
        };
        let status = match emit_output {
            Some(emit_output) => self.process.poll_with_channel_frames(emit_output, receive),
            None => self.process.poll_channel_frames(receive).map(|()| None),
        };
        match status {
            Ok(Some(status)) => {
                self.finish(status);
                return Ok(self.state);
            }
            Ok(None) => {}
            Err(error) => {
                let reason = if self.process.leader_exited().unwrap_or(false) {
                    UnknownOutcomeReason::SessionExited
                } else {
                    UnknownOutcomeReason::Disconnected
                };
                if matches!(reason, UnknownOutcomeReason::Disconnected)
                    && let Some(snapshot) = &mut self.snapshot
                {
                    snapshot.note_disconnect();
                }
                self.close_controls(reason);
                return Err(error.into());
            }
        }
        if self.process.channel_state() == Some(PlayChannelState::Disconnected) {
            let leader_exited = self.process.leader_exited()?;
            self.close_live_replies(if leader_exited {
                UnknownOutcomeReason::SessionExited
            } else {
                UnknownOutcomeReason::Disconnected
            });
            if !leader_exited && let Some(snapshot) = &mut self.snapshot {
                snapshot.note_disconnect();
                if !matches!(
                    snapshot.reply,
                    SnapshotReply::Closed | SnapshotReply::Stopping
                ) && !snapshot.stop.requested_while_running
                {
                    snapshot.reply = SnapshotReply::Closed;
                    return Err(PlayError::ChannelDisconnected);
                }
            }
        }
        if let Some(snapshot) = &mut self.snapshot {
            result = result.and_then(|()| snapshot.check_deadline());
        }
        result?;
        Ok(self.state)
    }

    /// Terminates and reaps the complete game process tree, retaining any final replies.
    pub fn stop(&mut self, emit: impl FnMut(OutputLine)) -> Result<ExitStatus, PlayError> {
        self.stop_with_channel_frames(emit, |_| {})
    }

    /// Delivers queued telemetry alongside control replies during graceful shutdown.
    pub fn stop_with_channel_frames(
        &mut self,
        mut emit: impl FnMut(OutputLine),
        mut emit_frame: impl FnMut(DevChannelFrame),
    ) -> Result<ExitStatus, PlayError> {
        if let Some(snapshot) = &mut self.snapshot {
            let running = !self.process.leader_exited()?;
            if running && self.process.channel_state() == Some(PlayChannelState::Disconnected) {
                snapshot.note_disconnect();
            }
            snapshot.stop.requested_while_running |= running;

            let started = Instant::now();
            loop {
                // Use the same receiver as poll, including its final-frame drain on exit.
                if let Ok(PlayState::Exited(status)) =
                    self.poll_with_channel_frames(&mut emit, &mut emit_frame)
                {
                    return Ok(status);
                }
                if !self.awaiting_final_reply(started) {
                    break;
                }
                std::thread::sleep(Duration::from_millis(1));
            }
            if let Some(snapshot) = &mut self.snapshot {
                snapshot.stop.force_stop_requested = !self.process.leader_exited()?;
            }
        }
        let status = self.process.stop(emit)?;
        self.finish(status);
        Ok(status)
    }

    fn awaiting_final_reply(&self, started: Instant) -> bool {
        if self.process.is_draining_exit() {
            return true;
        }
        let Some(snapshot) = &self.snapshot else {
            return false;
        };
        if snapshot.stop.stopped_ack {
            return started.elapsed() < STOPPED_EXIT_GRACE;
        }
        started.elapsed() < FINAL_REPLY_GRACE
            && self.process.channel_state() != Some(PlayChannelState::Disconnected)
            && (self
                .live_reply
                .as_ref()
                .is_some_and(live::PendingLiveReply::is_pending)
                || matches!(snapshot.reply, SnapshotReply::Control { .. })
                || snapshot.stop.shutdown_sequence.is_some())
    }

    pub fn post_play_review(&self) -> Option<&PostPlayReview> {
        self.post_play_review.as_ref()
    }

    pub fn take_post_play_review(&mut self) -> Option<PostPlayReview> {
        self.post_play_review.take()
    }

    fn finish(&mut self, status: ExitStatus) {
        self.state = PlayState::Exited(status);
        self.close_controls(UnknownOutcomeReason::SessionExited);
        if let Some(snapshot) = self.snapshot.take() {
            let ended_unexpectedly = snapshot.stop.ended_unexpectedly(status);
            self.post_play_review = Some(PostPlayReview::from_snapshot(
                snapshot,
                status,
                ended_unexpectedly,
            ));
        }
    }

    fn close_controls(&mut self, reason: UnknownOutcomeReason) {
        if let Some(snapshot) = &mut self.snapshot {
            snapshot.reply = SnapshotReply::Closed;
        }
        self.close_live_replies(reason);
    }

    fn close_live_replies(&mut self, reason: UnknownOutcomeReason) {
        if let Some(pending) = &mut self.live_reply {
            pending.close(reason);
        }
        if let Some(sample) = &mut self.play_sample {
            sample.reply.close(reason);
        }
    }
}

impl Snapshot {
    fn note_disconnect(&mut self) {
        self.stop.unexpected_disconnect |=
            !self.stop.force_stop_requested && !self.stop.stopped_ack;
    }

    fn receive_control(
        &mut self,
        frame: &DevChannelFrame,
        state: &mut PlayState,
        completed_steps: &mut u64,
    ) -> Result<(), PlayError> {
        if self.stop.shutdown_sequence == Some(frame.sequence)
            && DevControlEvent::from_frame(frame)? == DevControlEvent::Stopped
        {
            self.stop.stopped_ack = true;
            self.reply = SnapshotReply::Stopping;
            return Ok(());
        }
        self.check_deadline()?;
        self.apply_control_frame(frame, state, completed_steps)
    }

    fn check_deadline(&mut self) -> Result<(), PlayError> {
        if let SnapshotReply::Ready(deadline) | SnapshotReply::Control { deadline, .. } = self.reply
            && Instant::now() >= deadline
        {
            self.reply = SnapshotReply::Closed;
            return Err(PlayError::NoAcknowledgment);
        }
        Ok(())
    }

    fn apply_control_frame(
        &mut self,
        frame: &DevChannelFrame,
        state: &mut PlayState,
        completed_steps: &mut u64,
    ) -> Result<(), PlayError> {
        if matches!(
            self.reply,
            SnapshotReply::Closed | SnapshotReply::Idle | SnapshotReply::Stopping
        ) {
            return Ok(());
        }
        match (&self.reply, DevControlEvent::from_frame(frame)?) {
            (SnapshotReply::Ready(_), DevControlEvent::Ready) => *state = PlayState::Running,
            (
                SnapshotReply::Control {
                    sequence, control, ..
                },
                event,
            ) if frame.sequence == *sequence => match (control, event) {
                (DevControlCommand::Pause, DevControlEvent::Paused) => *state = PlayState::Paused,
                (DevControlCommand::Resume, DevControlEvent::ResumedPolicyPaused) => {
                    *state = PlayState::Paused
                }
                (DevControlCommand::Resume, DevControlEvent::Running) => {
                    *state = PlayState::Running
                }
                (DevControlCommand::StepFixed { ticks: 1 }, DevControlEvent::Stepped) => {
                    *completed_steps = completed_steps.saturating_add(1);
                }
                (_, DevControlEvent::Rejected { reason }) => {
                    self.reply = SnapshotReply::Idle;
                    return Err(PlayError::ControlRejected(reason));
                }
                _ => return Ok(()),
            },
            _ => return Ok(()),
        }
        self.reply = SnapshotReply::Idle;
        Ok(())
    }
}

#[cfg(test)]
#[path = "../tests/unit/play/mod.rs"]
pub(crate) mod tests;
