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
        complete: true,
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
            has_missing_children: false,
            index,
            parent,
            start_ns,
            duration_ns,
            name: "pass".into(),
        });
    }
    assert_eq!(tree.exclusive_ns(0), Some(15));
    assert_eq!(tree.exclusive_ns(1), Some(35));
    tree.complete = false;
    tree.scopes[1].has_missing_children = true;
    assert_eq!(tree.exclusive_ns(1), None);
    assert_eq!(tree.exclusive_ns(0), Some(15));
    tree.scopes[1].has_missing_children = false;
    tree.dropped_scopes = 1;
    assert_eq!(tree.exclusive_ns(0), None);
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

#[test]
fn hitch_gate_requires_all_domains_on_every_frame() {
    use Measurement::*;
    let spec = PerfBudgetSpec {
        max_hitches: Some(0),
        ..Default::default()
    };
    let verdict = |frames| {
        evaluate_budget(
            &PerfCapture {
                frames,
                ..Default::default()
            },
            &spec,
        )
        .verdict
    };
    let valid = FrameSample {
        cpu_work_ns: Measured(7),
        fixed_sim_ns: Measured(0),
        gpu_ns: Measured(3),
        present_wait_ns: Measured(0),
        ..Default::default()
    };
    assert_eq!(verdict(vec![valid]), BudgetVerdict::Passed);
    assert_eq!(
        verdict(vec![FrameSample::default()]),
        BudgetVerdict::InsufficientEvidence
    );
    for missing in [
        FrameSample {
            gpu_ns: Pending,
            ..valid
        },
        FrameSample {
            fixed_sim_ns: Disabled,
            ..valid
        },
        FrameSample {
            present_wait_ns: Disabled,
            ..valid
        },
        FrameSample {
            cpu_work_ns: Disabled,
            ..valid
        },
    ] {
        assert_eq!(
            verdict(vec![valid, missing]),
            BudgetVerdict::InsufficientEvidence
        );
    }
    let missing_fixed = FrameSample {
        fixed_sim_ns: Disabled,
        ..valid
    };
    assert_eq!(
        HitchAttribution::classify(&missing_fixed, [5; 4])
            .unwrap()
            .primary,
        HitchClass::CpuWork
    );
    assert_eq!(
        HitchAttribution::classify(&valid, [5; 4]).unwrap().primary,
        HitchClass::CpuWork
    );
}
#[test]
fn eviction_never_reopens_a_completed_ticket() {
    let mut map = SubmissionCorrelator::new(2);
    let key = FrameKey::default();
    for serial in 1..=1025 {
        let ticket = SubmissionTicket { epoch: 1, serial };
        assert_eq!(map.register(key, ticket, &[]), Measurement::Pending);
        map.complete(0, ticket, Measurement::Measured(1));
    }
    let first = SubmissionTicket {
        epoch: 1,
        serial: 1,
    };
    assert!(map.lookup(0, first).is_none());
    assert_eq!(
        map.register(key, first, &[]),
        Measurement::Unavailable(ReasonCode::InvalidSample)
    );
}
#[test]
fn clock_panics_never_leave_a_phantom_parent() {
    use std::panic::catch_unwind;
    let pool = SpanRecorder::default();
    assert!(catch_unwind(|| pool.begin(Default::default(), || panic!("begin"))).is_err());
    drop(pool.begin(Default::default(), || 1));
    assert!(
        catch_unwind(|| drop(pool.begin(Default::default(), || {
            static CALLS: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
            assert_eq!(CALLS.fetch_add(1, std::sync::atomic::Ordering::Relaxed), 0);
            1
        })))
        .is_err()
    );
    drop(pool.begin(Default::default(), || 1));
    let mut count = 0;
    pool.drain(|s| {
        assert_eq!(s.parent_id, 0);
        count += 1;
    });
    assert_eq!(count, 2);
}

