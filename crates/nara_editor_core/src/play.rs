//! Supervised external Play, with an isolated authoring snapshot for opt-in games.

use std::{
    collections::BTreeMap,
    ffi::OsString,
    io,
    path::Path,
    process::ExitStatus,
    sync::atomic::{AtomicU64, Ordering},
    time::{Duration, Instant},
};

use nara_core::{
    AssetId,
    dev_channel::{DevChannelFrame, DevControlCommand, DevControlEvent, TOPIC_CONTROL},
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
const SHUTDOWN_GRACE: Duration = Duration::from_millis(750);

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
    snapshot: Option<Snapshot>,
    state: PlayState,
    completed_steps: u64,
    live_reply: Option<live::PendingLiveReply>,
}

struct Snapshot {
    _directory: TempDir,
    reply: SnapshotReply,
    baseline: PlayBaselineSnapshot,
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
    Stopping(Instant),
    Closed,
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
        });
        let state = if snapshot.is_some() {
            PlayState::Starting
        } else {
            PlayState::Running
        };
        Self {
            local_id: {
                static NEXT_PLAY_ID: AtomicU64 = AtomicU64::new(1);
                NEXT_PLAY_ID.fetch_add(1, Ordering::Relaxed)
            },
            process,
            snapshot,
            state,
            completed_steps: 0,
            live_reply: None,
        }
    }

    pub fn mode(&self) -> EditorPlayMode {
        if self.snapshot.is_some() {
            EditorPlayMode::Snapshot
        } else {
            EditorPlayMode::External
        }
    }

    pub fn state(&self) -> PlayState {
        self.state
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
            return Err(PlayError::SnapshotControlRequired(control));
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
        let mut result = Ok(());
        let receive = |frame: DevChannelFrame| {
            if let Some(pending) = &mut self.live_reply {
                pending.receive(&frame);
            }
            if result.is_ok()
                && frame.topic == TOPIC_CONTROL
                && let Some(snapshot) = &mut self.snapshot
            {
                result = snapshot.check_deadline().and_then(|()| {
                    snapshot.apply_control_frame(&frame, &mut self.state, &mut self.completed_steps)
                });
            }
            emit_frame(frame);
        };
        let status = match emit_output {
            Some(emit_output) => self.process.poll_with_channel_frames(emit_output, receive),
            None => self.process.poll_channel_frames(receive).map(|()| None),
        };
        match status {
            Ok(Some(status)) => {
                self.state = PlayState::Exited(status);
                self.close_controls(UnknownOutcomeReason::SessionExited);
                return Ok(self.state);
            }
            Ok(None) => {}
            Err(error) => {
                let reason = if self.process.leader_exited().unwrap_or(false) {
                    UnknownOutcomeReason::SessionExited
                } else {
                    UnknownOutcomeReason::Disconnected
                };
                self.close_controls(reason);
                return Err(error.into());
            }
        }
        if self.process.channel_state() == Some(PlayChannelState::Disconnected) {
            let leader_exited = self.process.leader_exited()?;
            if let Some(pending) = &mut self.live_reply {
                pending.close(if leader_exited {
                    UnknownOutcomeReason::SessionExited
                } else {
                    UnknownOutcomeReason::Disconnected
                });
            }
            if let Some(snapshot) = &mut self.snapshot
                && !matches!(snapshot.reply, SnapshotReply::Closed)
                && !matches!(snapshot.reply, SnapshotReply::Stopping(deadline) if Instant::now() < deadline)
                && !leader_exited
            {
                snapshot.reply = SnapshotReply::Closed;
                return Err(PlayError::ChannelDisconnected);
            }
        }
        if let Some(snapshot) = &mut self.snapshot {
            result = result.and_then(|()| snapshot.check_deadline());
        }
        result?;
        Ok(self.state)
    }

    /// Terminates and reaps the complete game process tree.
    pub fn stop(&mut self, emit: impl FnMut(OutputLine)) -> Result<ExitStatus, PlayError> {
        self.close_controls(UnknownOutcomeReason::SessionExited);
        let status = self.process.stop(emit)?;
        self.state = PlayState::Exited(status);
        Ok(status)
    }

    fn close_controls(&mut self, reason: UnknownOutcomeReason) {
        if let Some(snapshot) = &mut self.snapshot {
            snapshot.reply = SnapshotReply::Closed;
        }
        if let Some(pending) = &mut self.live_reply {
            pending.close(reason);
        }
    }
}

impl Snapshot {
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
            SnapshotReply::Closed | SnapshotReply::Idle | SnapshotReply::Stopping(_)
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
                (DevControlCommand::Shutdown, DevControlEvent::Stopped) => {
                    self.reply = SnapshotReply::Stopping(Instant::now() + SHUTDOWN_GRACE);
                    return Ok(());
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
mod tests {
    use std::{
        fs,
        io::{BufRead, Write},
        thread,
    };

    use nara_core::dev_channel::{
        DevChannelClient, DevControlCommand, DevFrameEncoding, TOPIC_TELEMETRY,
    };
    use nara_project::play::OutputStream;
    use nara_scene::authoring::SceneEntity;

    use super::*;

    const CONTINUE_READY: &str = "continue-ready";
    const CONTINUE_PAUSE: &str = "continue-pause";
    const ALLOW_EXIT: &str = "allow-exit";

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
        assert!(play.stop(|_| {}).unwrap().success());
        assert!(matches!(play.poll(|_| {}).unwrap(), PlayState::Exited(_)));
        drop(play);
        assert!(!path.exists());
        assert_eq!(source.entities[0].name, "Pilot");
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
        let baseline = PlayBaselineSnapshot::from_scene(source.clone());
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
        use nara_core::dev_channel::DevTelemetrySample;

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
                Err(error) if error.kind() == io::ErrorKind::BrokenPipe => break,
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
