use std::path::PathBuf;

use super::*;

pub(crate) const DOCUMENT_ID: &str = "97270f99-fd97-483f-a605-a1e7acaea745";

pub(crate) struct PlayFixture {
    pub(crate) play: PlayModeSession,
    path: PathBuf,
}

impl PlayFixture {
    pub(crate) fn ready() -> Self {
        let scene = SceneDocument::new(DOCUMENT_ID.parse().unwrap());
        let (mut play, path) = launch_snapshot_helper(&scene);
        allow_authenticated_ready(&mut play, &path);
        Self { play, path }
    }

    pub(crate) fn reply_to_describe(&self, payload: &[u8]) {
        fs::write(self.path.with_file_name(BRIDGE_REPLY), payload).unwrap();
        fs::write(self.path.with_file_name(BRIDGE_DESCRIBE_ONLY), []).unwrap();
    }

    pub(crate) fn exit_after_reply(&self) {
        fs::write(self.path.with_file_name(CRASH_ON_READ), []).unwrap();
    }

    pub(crate) fn silence_bridge(&self) {
        fs::write(self.path.with_file_name(BRIDGE_SILENT), []).unwrap();
    }

    pub(crate) fn received_silent_request(&self) -> bool {
        self.path.with_file_name(BRIDGE_SILENT_SEEN).is_file()
    }

    pub(crate) fn field() -> LiveFieldSample {
        observed_sample()
    }
}
