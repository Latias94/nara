use super::*;
use Measurement::Measured;

fn ticket(serial: u64) -> SubmissionTicket {
    SubmissionTicket { epoch: 1, serial }
}
fn cpu(serial: u64) -> ProfileSnapshotV1 {
    let mut s = ProfileSnapshotV1::new(ticket(serial));
    s.cpu_total_ns = Measured(serial * 1_000_000);
    s
}
fn repeated_draw(gpu_ns: u64) -> ProfilePassTiming {
    let mut timing = pass("draw", gpu_ns);
    timing.path[1].1 = 1;
    timing
}
fn pass(name: &str, gpu_ns: u64) -> ProfilePassTiming {
    ProfilePassTiming {
        path: vec![("frame".into(), 0), (name.into(), 0)],
        name: name.into(),
        parent: Some("frame".into()),
        depth: 1,
        gpu_ns,
    }
}

#[test]
fn lag_and_out_of_order_callbacks_never_attach_stale_gpu_data() {
    let mut history = ProfileTicketCorrelator::new(4);
    for n in 1..=4 {
        history.record_cpu(ticket(n), cpu(n));
    }
    assert_eq!(history.latest_with_status(), Some(cpu(4)));
    history.record_gpu(ticket(2), 22, vec![pass("second", 12)]);
    history.record_gpu(ticket(1), 11, vec![]);
    let latest = history.latest_with_status().unwrap();
    assert_eq!(latest.gpu_ticket, Some(ticket(2)));
    assert_eq!(
        latest.alignment,
        ProfileTicketAlignment::Lagging { ticket_delta: 2 }
    );
    assert_eq!(latest.gpu_total_ns, Measurement::Pending);
    assert!(latest.passes.is_empty());
    let done = history.latest_matched().unwrap();
    assert_eq!(done.cpu_ticket, ticket(2));
    assert_eq!(done.gpu_ticket, Some(done.cpu_ticket));
    assert_eq!(done.cpu_total_ns, Measured(2_000_000));
    assert_eq!(done.gpu_total_ns, Measured(22));
    assert_eq!(done.passes, [pass("second", 12)]);
    history.record_gpu(ticket(4), 44, vec![]);
    assert_eq!(history.latest_with_status(), history.latest_matched());
    assert_eq!(history.pending_tickets().collect::<Vec<_>>(), [ticket(3)]);
}

#[test]
fn bounded_history_respects_epoch_eviction_and_unavailable_timings() {
    let mut history = ProfileTicketCorrelator::new(2);
    history.record_gpu(ticket(1), 1, vec![]);
    history.record_cpu(ticket(1), cpu(1));
    assert!(history.latest_matched().is_some());
    for n in 2..=3 {
        history.record_cpu(ticket(n), cpu(n));
    }
    history.record_gpu(ticket(1), 10, vec![]);
    assert!(history.latest_matched().is_none());
    history.record_gpu(ticket(3), 3, vec![]);
    let next = SubmissionTicket {
        epoch: 2,
        serial: 3,
    };
    history.record_cpu(next, ProfileSnapshotV1::new(next));
    assert!(history.latest_matched().is_none());
    assert_eq!(
        history.latest_with_status().unwrap().alignment,
        ProfileTicketAlignment::Pending
    );
    history.record_gpu_status(next, Measurement::Disabled, vec![]);
    let result = history.latest_with_status().unwrap();
    assert_eq!(result.alignment, ProfileTicketAlignment::Unavailable);
    assert_eq!(result.gpu_total_ns, Measurement::Disabled);
    assert!(result.gpu_ticket.is_none());
}

