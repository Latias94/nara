use super::*;

fn put(slot: &str, version: u8) -> PlatformCommand {
    PlatformCommand::Cloud(CloudRequest::Put {
        slot: slot.into(),
        expected_etag: (version > 1).then(|| (version - 1).to_string()),
        bytes: Some(vec![version]),
    })
}
fn get(slot: &str) -> PlatformCommand {
    PlatformCommand::Cloud(CloudRequest::Get { slot: slot.into() })
}

#[test]
fn blocked_reads_and_writes_keep_fifo_with_a_one_command_budget() {
    let (mut host, _, mut q) = fixture(10);
    let ids = [
        put("a", 1),
        put("a", 2),
        put("a", 3),
        get("a"),
        put("a", 4),
        get("b"),
        PlatformCommand::Refresh,
    ]
    .map(|command| q.try_push("store", 0, command).unwrap());
    for _ in 0..3 {
        assert_eq!(host.dispatch_commands(&mut q, 1), 1);
    }
    assert_eq!(host.dispatch_commands(&mut q, 1), 0);
    assert_eq!(q.depth(), 4);
    pump(&mut host);
    let events = take(&mut host);
    assert_eq!(events.len(), 3);
    for (event, i) in events.iter().zip([0, 5, 6]) {
        assert!(matches!(event, PlatformEvent::Completed(id, Ok(_)) if id == &ids[i]));
    }
    for id in &ids[1..5] {
        assert_eq!(host.dispatch_commands(&mut q, 8), 1);
        pump(&mut host);
        let events = take(&mut host);
        assert!(matches!(&events[..], [PlatformEvent::Completed(actual, Ok(_))] if actual == id));
        if id == &ids[3] {
            assert!(
                matches!(&events[0], PlatformEvent::Completed(_, Ok(PlatformResponse::Cloud { bytes: Some(b), .. })) if b == &[3])
            );
        }
    }
}

#[test]
fn cloud_limit_counts_backpressure_and_allows_other_services() {
    let (mut host, _, mut q) = fixture(10);
    for slot in ["a", "b", "c", "d", "e"] {
        q.try_push("store", 0, get(slot)).unwrap();
    }
    q.try_push("store", 0, PlatformCommand::Refresh).unwrap();
    assert_eq!(host.dispatch_commands(&mut q, 10), 5);
    assert_eq!(host.stats().backpressure, 1);
    assert_eq!(q.depth(), 1);
}

struct FailingProvider {
    name: &'static str,
    error: PlatformError,
    clock: AccountClock,
    invalidate: bool,
    polled: bool,
}
impl PlatformAdapter for FailingProvider {
    fn provider(&self) -> String {
        self.name.into()
    }
    fn account_clock(&self) -> AccountClock {
        self.clock.clone()
    }
    fn capabilities(&self) -> PlatformCapabilities {
        let mut c = PlatformCapabilities::default();
        if self.polled && self.invalidate {
            c.cloud = CapabilityStatus::Available;
        }
        c
    }
}
impl PlatformEventSource for FailingProvider {
    fn poll(
        &mut self,
        _: PlatformPollBudget,
        _: &mut PlatformEventSink<'_>,
    ) -> Result<(), PlatformError> {
        self.polled = true;
        Err(self.error.clone())
    }
}
fn failing_host(invalidate: bool) -> (PlatformHost, AccountClock) {
    let mut host = PlatformHost::default();
    let clock = AccountClock::default();
    for (name, error) in [
        ("a", PlatformError::Conflict),
        ("b", PlatformError::QueueFull),
    ] {
        host.register(Box::new(FailingProvider {
            name,
            error,
            clock: clock.clone(),
            invalidate: invalidate && name == "a",
            polled: false,
        }))
        .unwrap();
    }
    (host, clock)
}
#[test]
fn poll_keeps_first_error_in_rotating_order_unless_adapter_invalid() {
    let (mut host, _) = failing_host(false);
    for error in [PlatformError::Conflict, PlatformError::QueueFull] {
        assert_eq!(
            host.pump_with_clock(Default::default(), || Duration::ZERO),
            Err(error)
        );
    }
    let (mut host, _) = failing_host(true);
    assert_eq!(
        host.pump_with_clock(Default::default(), || Duration::ZERO),
        Err(PlatformError::InvalidAdapter)
    );
}
#[test]
fn projection_cannot_revalidate_an_invalid_provider() {
    let (mut host, clock) = failing_host(true);
    assert!(
        host.pump_with_clock(Default::default(), || Duration::ZERO)
            .is_err()
    );
    for generation in 0..=1 {
        host.stage_ingress(&mut PlatformIngress::default());
        assert!(!host.capabilities().providers().any(|(p, _)| p == "a"));
        let mut q = PlatformCommands::default();
        q.try_push("a", generation, PlatformCommand::Refresh)
            .unwrap();
        assert_eq!(host.dispatch_commands(&mut q, 1), 1);
        assert!(matches!(
            &take(&mut host)[..],
            [PlatformEvent::Completed(
                _,
                Err(PlatformError::InvalidAdapter)
            )]
        ));
        clock.switch(|_| {});
    }
}