#[test]
fn allocator_throttle_rejects_future_or_foreign_reports() {
    let sample = AllocatorSample {
        epoch: 7,
        sequence: 100,
        bytes: Some((50, 80)),
    };
    assert_eq!(sample.age(7, 99), None);
    assert_eq!(sample.age(7, 100), Some(0));
    assert_eq!(sample.age(7, 129), Some(29));
    assert_eq!(sample.age(7, 130), None);
    assert_eq!(sample.age(8, 100), None);
}

#[test]
fn drain_preserves_live_guards_across_rotations() {
    let pool = SpanRecorder::default();
    let barrier = std::sync::Barrier::new(2);
    let mut seen = std::collections::BTreeSet::new();
    let mut collect = |r: SpanRecord| {
        assert_eq!(r.frame_sequence, u64::from(r.name_id));
        assert_eq!(r.context_id, !r.name_id);
        assert!(seen.insert(r.name_id));
    };
    let begin = |n: u32| {
        pool.begin(
            SpanRecord {
                name_id: n,
                frame_sequence: n.into(),
                context_id: !n,
                ..Default::default()
            },
            || 1,
        )
        .unwrap()
    };
    std::thread::scope(|scope| {
        scope.spawn(|| {
            let held = begin(0);
            barrier.wait();
            barrier.wait();
            drop(held);
            for i in 1..=2048 {
                drop(begin(i));
            }
        });
        barrier.wait();
        for n in 2049..=2052 {
            pool.drain(&mut collect);
            drop(begin(n));
        }
        barrier.wait();
        for _ in 0..16 {
            pool.drain(&mut collect);
        }
    });
    pool.drain(&mut collect);
    assert_eq!(seen.len(), 2053);
}

#[test]
fn interleaved_recorders_reuse_chunks_and_remove_non_top_parents() {
    let a = SpanRecorder::default();
    let b = SpanRecorder::default();
    let start = |pool: &SpanRecorder| pool.begin(Default::default(), || 1).unwrap().span_id();
    for i in 1..=2048 {
        assert_eq!(start(&a), i);
        assert_eq!(start(&b), i);
    }
    let first = a.begin(Default::default(), || 1).unwrap();
    let other = b.begin(Default::default(), || 1).unwrap();
    let second = a.begin(Default::default(), || 1).unwrap();
    drop(first);
    start(&a);
    drop(second);
    start(&a);
    start(&b);
    drop(other);
    let mut parents = Vec::new();
    a.drain(|r| {
        if r.span_id > 2048 {
            parents.push(r.parent_id);
        }
    });
    assert_eq!(parents, [0, 2049, 2050, 0]);
    b.drain(|r| {
        if r.span_id == 2050 {
            assert_eq!(r.parent_id, 2049);
        }
    });
}