#[test]
fn diff_preserves_repeated_added_removed_and_unmeasured_scopes() {
    let mut history = ProfileTicketCorrelator::default();
    history.record_cpu(ticket(2), cpu(2));
    history.record_gpu(
        ticket(2),
        8,
        vec![pass("draw", 4), repeated_draw(2), pass("old", 1)],
    );
    let mut a = history.latest_matched().unwrap();
    a.submission.direct_draw_calls = 3;
    a.submission.bindless.fallback_texture_overflow = 3;
    a.vram.nara_tracked_bytes = Measured(u64::MAX);
    let mut b = cpu(1);
    b.submission.indirect_draw_calls = 2;
    b.submission.bindless.admitted = 2;
    b.submission.bindless.fallback_sampler_overflow = 1;
    b.vram.nara_tracked_bytes = Measured(0);
    let pending = diff_profile_snapshots(&a, &b);
    assert!(pending.passes.is_empty());
    assert_eq!(pending.gpu_total_ns.delta, None);
    b.gpu_ticket = Some(ticket(1));
    b.alignment = ProfileTicketAlignment::Matched;
    b.gpu_total_ns = Measured(4);
    b.passes = vec![pass("draw", 2), repeated_draw(1), pass("new", 1)];
    let diff = diff_profile_snapshots(&a, &b);
    assert_eq!(diff.cpu_total_ns.delta_ms(), Some(-1.0));
    assert_eq!(diff.gpu_total_ns.speedup, Some(2.0));
    assert_eq!(diff.draw_calls.delta, Some(-1));
    assert_eq!(diff.bindless_admitted.delta, Some(2));
    assert_eq!(diff.bindless_fallbacks.delta, Some(-2));
    assert_eq!(diff.nara_tracked_bytes.delta, Some(-i128::from(u64::MAX)));
    assert_eq!(diff.nara_tracked_bytes.speedup, None);
    assert_eq!(
        diff.passes
            .iter()
            .map(|p| p.gpu_ns.delta.unwrap())
            .collect::<Vec<_>>(),
        [-2, -1, 1, -1]
    );
    assert_eq!(diff.passes[2].gpu_ns.baseline, None);
    assert_eq!(diff.passes[3].gpu_ns.candidate, None);
    #[cfg(feature = "chrome")]
    assert!(diff.to_json_pretty().is_ok());
}

#[cfg(feature = "chrome")]
#[test]
fn json_round_trip_rejects_mismatched_tickets_and_unknown_versions() {
    let mut history = ProfileTicketCorrelator::default();
    history.record_cpu(ticket(1), cpu(1));
    history.record_gpu(ticket(1), 23, vec![pass("a", 12)]);
    let s = history.latest_matched().unwrap();
    let json = s.to_json_pretty().unwrap();
    assert_eq!(ProfileSnapshotV1::from_json_str(&json).unwrap(), s);
    let mut bad = serde_json::to_value(&s).unwrap();
    bad["gpu_ticket"]["epoch"] = 2.into();
    assert!(ProfileSnapshotV1::from_json_str(&bad.to_string()).is_err());
    assert!(
        ProfileSnapshotV1::from_json_str(
            &json.replace("\"schema_version\": 1", "\"schema_version\": 2")
        )
        .is_err()
    );
}

#[test]
fn rejects_relabeling_and_ignores_old_callbacks_after_wraparound() {
    let mut history = ProfileTicketCorrelator::new(2);
    assert!(!history.record_cpu(ticket(1), cpu(2)));
    history.record_gpu(ticket(1), 10, vec![]);
    assert!(history.latest_matched().is_none());
    for n in 2..=12 {
        assert!(history.record_cpu(ticket(n), cpu(n)));
    }
    assert!(!history.record_cpu(ticket(1), cpu(1)));
    history.record_gpu(ticket(11), 110, vec![]);
    history.record_gpu_status(ticket(11), Measurement::Disabled, vec![]);
    assert_eq!(
        history.latest_matched().unwrap().gpu_total_ns,
        Measured(110)
    );
    assert_eq!(history.latest_with_status().unwrap().cpu_ticket, ticket(12));
    assert!(!ProfileTicketCorrelator::new(0).record_cpu(ticket(1), cpu(1)));
}

#[test]
fn pass_deltas_safely_ignores_overflowing_depth_and_empty_paths() {
    let mut a = cpu(1);
    a.gpu_ticket = Some(ticket(1));
    a.alignment = ProfileTicketAlignment::Matched;
    a.gpu_total_ns = Measured(100);
    a.passes = vec![
        ProfilePassTiming {
            path: vec![("frame".into(), 0)],
            name: "frame".into(),
            parent: None,
            depth: u32::MAX,
            gpu_ns: 999,
        },
        ProfilePassTiming {
            path: Vec::new(),
            name: "empty_zero".into(),
            parent: None,
            depth: 0,
            gpu_ns: 888,
        },
        ProfilePassTiming {
            path: Vec::new(),
            name: "empty_max".into(),
            parent: None,
            depth: u32::MAX,
            gpu_ns: 777,
        },
        pass("draw", 40),
    ];

    let mut b = cpu(2);
    b.gpu_ticket = Some(ticket(2));
    b.alignment = ProfileTicketAlignment::Matched;
    b.gpu_total_ns = Measured(80);
    b.passes = vec![pass("draw", 30)];

    let diff = diff_profile_snapshots(&a, &b);
    assert_eq!(diff.passes.len(), 1);
    assert_eq!(diff.passes[0].name, "draw");
    assert_eq!(diff.passes[0].depth, 1);
    assert_eq!(diff.passes[0].gpu_ns.delta, Some(-10));
}