#[test]
fn failed_install_never_publishes_or_admits_an_account() {
    let clock = AccountClock::default();
    assert!(std::panic::catch_unwind(|| clock.switch(|_| panic!("install failed"))).is_err());
    assert_eq!(clock.generation(), 0);
    for g in [0, 1] {
        assert_eq!(
            clock.submit(g, || panic!("poisoned enqueue")),
            Err(PlatformError::InvalidAdapter)
        );
    }
}
#[test]
fn callbacks_can_read_generation_and_recursive_switch_fails_without_blocking() {
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let clock = AccountClock::default();
        clock.switch(|next| {
            assert_eq!(next, 1);
            assert_eq!(clock.generation(), 0);
        });
        let nested = std::panic::catch_unwind(|| {
            clock.submit(1, || {
                clock.clone().switch(|_| {});
                Ok(())
            })
        });
        assert!(nested.is_err());
        assert_eq!(clock.submit(1, || Ok(())), Ok(()));
        tx.send(clock.generation()).unwrap();
    });
    assert_eq!(rx.recv_timeout(Duration::from_secs(3)), Ok(1));
}

#[test]
fn restored_local_backup_is_a_conflict_even_in_the_same_incarnation() {
    let rev = LocalRevision {
        incarnation: 1,
        revision: 5,
    };
    let ledger = CloudSyncLedger {
        slot_id: "s".into(),
        local_revision: Some(rev),
        cloud_etag: Some("v".into()),
        last_synced_content_digest: Some(blake3::hash(b"new").to_string()),
        ..Default::default()
    };
    assert_eq!(
        ledger.decide(
            LocalRevision { revision: 4, ..rev },
            CloudContent::verified(b"old"),
            ledger.base()
        ),
        SyncDecision::Conflict
    );
}
#[test]
fn malformed_ledger_cannot_start_upload_or_confirm() {
    let rev = LocalRevision {
        incarnation: 1,
        revision: 5,
    };
    let op = CloudSyncOperation {
        operation_id: "op".into(),
        direction: SyncDirection::Upload,
        baseline_local: rev,
        baseline_cloud: None,
        candidate_digest: Some(blake3::hash(b"x").to_string()),
        provider_id: "store".into(),
        account_generation: 0,
    };
    let mut ledger = CloudSyncLedger {
        slot_id: "s".into(),
        ..Default::default()
    };
    let content = CloudContent::verified(b"x");
    ledger
        .begin(op.clone(), content, CloudContent::Absent)
        .unwrap();
    for field in 0..11 {
        let mut bad = ledger.clone();
        let intent = bad.operation.as_mut().unwrap();
        match field {
            0 => bad.slot_id.clear(),
            1 => bad.last_synced_content_digest = Some("A".repeat(64)),
            2 => {
                bad.tombstone = true;
                bad.last_synced_content_digest = op.candidate_digest.clone();
            }
            3 => intent.candidate_digest = Some("f".repeat(63)),
            4 => intent.candidate_digest = Some("G".repeat(64)),
            5 => intent.operation_id.clear(),
            6 => intent.provider_id.clear(),
            7 => intent.baseline_cloud = Some(String::new()),
            8 => intent.baseline_cloud = Some("unexpected".into()),
            9 => intent.candidate_digest = Some("A".repeat(64)),
            _ => intent.direction = SyncDirection::Download,
        }
        let original = bad.clone();
        assert_eq!(bad.validate(), Err(CloudError::InvalidOperation));
        assert!(bad.upload(Some(b"x".to_vec())).is_err());
        assert_eq!(
            bad.confirm(original.operation.as_ref().unwrap(), rev, "v".into()),
            Err(CloudError::InvalidOperation)
        );
        assert_eq!(bad, original);
    }
    ledger.operation = None;
    ledger.cloud_etag = Some(String::new());
    assert!(ledger.begin(op, content, CloudContent::Absent).is_err());
}