#[test]
fn trace_phase_is_a_json_string() {
    for (ph, escaped) in [
        ('"', r#"\""#),
        ('\\', r"\\"),
        ('\n', r"\n"),
        ('\0', r"\u0000"),
    ] {
        let mut bytes = Vec::new();
        let mut out = ChromeTrace::new(&mut bytes).unwrap();
        out.consume(&TraceEvent {
            name: String::new(),
            cat: String::new(),
            ph,
            pid: 0,
            tid: 0,
            ts: 0,
            dur: None,
            args: vec![],
        })
        .unwrap();
        out.finish().unwrap();
        assert!(
            String::from_utf8(bytes)
                .unwrap()
                .contains(&format!(r#""ph":"{escaped}""#))
        );
    }
}

#[test]
fn missing_fixed_sim_does_not_hide_cpu_hitch() {
    let f = FrameSample {
        cpu_work_ns: Measurement::Measured(25),
        gpu_ns: Measurement::Measured(5),
        ..Default::default()
    };
    assert_eq!(
        HitchAttribution::classify(&f, [10; 4]).unwrap().primary,
        HitchClass::CpuWork
    );
}

#[test]
fn device_max_is_independent_until_session_close() {
    let mut epochs = GpuEpochs::default();
    assert!(epochs.admit((1, u64::MAX), 4));
    assert!(epochs.admit((1, 1), 4));
    epochs.retire((1, u64::MAX));
    assert!(epochs.retired((1, u64::MAX)));
    assert!(!epochs.retired((1, 1)));
    epochs.retire_session(1);
    assert!(epochs.retired((1, 1)));
    assert!(epochs.retired((1, 2)));
}

#[test]
fn pacing_rejects_zero_and_pressure_events_can_reenter() {
    let mut h = EngineHealthSnapshot::default();
    h.set_pacing(3, 0);
    assert_eq!(
        h.frame_limit,
        Measurement::Unavailable(ReasonCode::InvalidSample)
    );
    assert_eq!(h.frames_in_flight, Measurement::Measured(3));
    let cursor = PressureCursor::default();
    let observed = cursor.observe(1, None, |_| {
        assert_eq!(cursor.observe(1, None, |_| (2, Some(9))), Some(9));
        (1, Some(5))
    });
    assert_eq!(observed, Some(9));
    cursor.observe(1, None, |last| {
        assert_eq!(last, 2);
        (last, None)
    });
}

#[cfg(feature = "chrome")]
#[test]
fn health_budget_deserialization_checks_scale() {
    for n in [0, 1, 10000, 10001] {
        let result =
            serde_json::from_value::<HealthBudget>(serde_json::json!({"min_drs_scale_bps":n}));
        assert_eq!(result.is_ok(), (1..=10000).contains(&n));
    }
}

#[test]
fn one_long_lived_guard_does_not_exhaust_the_other_slab() {
    let recorder = SpanRecorder::default();
    let held = recorder.begin(Default::default(), || 0).unwrap();
    recorder.drain(|_| panic!("unfinished span"));
    for _ in 0..16 {
        for _ in 0..10_000 {
            drop(recorder.begin(Default::default(), || 1).unwrap());
        }
        let mut count = 0;
        recorder.drain(|span| {
            assert_eq!(span.parent_id, 0);
            count += 1;
        });
        assert_eq!(count, 10_000);
    }
    drop(held);
    let mut final_records = Vec::new();
    recorder.drain(|span| final_records.push(span));
    assert_eq!(final_records.len(), 1);
    assert_eq!(final_records[0].start_ns, 0);
}

#[test]
fn pinned_slab_never_starves_concurrent_background_writers() {
    use std::sync::{Arc, mpsc};
    let recorder = Arc::new(SpanRecorder::default());
    // Pin slab 0 with a long-lived guard.
    let held = recorder.begin(Default::default(), || 0).unwrap();
    let (req_tx, req_rx) = mpsc::channel::<()>();
    let (ack_tx, ack_rx) = mpsc::channel::<()>();
    let worker_rec = Arc::clone(&recorder);
    let writer = std::thread::spawn(move || {
        while req_rx.recv().is_ok() {
            drop(worker_rec.begin(Default::default(), || 2).unwrap());
            ack_tx.send(()).unwrap();
        }
    });
    // Drain 20 waves of 5,000 spans (100,000 > CAPACITY=65,536) while a background
    // writer overlaps EVERY drain() collect() callback. With 3 slabs, the idle slab
    // is always reclaimed without starvation or overflow.
    let mut drained = 0usize;
    let mut background_emitted = 0usize;
    for _ in 0..20 {
        for _ in 0..5_000 {
            drop(recorder.begin(Default::default(), || 1).unwrap());
        }
        let mut overlapped = false;
        recorder.drain(|_| {
            if !overlapped {
                overlapped = true;
                req_tx.send(()).unwrap();
                ack_rx.recv().unwrap();
                background_emitted += 1;
            }
            drained += 1;
        });
    }
    drop(req_tx);
    writer.join().unwrap();
    drop(held);
    recorder.drain(|_| drained += 1);
    assert_eq!(recorder.overflow_count(), 0);
    assert_eq!(drained, 20 * 5_000 + background_emitted + 1);
}
