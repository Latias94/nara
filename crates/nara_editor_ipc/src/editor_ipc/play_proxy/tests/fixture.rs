use std::{ffi::OsString, fs, io, thread, time::Instant};

use nara_dev_protocol::dev_channel::{
    DevChannelClient, DevChannelFrame, DevControlCommand, DevControlEvent, DevFrameEncoding,
    TOPIC_BRIDGE,
};
use nara_editor_play::play::{
    LiveEntityAddress, LiveFieldAddress, LiveFieldSample, PlayBaselineSnapshot, PlayModeSession,
    PlayState,
};
use nara_project::workflow::ProjectTrust;
use nara_reflect::{ComponentTypeId, ComponentValue, Schema};
use nara_scene::{authoring::SceneDocument, spatial::Transform};
use tempfile::TempDir;

use super::{LiveSceneInstanceId, STAMP, TEST_TIMEOUT};

pub(super) const DOCUMENT_ID: &str = "97270f99-fd97-483f-a605-a1e7acaea745";
const REPLY: &str = "bridge-reply.json";
const SILENT: &str = "bridge-silent";
const SILENT_SEEN: &str = "bridge-silent-seen";
const EXIT_AFTER_REPLY: &str = "exit-after-reply";

pub(super) struct PlayFixture {
    pub(super) play: PlayModeSession,
    project: TempDir,
}

impl PlayFixture {
    pub(super) fn ready() -> Self {
        let project = tempfile::tempdir().unwrap();
        let scene = SceneDocument::new(DOCUMENT_ID.parse().unwrap());
        let baseline =
            PlayBaselineSnapshot::for_instance(scene, STAMP.session_epoch, LiveSceneInstanceId(2));
        let (_, module) = module_path!().split_once("::").unwrap();
        let test_name = format!("{module}::bridge_process");
        let mut play = PlayModeSession::launch_snapshot(
            project.path(),
            &std::env::current_exe().unwrap(),
            ProjectTrust::Trusted,
            baseline,
            |_| {
                ["--exact", &test_name, "--ignored", "--nocapture"]
                    .into_iter()
                    .map(OsString::from)
                    .collect()
            },
        )
        .unwrap();
        let deadline = Instant::now() + TEST_TIMEOUT;
        loop {
            match play.poll(|_| {}).unwrap() {
                PlayState::Running => break,
                PlayState::Starting => {}
                state => panic!("bridge helper stopped before readiness: {state:?}"),
            }
            assert!(
                Instant::now() < deadline,
                "bridge helper never reported ready"
            );
            thread::park_timeout(std::time::Duration::from_millis(1));
        }
        Self { play, project }
    }

    pub(super) fn reply_to_describe(&self, payload: &[u8]) {
        fs::write(self.project.path().join(REPLY), payload).unwrap();
    }

    pub(super) fn exit_after_reply(&self) {
        fs::write(self.project.path().join(EXIT_AFTER_REPLY), []).unwrap();
    }

    pub(super) fn silence_bridge(&self) {
        fs::write(self.project.path().join(SILENT), []).unwrap();
    }

    pub(super) fn received_silent_request(&self) -> bool {
        self.project.path().join(SILENT_SEEN).is_file()
    }

    pub(super) fn field() -> LiveFieldSample {
        LiveFieldSample {
            field_version: None,
            translation: None,
            stamp: STAMP,
            field: LiveFieldAddress {
                target: LiveEntityAddress {
                    instance: LiveSceneInstanceId(2),
                    entity: "e66193e0-2e80-4a44-934a-08330b93cb75".parse().unwrap(),
                },
                component: ComponentTypeId::new(Transform::COMPONENT_ID),
                path: "translation.x".parse().unwrap(),
            },
            value: ComponentValue::f64(12.0).unwrap(),
        }
    }
}

#[test]
#[ignore = "launched by the IPC Play proxy tests"]
fn bridge_process() {
    let Some(channel) = DevChannelClient::connect_from_env().unwrap() else {
        return;
    };
    let root = std::env::current_dir().unwrap();
    let sender = channel.sender();
    sender
        .send_frame(DevControlEvent::Ready.into_frame(0))
        .unwrap();
    loop {
        let frame = match channel.try_recv() {
            Ok(Some(frame)) => frame,
            Ok(None) => {
                thread::park_timeout(std::time::Duration::from_millis(1));
                continue;
            }
            Err(error) if error.kind() == io::ErrorKind::BrokenPipe => return,
            Err(error) => panic!("bridge helper receive: {error}"),
        };
        if frame.topic == TOPIC_BRIDGE {
            if root.join(SILENT).is_file() {
                fs::write(root.join(SILENT_SEEN), []).unwrap();
                continue;
            }
            assert_eq!(frame.encoding, DevFrameEncoding::Json);
            assert_eq!(frame.payload.as_slice(), br#""describe_capabilities""#);
            let payload = fs::read(root.join(REPLY)).unwrap();
            sender
                .send_frame(DevChannelFrame::ack(
                    frame.sequence,
                    frame.topic,
                    frame.encoding,
                    payload,
                ))
                .unwrap();
            channel.flush(TEST_TIMEOUT).unwrap();
            if root.join(EXIT_AFTER_REPLY).is_file() {
                std::process::exit(23);
            }
        } else {
            assert_eq!(
                DevControlCommand::from_frame(&frame).unwrap(),
                DevControlCommand::Shutdown
            );
            sender
                .send_frame(DevControlEvent::Stopped.into_frame(frame.sequence))
                .unwrap();
            channel.flush(TEST_TIMEOUT).unwrap();
            return;
        }
    }
}