#[test]
fn rejected_and_redundant_callbacks_preserve_poll_budget() {
    let mut queues = host::Queues::default();
    let mut sink = PlatformEventSink {
        provider: "store",
        generation: 0,
        remaining: 1,
        queues: &mut queues,
    };
    let invite = JoinRequest {
        provider: "store".into(),
        lobby: "a".into(),
        join_descriptor: vec![1],
    };
    assert_eq!(
        sink.join(0, invite.clone()),
        Err(PlatformError::InvalidAdapter)
    );
    sink.queues.accounts.insert(
        "store".into(),
        std::sync::Arc::new(lobby::Account {
            provider: "store".into(),
            generation: 0,
            clock: Default::default(),
        }),
    );
    assert_eq!(sink.join(0, invite), Err(PlatformError::QueueFull));
    assert_eq!(
        sink.overlay(0, "x".repeat(257), true),
        Err(PlatformError::InvalidAdapter)
    );
    sink.overlay(0, "user".into(), false).unwrap();
    let mut q = PlatformCommands::default();
    let id = q.try_push("store", 0, PlatformCommand::Refresh).unwrap();
    sink.complete(id, Ok(PlatformResponse::Done)).unwrap();
    assert_eq!(sink.remaining(), 1);
    sink.queues.ingress.overlays.sequence = u64::MAX;
    sink.overlay(0, "user".into(), true).unwrap();
    assert_eq!(sink.remaining(), 0);
    assert_eq!(sink.queues.ingress.overlays.sequence, 0);
    sink.queues.ingress.overlays.sequence = u64::MAX;
    sink.queues.ingress.overlays.reset("store");
    assert_eq!(sink.queues.ingress.overlays.sequence, 0);
}
#[test]
fn full_overlay_table_retains_mock_callback_for_retry() {
    let mut mock = MockPlatformAdapter::new("store");
    let mut queues = host::Queues::default();
    let mut sink = PlatformEventSink {
        provider: "store",
        generation: 0,
        remaining: OverlayStateTable::CAPACITY + 2,
        queues: &mut queues,
    };
    for i in 0..OverlayStateTable::CAPACITY {
        sink.overlay(0, i.to_string(), true).unwrap();
    }
    mock.inject(OverlayOpened);
    assert_eq!(
        mock.poll(Default::default(), &mut sink),
        Err(PlatformError::QueueFull)
    );
    sink.overlay(0, "0".into(), false).unwrap();
    mock.poll(Default::default(), &mut sink).unwrap();
    assert!(
        sink.queues
            .ingress
            .overlays
            .owners()
            .any(|(_, user, _)| user == "player")
    );
    assert_eq!(sink.remaining(), 0);
}
#[test]
fn mock_unlocks_are_per_generation() {
    let (mut host, mock, mut q) = fixture(4);
    q.try_push("store", 0, PlatformCommand::Unlock(key()))
        .unwrap();
    host.dispatch_commands(&mut q, 1);
    pump(&mut host);
    take(&mut host);
    assert_eq!(mock.logical_unlocks(&key()), 1);
    mock.switch_account();
    pump(&mut host);
    assert_eq!(mock.logical_unlocks(&key()), 0);
    q.try_push("store", 1, PlatformCommand::Query(key()))
        .unwrap();
    host.dispatch_commands(&mut q, 1);
    pump(&mut host);
    assert!(matches!(
        &take(&mut host)[..],
        [PlatformEvent::Completed(
            _,
            Ok(PlatformResponse::Unlocked(false))
        )]
    ));
}
#[test]
fn absent_read_does_not_consume_payload_fault() {
    let (mut host, mock, mut q) = fixture(4);
    mock.inject(CorruptCloudPayload);
    for command in [put("a", 1), get("absent"), get("a")] {
        q.try_push("store", 0, command).unwrap();
        host.dispatch_commands(&mut q, 1);
        pump(&mut host);
    }
    assert!(
        matches!(&take(&mut host)[2], PlatformEvent::Completed(_, Ok(PlatformResponse::Cloud { bytes: Some(b), .. })) if b == &[1, 255])
    );
}
#[test]
fn validation_precedes_queue_admission_and_presence_coalescing() {
    let mut q = PlatformCommands::new(8);
    let presence = |status: String| {
        PlatformCommand::Presence(UpdatePresence {
            user: "u".into(),
            status,
        })
    };
    q.try_push("store", 0, presence("ok".into())).unwrap();
    for provider in ["", &"p".repeat(257)] {
        assert!(q.try_push(provider, 0, PlatformCommand::Refresh).is_err());
    }
    for command in [
        presence("s".repeat(4097)),
        PlatformCommand::Presence(UpdatePresence {
            user: "u".repeat(257),
            status: "ok".into(),
        }),
        PlatformCommand::Invite {
            lobby: "l".repeat(257),
            user: "u".into(),
        },
        PlatformCommand::Invite {
            lobby: "l".into(),
            user: String::new(),
        },
        PlatformCommand::Cloud(CloudRequest::Put {
            slot: "s".into(),
            expected_etag: Some(String::new()),
            bytes: None,
        }),
    ] {
        assert!(q.try_push("store", 0, command).is_err());
    }
    assert_eq!(q.depth(), 1);
    assert!(matches!(&q.pending[0].1, PlatformCommand::Presence(p) if p.status == "ok"));
}
#[test]
fn busy_receipt_precedes_durability_and_rollback_prunes_rows() {
    let mut out = AchievementOutbox::new("store", "player").unwrap();
    out.speculate(key(), 2, AchievementDelivery::QueryableUnlock)
        .unwrap();
    let active = out.prepare(1, CapabilityStatus::Available);
    let busy = out.prepare(2, CapabilityStatus::Available);
    assert!(matches!(
        out.committed(busy, 2, StorageDurability::Volatile),
        Err(OutboxError::Busy)
    ));
    out.rollback_from(2);
    assert!(out.entries().is_empty());
    out.cancel(active).unwrap();
}
#[test]
fn separate_queues_never_alias_reservations() {
    let (mut host, _, mut first) = fixture(2);
    let mut second = PlatformCommands::default();
    let a = first
        .try_push("store", 0, PlatformCommand::Refresh)
        .unwrap();
    let b = second
        .try_push("store", 0, PlatformCommand::Refresh)
        .unwrap();
    assert_ne!(a.request_sequence, b.request_sequence);
    host.dispatch_commands(&mut first, 1);
    host.dispatch_commands(&mut second, 1);
    assert_eq!(host.in_flight(), 2);
}
#[cfg(any(windows, target_os = "macos"))]
#[test]
fn ownership_folds_case_without_lossy_path_conversion() {
    let mut reg = CloudOwnershipRegistry::default();
    let dir = std::env::current_dir().unwrap();
    let mut claim =
        |path: &std::path::Path, slot| reg.claim(path, slot, CloudSyncOwnership::NaraManaged, true);
    claim(&dir.join("SÄVE"), "a").unwrap();
    assert_eq!(claim(&dir.join("säve"), "b"), Err(CloudError::Ownership));
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        claim(&dir.join(std::ffi::OsStr::from_bytes(b"a\xff")), "c").unwrap();
        claim(&dir.join(std::ffi::OsStr::from_bytes(b"a\xfe")), "d").unwrap();
    }
    #[cfg(windows)]
    {
        let canonical = dir.canonicalize().unwrap();
        assert_eq!(
            claim(&canonical.join("säve"), "e"),
            Err(CloudError::Ownership)
        );
    }
}

