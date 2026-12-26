use super::*;
use nara_asset::cooked::{NpakCompression, NpakEntryKind, NpakError, NpakInput, write_npak};
use nara_dev_protocol::visual_verification::{Aov, CaptureViewOutput};

#[test]
fn invalid_output_retains_path_and_domain_failure() {
    let options = ShotOptions {
        scene: None,
        out: "bad.jpg".into(),
        archive: ArchiveSelection::Existing,
        helper: None,
        settings: CaptureSettings::default(),
        timeout: Duration::from_secs(1),
    };
    let report = capture_project(Path::new("."), &options, || false, |_| {}, |_| {});
    assert!(!report.ok);
    assert_eq!(report.diagnostics[0].code, "nara.shot.output_failed");
    assert_eq!(report.diagnostics[0].path.as_deref(), Some("bad.jpg"));
    assert_eq!(
        FailureKind::from_diagnostics(&report.diagnostics),
        Some(FailureKind::Domain)
    );
}

fn archive(payload: &[u8]) -> File {
    let mut file = tempfile::tempfile().unwrap();
    let id = "0193f300-657f-7000-8000-000000000101".parse().unwrap();
    write_npak(
        &mut file,
        &[NpakInput::new(
            id,
            NpakEntryKind::Raw,
            payload,
            NpakCompression::None,
        )],
    )
    .unwrap();
    file
}

#[test]
fn rejects_invalid_toc_before_copying_archive() {
    use std::io::{SeekFrom, Write as _};

    let mut source = archive(b"valid payload");
    let budget = source.metadata().unwrap().len();
    // The last byte of the TOC row precedes the four-byte empty path index.
    source.seek(SeekFrom::End(-5)).unwrap();
    source.write_all(&[0xff]).unwrap();
    assert!(matches!(
        validate_snapshot_source(&source, budget),
        Err(NpakError::InvalidEntry { .. })
    ));
}

#[test]
fn rejects_archive_over_snapshot_budget() {
    let source = archive(b"payload");
    let len = source.metadata().unwrap().len();
    assert_eq!(validate_snapshot_source(&source, len).unwrap(), len);
    assert!(
        validate_snapshot_source(&source, len - 1)
            .unwrap_err()
            .to_string()
            .contains("byte limit")
    );
}

#[test]
fn snapshot_copy_can_stop_after_one_chunk() {
    let mut source = archive(&vec![0; SNAPSHOT_CHUNK_BYTES * 2]);
    let len = validate_snapshot_source(&source, MAX_SNAPSHOT_BYTES).unwrap();
    let mut destination = Vec::new();
    let mut calls = 0;
    let error = copy_snapshot(&mut source, &mut destination, len, &mut || {
        calls += 1;
        calls > 1
    })
    .unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::Interrupted);
    assert_eq!(destination.len(), SNAPSHOT_CHUNK_BYTES);
}

#[test]
fn snapshot_copy_fingerprints_the_exact_bytes_staged_for_capture() {
    let mut source = archive(&vec![42; SNAPSHOT_CHUNK_BYTES * 2]);
    let len = validate_snapshot_source(&source, MAX_SNAPSHOT_BYTES).unwrap();
    let mut destination = Vec::new();
    let digest = copy_snapshot(&mut source, &mut destination, len, &mut || false).unwrap();
    assert_eq!(destination.len() as u64, len);
    assert_eq!(digest, blake3::hash(&destination));
}

#[test]
fn pack_protection_checks_secondary_views_and_aovs() {
    let fixture = tempfile::tempdir().unwrap();
    let root = fixture.path().canonicalize().unwrap();
    let layout = nara_core::ProjectWorkspaceLayout::new(&root);
    let packs = layout.cook_packs_dir();
    let neighbor = layout.cook_dir().join("packs-preview");
    std::fs::create_dir_all(&packs).unwrap();
    std::fs::create_dir(&neighbor).unwrap();
    let mut outputs = CaptureOutputPlan {
        views: vec![
            CaptureViewOutput {
                out: root.join("main.png"),
                aovs: Default::default(),
            },
            CaptureViewOutput {
                out: neighbor.join("detail.png"),
                aovs: Default::default(),
            },
        ],
    };
    assert!(protect_project_packs(&root, &outputs).is_ok());
    outputs.views[1]
        .aovs
        .insert(Aov::Depth, packs.join("detail.depth.png"));
    assert!(protect_project_packs(&root, &outputs).is_err());
    outputs.views[1].aovs.clear();
    outputs.views[1].out = packs.join("detail.png");
    assert!(protect_project_packs(&root, &outputs).is_err());
}

#[test]
fn capture_keeps_a_one_shot_cancellation() {
    let fixture = tempfile::tempdir().unwrap();
    std::fs::write(fixture.path().join("nara.toml"), "[project]\nname = 'Fixture'\nversion = '0.1.0'\n[delivery]\nscenes = ['0193f300-657f-7000-8000-000000000101']\n").unwrap();
    let options = ShotOptions {
        scene: None,
        out: fixture.path().join("shot.png"),
        archive: ArchiveSelection::Explicit(fixture.path().join("game.npak")),
        helper: None,
        settings: CaptureSettings::default(),
        timeout: Duration::from_secs(1),
    };
    let mut requested = Some(true);
    let report = capture_project(
        fixture.path(),
        &options,
        || requested.take().unwrap_or(false),
        |_| panic!("project built after cancellation"),
        |_| {},
    );
    assert!(report.interrupted);
    assert_eq!(report.diagnostics[0].code, "nara.shot.interrupted");
}

#[test]
fn handshake_and_capture_share_one_deadline() {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(1);
    let handshake = super::remaining(deadline)
        .unwrap()
        .min(super::HANDSHAKE_TIMEOUT);
    assert!(handshake <= std::time::Duration::from_secs(1));
    assert!(super::remaining(deadline).unwrap() <= handshake);
    let expired = std::time::Instant::now();
    assert_eq!(
        super::remaining(expired).unwrap_err().code,
        "nara.shot.helper_timeout"
    );
}
