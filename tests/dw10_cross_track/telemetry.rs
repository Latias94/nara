use super::{fixture::*, overlay_pause::DESCRIPTOR, rollback_achievement};
use nara_app::{RuntimeInstance, RuntimeTelemetry, SessionPauseMode};
use nara_dev_runtime::{
    DevLaunchMode, DevRuntimeHost,
    dev_channel::{DevChannelClient, DevChannelHost, DevFrameKind},
    session_rpc::*,
};
use nara_editor_core::{ProfilerFrameSample, ProfilerSource, profiler::ProfilerState};
use nara_project::workflow::verify::BudgetReport;
use nara_telemetry::*;
use nara_test_support::{
    nara_dev_runtime, nara_editor_core, nara_project, nara_telemetry, serde_json,
};
use serde_json::json;
use std::time::{Duration, Instant};

fn private_data_absent(bytes: &[u8]) {
    for marker in [
        PROFILE,
        "player-0",
        DESCRIPTOR,
        "secret-save-marker",
        "NSAV",
    ] {
        assert!(
            !bytes
                .windows(marker.len())
                .any(|part| part == marker.as_bytes()),
            "private data in profiler"
        );
    }
}

fn observe(runtime: &mut RuntimeInstance, query: PerfQuery, cap: usize) -> PerfObservation {
    let mut peer = DevChannelHost::bind().unwrap();
    let mut bootstrap = vec![];
    peer.write_bootstrap(&mut bootstrap).unwrap();
    let client = DevChannelClient::connect(peer.address(), bootstrap.as_slice()).unwrap();
    let mut host = DevRuntimeHost::new(DevLaunchMode::Headless, Some(client));
    let request = wire::encode_request(&SessionRpcRequest::Observe(ObserveRequest {
        view: ObserveView::Perf,
        filter: ObserveFilter {
            perf: Some(Box::new(query)),
            ..Default::default()
        },
        fence: None,
        max_bytes: (cap > 4096).then_some(cap as u32),
    }))
    .unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut sequence = None;
    loop {
        host.poll_commands(runtime).unwrap();
        if sequence.is_none() {
            match peer.send_frame(request.clone()) {
                Ok(n) => sequence = Some(n),
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => (),
                Err(e) => panic!("{e}"),
            }
        }
        while let Some(frame) = peer.try_recv().unwrap() {
            private_data_absent(&frame.payload);
            if frame.kind != DevFrameKind::Ack || Some(frame.sequence) != sequence {
                continue;
            }
            let response = wire::decode_response(&frame).unwrap();
            let SessionRpcResponse::Observe(mut reply) = response else {
                panic!("{response:?}")
            };
            assert_eq!(reply.view, ObserveView::Perf);
            project_perf(&mut reply.data);
            // Include JSON-RPC escaping and the newline in the tool's byte budget.
            let text = serde_json::to_string(&reply).unwrap();
            let bytes = serde_json::to_vec(&json!({
                "jsonrpc": "2.0", "id": 742,
                "result": {"content": [{"type": "text", "text": text}], "isError": false}
            }))
            .unwrap();
            assert!(bytes.len() < cap, "{} bytes before delimiter", bytes.len());
            private_data_absent(&bytes);
            return serde_json::from_value(reply.data["profiler"].take()).unwrap();
        }
        assert!(Instant::now() < deadline, "perf RPC timed out");
        std::thread::yield_now();
    }
}

const VICTORY_TICKET: SubmissionTicket = SubmissionTicket {
    epoch: 7,
    serial: 1,
};
const OWNER: u64 = 42;

pub fn submit_victory(game: &mut Game, key: FrameKey) {
    assert!(
        game.world(|w| w.resource_mut::<RuntimeTelemetry>().register_gpu(
            OWNER,
            key,
            VICTORY_TICKET
        ))
    );
}