#[test]
fn provider_length_limit_is_shared_without_restricting_business_ids() {
    for len in [256, 257, 512] {
        let provider = "x".repeat(len);
        let accepted = len == 256;
        let mut host = PlatformHost::default();
        assert_eq!(
            host.register(Box::new(MockPlatformAdapter::new(&provider)))
                .is_ok(),
            accepted
        );
        assert_eq!(
            PlatformCommands::default()
                .try_push(&provider, 0, PlatformCommand::Refresh)
                .is_ok(),
            accepted
        );
        assert_eq!(
            AchievementOutbox::new(&provider, &"p".repeat(512)).is_ok(),
            accepted
        );
    }
}

#[test]
fn restored_content_and_tombstones_require_complete_baselines() {
    let rev = LocalRevision {
        incarnation: 1,
        revision: 5,
    };
    let mut ledger = CloudSyncLedger {
        slot_id: "s".into(),
        ..Default::default()
    };
    let mut op = CloudSyncOperation {
        operation_id: "save".into(),
        direction: SyncDirection::Upload,
        baseline_local: rev,
        baseline_cloud: None,
        candidate_digest: Some(blake3::hash(b"save").to_string()),
        provider_id: "store".into(),
        account_generation: 0,
    };
    for content in [CloudContent::verified(b"save"), CloudContent::Tombstone] {
        ledger.begin(op.clone(), content, ledger.base()).unwrap();
        ledger.confirm(&op, rev, "v".into()).unwrap();
        ledger.validate().unwrap();
        let next = CloudSyncOperation {
            operation_id: "next".into(),
            baseline_cloud: Some("v".into()),
            candidate_digest: Some(blake3::hash(b"new").to_string()),
            ..op.clone()
        };
        let local = CloudContent::verified(b"new");
        for missing in 0..3 {
            let mut bad = ledger.clone();
            match missing {
                0 => bad.local_revision = None,
                1 => bad.cloud_etag = None,
                _ => {
                    bad.last_synced_content_digest = None;
                    bad.tombstone = false;
                }
            }
            let mut bad =
                CloudSyncLedger::decode_postcard(&bad.encode_postcard().unwrap()).unwrap();
            assert_eq!(bad.validate(), Err(CloudError::InvalidOperation));
            assert_eq!(bad.decide(rev, local, content), SyncDecision::Conflict);
            assert_eq!(
                bad.begin(next.clone(), local, content),
                Err(CloudError::InvalidOperation)
            );
            bad.operation = Some(next.clone());
            let mut restored =
                CloudSyncLedger::decode_postcard(&bad.encode_postcard().unwrap()).unwrap();
            assert!(restored.upload(Some(b"new".to_vec())).is_err());
            assert_eq!(
                restored.confirm(&next, rev, "v2".into()),
                Err(CloudError::InvalidOperation)
            );
            assert_eq!(restored, bad);
        }
        op = CloudSyncOperation {
            candidate_digest: None,
            operation_id: "delete".into(),
            ..next
        };
    }
}
