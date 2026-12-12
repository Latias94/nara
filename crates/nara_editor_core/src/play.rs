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

use nara_core::AssetId;
use nara_dev_protocol::dev_channel::{
    DevChannelFrame, DevControlCommand, DevControlEvent, TOPIC_CONTROL,
};
use nara_project::{
    EditorPlayMode,
    play::{
        BuildError, BuildEvent, BuildRequest, OutputLine, PlayChannelState, PlayProcess,
        build_interruptible,
    },
    workflow::{CargoPackage, ProjectCheckError, ProjectTrust, read_project_manifest},
};
use nara_reflect::{ComponentSchema, ComponentSchemaCatalog};
use nara_scene::authoring::{
    SceneComponent, SceneDocument, SceneDocumentError,
    prefab::{PrefabError, expand_prefabs_for_editor},
};
use tempfile::TempDir;
use thiserror::Error;

pub use nara_project::play::PlayControl;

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
    if !captured
        .entities
        .iter()
        .any(|entity| entity.prefab.is_some())
    {
        return Ok(Some(captured.clone()));
    }
    let mut source = captured.clone();
    source.resolve_unknown_components(catalog.components())?;
    let expanded = expand_prefabs_for_editor(&source, catalog, |id| {
        let mut source = prefabs
            .get(&id)
            .cloned()
            .ok_or_else(|| format!("prefab {id} was not captured"))?;
        source
            .resolve_unknown_components(catalog.components())
            .map_err(|error| error.to_string())?;
        Ok::<_, String>(source)
    })?;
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
    live_reply: Option<live::PendingLiveReply>,
    play_sample: Option<PendingPlaySample>,
    post_play_review: Option<PostPlayReview>,
}

/// Owns the right to collect one Editor Control sample from its originating Play session.
pub(crate) struct PlaySampleRequest(Arc<()>);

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