pub fn correlate(game: &mut Game) {
    let replay = *game.telemetry().steps.last().unwrap();
    let first = game
        .telemetry()
        .history
        .iter()
        .find(|f| f.fixed_tick == 742 && f.replay_steps == 0)
        .unwrap()
        .key;
    assert_eq!((replay.sim_tick, replay.attempt), (742, 1));
    assert_ne!(first, replay.frame_key);
    assert!(
        game.telemetry()
            .submissions
            .contains(&(first, VICTORY_TICKET, Measurement::Pending))
    );
    game.runtime.drive(STEP).unwrap();
    let duration = Measurement::Measured(1_700_000);
    game.world(|w| {
        let mut t = w.resource_mut::<RuntimeTelemetry>();
        let epoch = VICTORY_TICKET.epoch;
        t.resolve_gpu(OWNER, epoch + 1, |_, _| panic!("wrong device"));
        t.resolve_gpu(OWNER, epoch, |key, ticket| {
            assert_eq!((key, ticket), (first, VICTORY_TICKET));
            duration
        });
        t.resolve_gpu(OWNER, epoch, |_, _| panic!("duplicate credit"));
        assert!(t.submissions.contains(&(first, VICTORY_TICKET, duration)));
        let timing = |key| t.history.iter().find(|f| f.key == key).unwrap().gpu_ns;
        assert_eq!(timing(first), duration);
        assert_ne!(timing(replay.frame_key), duration);
    });
}

pub fn parity(game: &mut Game) {
    let capture = game.telemetry().capture();
    private_data_absent(&serde_json::to_vec(&capture).unwrap());
    // Exercise the same allowlist on an untrusted mixed-domain payload.
    let save = game.slot().snapshot().unwrap().clone();
    let mut data = json!({
        "profiler": PerfObservation::from_capture(&capture,&PerfQuery::default()).unwrap(),
        "profile_id": PROFILE, "user_id":"player-0", "join_descriptor":DESCRIPTOR,
        "save": save.outbox, "note":save.note,
    });
    project_perf(&mut data);
    assert!(data.get("save").is_none());
    private_data_absent(&serde_json::to_vec(&data).unwrap());
    let mut editor = ProfilerState::default();
    for &evidence in &capture.frames {
        editor.push(ProfilerFrameSample {
            source: ProfilerSource::PlayProcess,
            evidence,
            ..Default::default()
        });
    }
    // Importing the final samples skips the runtime's pending and completion revisions.
    let imported = editor.capture();
    assert_eq!(imported.frames, capture.frames);
    assert_eq!(imported.capture_id, capture.capture_id);
    assert_eq!(
        capture.revision,
        imported.revision + 2 * game.telemetry().submissions.len() as u64
    );
    let mut strict = PerfBudgetSpec::realtime();
    strict.limits[0].maximum = 0;
    for (spec, cap) in [(PerfBudgetSpec::realtime(), 4096), (strict, 16384)] {
        let canonical = evaluate_budget(&capture, &spec);
        let query = if cap == 4096 {
            PerfQuery::default()
        } else {
            assert_eq!(canonical.verdict, BudgetVerdict::Exceeded);
            PerfQuery {
                mode: Some(PerfMode::Budget),
                budget: Some(spec.clone()),
                frame_sequence: Some(capture.frames[0].key.sequence),
                ..Default::default()
            }
        };
        let expected = if cap == 4096 {
            capture.frames.last().unwrap()
        } else {
            &capture.frames[0]
        };
        let observed = observe(&mut game.runtime, query, cap);
        assert_eq!(observed.sample, *expected);
        assert_eq!(observed.report, canonical);
        assert_eq!(
            editor.budget(&spec),
            PerfBudgetReport {
                revision: imported.revision,
                ..canonical.clone()
            }
        );
        assert_eq!(BudgetReport::evaluate_capture(&capture, &spec), canonical);
    }
}

#[test]
fn original_submission_survives_replay_and_budget_consumers_agree() {
    let mut game = Game::new(SessionPauseMode::SinglePlayer);
    rollback_achievement::offline_victory(&mut game);
    correlate(&mut game);
    parity(&mut game);
}
