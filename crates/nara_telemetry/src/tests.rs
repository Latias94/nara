use super::*;
#[test]
fn correlation_100k_reordered() {
    let mut map = SubmissionCorrelator::new(100);
    let mut credited = 0;
    for epoch in 1..=1000 {
        let session = epoch / 10;
        let ticket = |serial| SubmissionTicket { epoch, serial };
        let key = |serial| FrameKey {
            session_epoch: session,
            source: FrameSource::Runtime(8),
            sequence: epoch * 100 + serial / 2,
        };
        for i in 0..100 {
            assert_eq!(
                map.register(key(i), ticket(i), &[7, 9]),
                Measurement::Pending
            );
        }
        for i in 0..100 {
            let n = (73 * i + 11) % 100;
            assert!(
                map.complete(session + 1, ticket(n), Measurement::Measured(7))
                    .is_none()
            );
            if n % 17 != 0 {
                assert_eq!(
                    map.complete(session, ticket(n), Measurement::Measured(n)),
                    Some(key(n))
                );
                assert_eq!(
                    map.complete(session, ticket(n), Measurement::Measured(1)),
                    None
                );
            }
        }
        map.expire_epoch(session, epoch);
        for c in map.drain_completed() {
            credited += 1;
            assert_eq!(c.frame, key(c.ticket.serial));
            assert_eq!(c.targets, [7, 9]);
            if c.ticket.serial % 17 == 0 {
                assert_eq!(c.duration.status(), MeasurementStatus::Expired)
            } else {
                assert_eq!(c.duration, Measurement::Measured(c.ticket.serial));
            }
        }
        for i in 0..100 {
            assert_eq!(map.lookup(session, ticket(i)).unwrap().frame, key(i));
        }
    }
    assert_eq!(credited, 100000);
    assert_eq!(map.dropped, 0);
}
#[test]
fn nested_overlap() {
    let mut tree = GpuPassTree {
        frame_key: Default::default(),
        ticket: SubmissionTicket {
            epoch: 1,
            serial: 1,
        },
        gpu_duration_ns: Measurement::Measured(100),
        alignment: ClockAlignment::RelativeOnly,
        dropped_scopes: 0,
        scopes: vec![],
    };
    for (index, parent, start_ns, duration_ns) in [
        (0, None, 10, 100),
        (1, Some(0), 0, 40),
        (2, Some(0), 25, 50),
        (3, Some(1), 20, 5),
        (4, Some(0), 90, 50),
    ] {
        tree.scopes.push(GpuScope {
            index,
            parent,
            start_ns,
            duration_ns,
            name: "pass".into(),
        });
    }
    assert_eq!(tree.exclusive_ns(0), Some(15));
    assert_eq!(tree.exclusive_ns(1), Some(35));
}
#[test]
fn ten_thousand_spans_per_frame() {
    let pool = SpanRecorder::default();
    assert!(pool.pool_bytes() <= 16 * 1024 * 1024);
    assert!(size_of::<SpanRecord>() <= 48);
    for sequence in 1..=4 {
        std::thread::scope(|scope| {
            for _ in 0..8 {
                scope.spawn(|| {
                    for _ in 0..1250 {
                        let _s = pool.begin(
                            SpanRecord {
                                frame_sequence: sequence,
                                ..Default::default()
                            },
                            || 1,
                        );
                    }
                });
            }
        });
        let mut n = 0;
        pool.drain(|s| {
            assert_eq!(s.frame_sequence, sequence);
            n += 1;
        });
        assert_eq!(n, 10000);
    }
    assert_eq!(pool.overflow_count(), 0);
    for _ in 0..140000 {
        drop(pool.begin(Default::default(), || 0));
    }
    assert!(pool.overflow_count() > 0);
}
#[test]
fn unwind_closes_span() {
    let pool = SpanRecorder::default();
    let _ = std::panic::catch_unwind(|| {
        let _s = pool.begin(Default::default(), || 1);
        panic!("unwind");
    });
    drop(pool.begin(Default::default(), || 2));
    let mut n = 0;
    pool.drain(|s| {
        assert_eq!(s.parent_id, 0);
        n += 1;
    });
    assert_eq!(n, 2);
}
#[test]
fn mixed_hitch_and_missing_evidence() {
    use Measurement::*;
    let mut f = FrameSample {
        cpu_work_ns: Measured(30),
        fixed_sim_ns: Measured(20),
        gpu_ns: Measured(19),
        ..Default::default()
    };
    let class = |f: &FrameSample| HitchAttribution::classify(f, [10; 4]).unwrap().primary;
    assert_eq!(class(&f), HitchClass::Mixed);
    f.gpu_ns = Measured(18);
    assert_eq!(class(&f), HitchClass::FixedSimulation);
    f.gpu_ns = Pending;
    assert_eq!(class(&f), HitchClass::Unknown);
    let spec = PerfBudgetSpec {
        limits: vec![MetricLimit {
            metric: PerfMetric::Gpu,
            aggregation: Aggregation::P95,
            maximum: 0,
        }],
        ..Default::default()
    };
    let mut c = PerfCapture {
        frames: vec![f],
        ..Default::default()
    };
    assert_eq!(
        evaluate_budget(&c, &spec).verdict,
        BudgetVerdict::InsufficientEvidence
    );
    c.frames[0].gpu_ns = Measured(0);
    assert_eq!(evaluate_budget(&c, &spec).verdict, BudgetVerdict::Passed);
}