#[derive(Clone, Copy)]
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
            let snapshot = if scene.entities.iter().any(|row| row.prefab.is_some()) {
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
        Self::launch(project, &executable, trust, prepared)
    }

    fn launch(
        project: &Path,
        executable: &Path,
        trust: ProjectTrust,
        baseline: Option<PlayBaselineSnapshot>,
    ) -> Result<Self, PlayError> {
        match baseline {
            None => {
                let process = PlayProcess::launch(project, executable, &[], trust)?;
                Ok(Self::new(process, None))
            }
            Some(baseline) => {
                let snapshot = tempfile::Builder::new()
                    .prefix("nara-editor-play-")
                    .tempdir()?;
                let path = snapshot.path().join("play.scene.ron");
                baseline.write_scene(&path)?;
                let arguments = [OsString::from("--editor-play"), path.into_os_string()];
                let process =
                    PlayProcess::launch_controlled(project, executable, &arguments, trust)?;
                Ok(Self::new(process, Some((snapshot, baseline))))
            }
        }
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

    pub(crate) fn local_session_id(&self) -> u64 {
        self.local_id
    }

    pub(crate) fn leader_exited(&mut self) -> io::Result<bool> {
        self.process.leader_exited()
    }

    pub fn pending_control(&self) -> Option<PlayControl> {
        match self.snapshot.as_ref()?.reply {
            SnapshotReply::Control { control, .. } => match control {
                DevControlCommand::Pause => Some(PlayControl::Pause),
                DevControlCommand::Resume => Some(PlayControl::Resume),
                DevControlCommand::Step => Some(PlayControl::Step),
                DevControlCommand::Shutdown => None,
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
            || !matches!(
                (self.state, control),
                (PlayState::Running, PlayControl::Pause)
                    | (PlayState::Paused, PlayControl::Resume | PlayControl::Step)
            )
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
        let control = DevControlCommand::Shutdown;
        let sequence = self.process.send_channel_frame(control.into_frame())?;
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
            if frame.topic == TOPIC_CONTROL
                && let Some(snapshot) = &mut self.snapshot
            {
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
    pub fn stop(&mut self, mut emit: impl FnMut(OutputLine)) -> Result<ExitStatus, PlayError> {
        if let Some(snapshot) = &mut self.snapshot {
            let running = !self.process.leader_exited()?;
            if running && self.process.channel_state() == Some(PlayChannelState::Disconnected) {
                snapshot.note_disconnect();
            }
            snapshot.stop.requested_while_running |= running;

            let started = Instant::now();
            loop {
                // Use the same receiver as poll, including its final-frame drain on exit.
                if let Ok(PlayState::Exited(status)) = self.poll(&mut emit) {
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
        match (self.reply, DevControlEvent::from_frame(frame)?) {
            (SnapshotReply::Ready(_), DevControlEvent::Ready) => *state = PlayState::Running,
            (
                SnapshotReply::Control {
                    sequence, control, ..
                },
                event,
            ) if frame.sequence == sequence => match (control, event) {
                (DevControlCommand::Pause, DevControlEvent::Paused) => *state = PlayState::Paused,
                (DevControlCommand::Resume, DevControlEvent::Running) => {
                    *state = PlayState::Running
                }
                (DevControlCommand::Step, DevControlEvent::Stepped) => {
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
pub(crate) mod tests {
    use std::{
        fs,
        io::{BufRead, Write},
        thread,
    };

    use nara_dev_protocol::dev_channel::{
        DevChannelClient, DevControlCommand, DevFrameEncoding, TOPIC_TELEMETRY,
    };
    use nara_project::play::OutputStream;
    use nara_scene::authoring::SceneEntity;

    use super::*;

    mod audit;
    pub(crate) mod proxy_fixture;

    const CONTINUE_READY: &str = "continue-ready";
    const CONTINUE_PAUSE: &str = "continue-pause";
    const ALLOW_EXIT: &str = "allow-exit";
    const CRASH_ON_READ: &str = "crash-on-read";
    const BRIDGE_REPLY: &str = "bridge-reply.json";
    const BRIDGE_FLUSHED: &str = "bridge-flushed";
    const BRIDGE_SILENT: &str = "bridge-silent";
    const BRIDGE_SILENT_SEEN: &str = "bridge-silent-seen";
    const BRIDGE_DESCRIBE_ONLY: &str = "bridge-describe-only";
    const HOLD_AFTER_STOPPED: &str = "hold-after-stopped";
    const STOPPED_FLUSHED: &str = "stopped-flushed";
    const CRASH_AFTER_STOPPED: &str = "crash-after-stopped";
    const IGNORE_CHANNEL_EOF: &str = "ignore-channel-eof";

    fn observed_sample() -> LiveFieldSample {
        use nara_reflect::{ComponentTypeId, ComponentValue, Schema};
        use nara_scene::spatial::Transform2d;

        LiveFieldSample {
            stamp: LiveSampleStamp {
                session_epoch: 37,
                control_gen: 5,
                fixed_tick: 13,
                sample_phase: SamplePhase::Paused,
            },
            field: LiveFieldAddress {
                target: LiveEntityAddress {
                    instance: LiveSceneInstanceId(2),
                    entity: "e66193e0-2e80-4a44-934a-08330b93cb75".parse().unwrap(),
                },
                component: ComponentTypeId::new(Transform2d::COMPONENT_ID),
                path: "translation.x".parse().unwrap(),
            },
            value: ComponentValue::f64(12.0).unwrap(),
        }
    }

    #[test]
    fn snapshot_resolves_prefabs_from_the_captured_source_cut() {
        use nara_scene::{
            authoring::{PrefabInstance, builtin_component_schemas},
            components::AnimationSource,
            spatial::Transform2d,
        };

        let catalog =
            ComponentSchemaCatalog::from_components(builtin_component_schemas().unwrap()).unwrap();
        let asset = "01951a29-2e18-7000-9000-000000000003".parse().unwrap();
        let instance = "e66193e0-2e80-4a44-934a-08330b93cb75".parse().unwrap();
        let mut scene = SceneDocument::new("97270f99-fd97-483f-a605-a1e7acaea745".parse().unwrap());
        let mut root = SceneEntity::new(instance, "Instance");
        root.prefab = Some(PrefabInstance::new(asset));
        scene.entities.push(root);

        let mut prefab =
            SceneDocument::new("981296f8-b92f-4868-a674-ec7b643f9953".parse().unwrap());
        let mut row = SceneEntity::new(
            "a6086d96-7d01-4142-8129-2afa8585b463".parse().unwrap(),
            "Prefab",
        );
        let authored_root = row.id;
        row.set(&Transform2d::from_xy(20.0, 0.0)).unwrap();
        row.set(&AnimationSource {
            clip: "01951a29-2e18-7000-9000-000000000004".parse().unwrap(),
        })
        .unwrap();
        prefab.entities.push(row);
        let captured = BTreeMap::from([(asset, prefab)]);
        let mut live = captured.clone();
        live.get_mut(&asset).unwrap().entities[0]
            .set(&Transform2d::from_xy(90.0, 0.0))
            .unwrap();

        let snapshot = flatten_snapshot(&scene, &captured, &catalog)
            .unwrap()
            .unwrap();
        let saved = snapshot.to_ron_with(catalog.components()).unwrap();
        let roundtrip = SceneDocument::parse_with(&saved, catalog.components()).unwrap();
        assert_eq!(roundtrip.entities[0].id, instance);
        assert!(roundtrip.entities[0].prefab.is_none());
        assert_eq!(
            roundtrip.animation_targets.resolve(instance, authored_root),
            instance
        );
        let pose = roundtrip.entities[0]
            .typed::<Transform2d>()
            .unwrap()
            .unwrap();
        assert_eq!(pose.translation.x, 20.0);
        let changed = flatten_snapshot(&scene, &live, &catalog).unwrap().unwrap();
        assert_ne!(snapshot, changed);
    }

    #[test]
    fn external_play_streams_output_without_waiting_for_a_handshake() {
        let project = tempfile::tempdir().unwrap();
        let process = PlayProcess::launch(
            project.path(),
            &std::env::current_exe().unwrap(),
            &helper_arguments("play::tests::external_game_helper"),
            ProjectTrust::Trusted,
        )
        .unwrap();
        let mut play = PlayModeSession::new(process, None);

        assert_eq!(play.mode(), EditorPlayMode::External);
        assert_eq!(play.state(), PlayState::Running);
        assert!(matches!(
            play.control(PlayControl::Pause),
            Err(PlayError::SnapshotControlRequired(PlayControl::Pause))
        ));
        wait_for(&mut play, |_, output| {
            output.iter().any(|line| line.text == "NARA_EDITOR ready")
        });
        assert_eq!(play.state(), PlayState::Running);
        assert_eq!(play.pending_control(), None);
        let stopped = play.stop(|_| {}).unwrap();
        assert_eq!(play.poll(|_| {}).unwrap(), PlayState::Exited(stopped));
    }

    #[test]
    fn stopped_game_releases_its_snapshot_without_changing_the_editor_document() {
        let mut source =
            SceneDocument::new("97270f99-fd97-483f-a605-a1e7acaea745".parse().unwrap());
        source.entities.push(SceneEntity::new(
            "e66193e0-2e80-4a44-934a-08330b93cb75".parse().unwrap(),
            "Pilot",
        ));
        let (mut play, path) = launch_snapshot_helper(&source);
        assert_eq!(play.mode(), EditorPlayMode::Snapshot);
        assert_eq!(play.state(), PlayState::Starting);
        allow_authenticated_ready(&mut play, &path);
        let observed = observed_sample();
        play.record_live_sample(&observed).unwrap();
        let mut replacement = observed.clone();
        replacement.value = nara_reflect::ComponentValue::f64(99.0).unwrap();
        let mut wrong_epoch = replacement.clone();
        wrong_epoch.stamp.session_epoch += 1;
        assert!(matches!(
            play.record_live_samples(&[replacement, wrong_epoch]),
            Err(CaptureError::ProvenanceMismatch)
        ));
        assert!(matches!(
            play.control(PlayControl::Step),
            Err(PlayError::ControlUnavailable(..))
        ));
        assert_eq!(play.pending_control(), None);
        play.control(PlayControl::Pause).unwrap();
        wait_until_pause_is_requested(&mut play);
        assert_eq!(play.state(), PlayState::Running);
        assert_eq!(play.pending_control(), Some(PlayControl::Pause));
        fs::write(path.with_file_name(CONTINUE_PAUSE), []).unwrap();
        wait_for(&mut play, |play, _| play.state == PlayState::Paused);
        assert_eq!(play.pending_control(), None);
        play.control(PlayControl::Step).unwrap();
        assert_eq!(play.pending_control(), Some(PlayControl::Step));
        wait_for(&mut play, |play, _| play.completed_steps() == 1);
        assert_eq!(play.state(), PlayState::Paused);
        assert_eq!(play.pending_control(), None);
        assert_eq!(
            SceneDocument::read(&path).unwrap().entities[0].name,
            "Simulated pilot"
        );
        play.control(PlayControl::Resume).unwrap();
        wait_for(&mut play, |play, _| play.state == PlayState::Running);
        let status = play.stop(|_| {}).unwrap();
        assert!(status.success());
        assert_eq!(play.poll(|_| {}).unwrap(), PlayState::Exited(status));
        let review = play.take_post_play_review().unwrap();
        assert_eq!(review.exit_status, Some(status));
        assert!(!review.ended_unexpectedly);
        assert_eq!(review.baseline.document_id(), source.id);
        assert_eq!(review.latest_samples().collect::<Vec<_>>(), [&observed]);
        assert_eq!(play.poll(|_| {}).unwrap(), PlayState::Exited(status));
        assert!(play.post_play_review().is_none());
        assert_eq!(play.mode(), EditorPlayMode::Snapshot);
        assert!(!path.exists());
        assert_eq!(source.entities[0].name, "Pilot");
    }

    #[test]
    fn unexpected_nonzero_exit_retains_field_reply_even_before_collection() {
        let source = SceneDocument::new("97270f99-fd97-483f-a605-a1e7acaea745".parse().unwrap());
        let (mut play, path) = launch_snapshot_helper(&source);
        allow_authenticated_ready(&mut play, &path);
        let observed = observed_sample();
        let mut earlier = observed.clone();
        earlier.value = nara_reflect::ComponentValue::f64(11.0).unwrap();
        play.record_live_sample(&earlier).unwrap();
        fs::write(path.with_file_name(CRASH_ON_READ), []).unwrap();
        let ticket = play
            .read_live_field(
                observed.stamp.session_epoch,
                observed.field.clone(),
                Duration::from_secs(5),
            )
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        let status = loop {
            match play.poll(|_| {}) {
                Ok(PlayState::Exited(status)) => break status,
                Ok(_) | Err(PlayError::ChannelDisconnected) => {}
                result => panic!("unexpected poll result: {result:?}"),
            }
            assert!(Instant::now() < deadline);
            thread::sleep(Duration::from_millis(5));
        };
        assert_eq!(status.code(), Some(23));
        let review = play.post_play_review().unwrap();
        assert!(review.ended_unexpectedly);
        assert_eq!(review.exit_status, Some(status));
        assert_eq!(review.latest_samples().collect::<Vec<_>>(), [&observed]);
        assert_eq!(
            play.take_live_reply(ticket).unwrap().unwrap(),
            LiveReply::Field(observed)
        );
    }

    #[test]
    fn an_unanswered_control_clears_pending_and_ignores_its_late_acknowledgment() {
        for channel_only in [false, true] {
            exercise_late_acknowledgment(channel_only);
        }
    }

    fn exercise_late_acknowledgment(channel_only: bool) {
        let source = SceneDocument::new("97270f99-fd97-483f-a605-a1e7acaea745".parse().unwrap());
        let (mut play, path) = launch_snapshot_helper(&source);
        allow_authenticated_ready(&mut play, &path);
        play.control(PlayControl::Pause).unwrap();
        wait_until_pause_is_requested(&mut play);
        let SnapshotReply::Control { deadline, .. } = &mut play.snapshot.as_mut().unwrap().reply
        else {
            panic!("Pause must still be pending");
        };
        *deadline = Instant::now();

        let result = if channel_only {
            play.poll_channel_frames(|_| {})
        } else {
            play.poll(|_| {}).map(|_| ())
        };
        assert!(matches!(result, Err(PlayError::NoAcknowledgment)));
        assert_eq!(play.pending_control(), None);
        assert!(matches!(
            play.control(PlayControl::Pause),
            Err(PlayError::ControlUnavailable(..))
        ));
        fs::write(path.with_file_name(CONTINUE_PAUSE), []).unwrap();
        wait_for_channels(&mut play, |_, _, frames| {
            frames.iter().any(|frame| {
                DevControlEvent::from_frame(frame)
                    .is_ok_and(|event| event == DevControlEvent::Paused)
            })
        });
        assert_eq!(play.state(), PlayState::Running);
        play.stop(|_| {}).unwrap();
    }

    #[test]
    fn session_provides_custom_frames_alongside_authenticated_play() {
        let source = SceneDocument::new("97270f99-fd97-483f-a605-a1e7acaea745".parse().unwrap());
        let (mut play, path) = launch_snapshot_helper(&source);
        allow_authenticated_ready(&mut play, &path);
        let sequence = play
            .send_channel_frame(DevChannelFrame::request(
                "test.echo",
                DevFrameEncoding::Json,
                b"[7]".to_vec(),
            ))
            .unwrap();
        let expected = DevChannelFrame::ack(
            sequence,
            "test.echo",
            DevFrameEncoding::Json,
            b"[7]".to_vec(),
        );
        wait_for_channels(&mut play, |_, _, frames| {
            frames.contains(&expected) && frames.iter().any(|frame| frame.topic == TOPIC_TELEMETRY)
        });
        assert_eq!(play.state(), PlayState::Running);
        assert!(play.stop(|_| {}).unwrap().success());
    }

    #[test]
    fn typed_shutdown_delivers_final_frames_before_exit() {
        let source = SceneDocument::new("97270f99-fd97-483f-a605-a1e7acaea745".parse().unwrap());
        let (mut play, path) = launch_snapshot_helper(&source);
        allow_authenticated_ready(&mut play, &path);
        assert!(matches!(
            play.send_channel_frame(DevControlCommand::Pause.into_frame()),
            Err(PlayError::Io(error)) if error.kind() == io::ErrorKind::InvalidInput
        ));
        play.shutdown().unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut frames = Vec::new();
        loop {
            if let PlayState::Exited(status) = play
                .poll_with_channel_frames(|_| {}, |frame| frames.push(frame))
                .unwrap()
            {
                assert!(status.success());
                break;
            }
            assert!(Instant::now() < deadline);
            thread::sleep(Duration::from_millis(5));
        }
        assert!(frames.iter().any(|frame| {
            DevControlEvent::from_frame(frame).is_ok_and(|event| event == DevControlEvent::Stopped)
        }));
        assert!(frames.iter().any(|frame| frame.topic == TOPIC_TELEMETRY));
        assert!(!play.post_play_review().unwrap().ended_unexpectedly);
    }

    #[test]
    fn authenticated_eof_is_reported_while_the_game_is_still_alive() {
        let source = SceneDocument::new("97270f99-fd97-483f-a605-a1e7acaea745".parse().unwrap());
        let (mut play, path) = launch_snapshot_helper(&source);
        assert_eq!(
            play.process.channel_state(),
            Some(PlayChannelState::Pending)
        );
        allow_authenticated_ready(&mut play, &path);
        assert_eq!(
            play.process.channel_state(),
            Some(PlayChannelState::Connected)
        );
        play.send_channel_frame(DevChannelFrame::event(
            "test.disconnect",
            DevFrameEncoding::Binary,
            vec![],
        ))
        .unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            match play.poll_channel_frames(|_| {}) {
                Err(PlayError::ChannelDisconnected) => break,
                Ok(()) => {}
                error => panic!("unexpected result: {error:?}"),
            }
            assert!(Instant::now() < deadline);
            thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(
            play.process.channel_state(),
            Some(PlayChannelState::Disconnected)
        );
        assert!(!play.process.leader_exited().unwrap());
        fs::write(path.with_file_name(ALLOW_EXIT), []).unwrap();
        assert!(play.process.wait(|_| {}).unwrap().success());
    }

    fn launch_snapshot_helper(source: &SceneDocument) -> (PlayModeSession, std::path::PathBuf) {
        let snapshot = tempfile::tempdir().unwrap();
        let path = snapshot.path().join("play.scene.ron");
        source.write(&path).unwrap();
        let process = PlayProcess::launch_controlled(
            snapshot.path(),
            &std::env::current_exe().unwrap(),
            &helper_arguments("play::tests::snapshot_game_helper"),
            ProjectTrust::Trusted,
        )
        .unwrap();
        let observed = observed_sample();
        let baseline = PlayBaselineSnapshot::for_instance(
            source.clone(),
            observed.stamp.session_epoch,
            observed.field.target.instance,
        );
        (
            PlayModeSession::new(process, Some((snapshot, baseline))),
            path,
        )
    }

    fn helper_arguments(test: &str) -> [OsString; 5] {
        ["--exact", test, "--ignored", "--nocapture", "--quiet"].map(OsString::from)
    }

    fn wait_until_pause_is_requested(play: &mut PlayModeSession) {
        wait_for_channels(play, |_, output, frames| {
            stdout_contains(output, "NARA_EDITOR paused")
                && frames.iter().any(|frame| {
                    DevControlEvent::from_frame(frame)
                        .is_ok_and(|event| event == DevControlEvent::Paused)
                })
        });
    }

    fn allow_authenticated_ready(play: &mut PlayModeSession, path: &Path) {
        wait_for(play, |_, output| {
            stdout_contains(output, "NARA_EDITOR ready")
        });
        assert_eq!(play.state(), PlayState::Starting);
        fs::write(path.with_file_name(CONTINUE_READY), []).unwrap();
        wait_for(play, |play, _| play.state == PlayState::Running);
    }

    fn stdout_contains(output: &[OutputLine], expected: &str) -> bool {
        output
            .iter()
            .any(|line| line.stream == OutputStream::Stdout && line.text == expected)
    }

    fn wait_for(
        play: &mut PlayModeSession,
        ready: impl Fn(&PlayModeSession, &[OutputLine]) -> bool,
    ) {
        wait_for_channels(play, |play, output, _| ready(play, output));
    }

    fn wait_for_channels(
        play: &mut PlayModeSession,
        ready: impl Fn(&PlayModeSession, &[OutputLine], &[DevChannelFrame]) -> bool,
    ) {
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut output = Vec::new();
        let mut frames = Vec::new();
        loop {
            let state = play
                .poll_with_channel_frames(|line| output.push(line), |frame| frames.push(frame))
                .unwrap();
            assert!(
                !matches!(state, PlayState::Exited(_)),
                "helper exited: {output:?}"
            );
            if ready(play, &output, &frames) {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for game acknowledgment"
            );
            thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    #[ignore = "launched as a contained subprocess by the editor Play test"]
    fn external_game_helper() {
        assert!(io::stdin().lock().lines().next().is_none());
        println!("NARA_EDITOR ready");
        thread::sleep(Duration::from_secs(30));
    }

    #[test]
    #[ignore = "launched as a contained subprocess by the editor Play test"]
    fn snapshot_game_helper() {
        use nara_dev_protocol::dev_channel::DevTelemetrySample;

        let channel = DevChannelClient::connect_from_env().unwrap().unwrap();
        let sender = channel.sender();
        let path = Path::new("play.scene.ron");
        let mut simulated = SceneDocument::read(path).unwrap();
        let mut stdout = io::stdout().lock();
        writeln!(stdout, "NARA_EDITOR ready").unwrap();
        stdout.flush().unwrap();
        await_permission(CONTINUE_READY);
        sender
            .send_frame(DevControlEvent::Ready.into_frame(0))
            .unwrap();
        loop {
            let frame = match channel.try_recv() {
                Ok(Some(frame)) => frame,
                Ok(None) => {
                    thread::sleep(Duration::from_millis(5));
                    continue;
                }
                Err(error) if error.kind() == io::ErrorKind::BrokenPipe => {
                    if Path::new(IGNORE_CHANNEL_EOF).is_file() {
                        thread::sleep(Duration::from_secs(10));
                    }
                    break;
                }
                Err(error) => panic!("channel read failed: {error}"),
            };
            if frame.topic == "test.echo" {
                sender
                    .send_frame(DevChannelFrame::ack(
                        frame.sequence,
                        frame.topic,
                        frame.encoding,
                        frame.payload,
                    ))
                    .unwrap();
                sender
                    .send_frame(
                        DevTelemetrySample {
                            frame_index: 10,
                            fixed_tick: 5,
                            paused: false,
                            frame_dt_ms: 16.0,
                        }
                        .into_frame(),
                    )
                    .unwrap();
                continue;
            }
            if frame.topic == "test.disconnect" {
                drop(channel);
                await_permission(ALLOW_EXIT);
                return;
            }
            if frame.topic == nara_dev_protocol::dev_channel::TOPIC_BRIDGE {
                if Path::new(BRIDGE_DESCRIBE_ONLY).is_file() {
                    assert_eq!(frame.encoding, DevFrameEncoding::Json);
                    assert_eq!(frame.payload.as_slice(), br#""describe_capabilities""#);
                }
                if Path::new(BRIDGE_SILENT).is_file() {
                    fs::write(BRIDGE_SILENT_SEEN, []).unwrap();
                    fs::write(BRIDGE_FLUSHED, []).unwrap();
                    continue;
                }
                #[derive(serde::Serialize)]
                #[serde(rename_all = "snake_case")]
                enum Reply {
                    Field {
                        stamp: LiveSampleStamp,
                        value: nara_reflect::ComponentValue,
                    },
                }
                let observed = observed_sample();
                let payload = if Path::new(BRIDGE_REPLY).is_file() {
                    fs::read(BRIDGE_REPLY).unwrap()
                } else {
                    nara_reflect::runtime_wire::encode_json(&Reply::Field {
                        stamp: observed.stamp,
                        value: observed.value,
                    })
                    .unwrap()
                };
                sender
                    .send_frame(DevChannelFrame::ack(
                        frame.sequence,
                        frame.topic,
                        DevFrameEncoding::Json,
                        payload,
                    ))
                    .unwrap();
                channel.flush(Duration::from_secs(1)).unwrap();
                fs::write(BRIDGE_FLUSHED, []).unwrap();
                if Path::new(CRASH_ON_READ).is_file() {
                    std::process::exit(23);
                }
                continue;
            }
            let event = match DevControlCommand::from_frame(&frame).unwrap() {
                DevControlCommand::Pause => {
                    writeln!(stdout, "NARA_EDITOR paused").unwrap();
                    stdout.flush().unwrap();
                    sender
                        .send_frame(DevControlEvent::Paused.into_frame(frame.sequence + 1))
                        .unwrap();
                    await_permission(CONTINUE_PAUSE);
                    DevControlEvent::Paused
                }
                DevControlCommand::Resume => DevControlEvent::Running,
                DevControlCommand::Step => {
                    simulated.entities[0].name = "Simulated pilot".to_owned();
                    simulated.write(path).unwrap();
                    DevControlEvent::Stepped
                }
                DevControlCommand::Shutdown => {
                    sender
                        .send_frame(DevControlEvent::Stopped.into_frame(frame.sequence))
                        .unwrap();
                    sender
                        .send_frame(
                            DevTelemetrySample {
                                frame_index: 11,
                                fixed_tick: 5,
                                paused: false,
                                frame_dt_ms: 16.0,
                            }
                            .into_frame(),
                        )
                        .unwrap();
                    channel.flush(Duration::from_secs(1)).unwrap();
                    if Path::new(HOLD_AFTER_STOPPED).is_file() {
                        fs::write(STOPPED_FLUSHED, []).unwrap();
                        await_permission(ALLOW_EXIT);
                    }
                    if Path::new(CRASH_AFTER_STOPPED).is_file() {
                        std::process::exit(23);
                    }
                    return;
                }
            };
            sender.send_frame(event.into_frame(frame.sequence)).unwrap();
        }
    }

    fn await_permission(marker: &str) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !Path::new(marker).is_file() {
            assert!(
                Instant::now() < deadline,
                "the test did not create {marker}"
            );
            thread::sleep(Duration::from_millis(10));
        }
    }
}
