use crate::{
    mock::{MockFault::*, MockPlatformAdapter},
    *,
};
use nara_reflect::Schema;
use std::time::Duration;
fn fixture(cap: usize) -> (PlatformHost, MockPlatformAdapter, PlatformCommands) {
    let mut host = PlatformHost::new(cap);
    let mock = MockPlatformAdapter::new("store");
    host.register(Box::new(mock.clone())).unwrap();
    (host, mock, PlatformCommands::default())
}
fn pump(host: &mut PlatformHost) {
    host.pump_with_clock(Default::default(), || Duration::ZERO)
        .unwrap()
}
fn take(host: &mut PlatformHost) -> Vec<PlatformEvent> {
    let mut data = PlatformIngress::default();
    host.stage_ingress(&mut data);
    data.drain().collect()
}
fn key() -> AchievementKey {
    AchievementKey {
        profile_id: "player".into(),
        achievement_id: "boss".into(),
        authoritative_event_id: "match7:742".into(),
    }
}
#[test]
fn zero_provider_and_invalid_registration() {
    struct Bad;
    impl PlatformEventSource for Bad {
        fn poll(
            &mut self,
            _: PlatformPollBudget,
            _: &mut PlatformEventSink<'_>,
        ) -> Result<(), PlatformError> {
            Ok(())
        }
    }
    impl PlatformAdapter for Bad {
        fn provider(&self) -> String {
            "bad".into()
        }
        fn account_clock(&self) -> crate::AccountClock {
            Default::default()
        }
        fn capabilities(&self) -> PlatformCapabilities {
            PlatformCapabilities {
                identity: CapabilityStatus::Available,
                ..Default::default()
            }
        }
    }
    let mut host = PlatformHost::default();
    pump(&mut host);
    assert_eq!(
        host.capabilities().get("missing").capabilities.cloud,
        CapabilityStatus::Unavailable
    );
    assert_eq!(
        host.register(Box::new(Bad)),
        Err(PlatformError::InvalidAdapter)
    );
    let sdk = MockPlatformAdapter::new("store");
    host.register(Box::new(sdk.clone())).unwrap();
    assert_eq!(
        host.register(Box::new(sdk)),
        Err(PlatformError::DuplicateProvider)
    );
}
#[test]
fn bounded_presence_and_reserved_completions() {
    let (mut host, sdk, _) = fixture(1);
    let mut q = PlatformCommands::new(2);
    let presence = |status: &str| {
        PlatformCommand::Presence(UpdatePresence {
            user: "u".into(),
            status: status.into(),
        })
    };
    let id = q.try_push("store", 0, presence("a")).unwrap();
    q.try_push("store", 0, PlatformCommand::Refresh).unwrap();
    assert_eq!(q.try_push("store", 0, presence("b")).unwrap(), id);
    assert_eq!(
        q.try_push("store", 0, PlatformCommand::Refresh),
        Err(PlatformError::QueueFull)
    );
    sdk.inject(OverlayOpened);
    pump(&mut host);
    assert!(host.ingress().overlays.active());
    assert_eq!(host.dispatch_commands(&mut q, 32), 1);
    assert_eq!(sdk.latest_presence("u").as_deref(), Some("b"));
    pump(&mut host);
    assert_eq!(host.ingress().depth(), 1);
    sdk.inject(OverlayClosed);
    pump(&mut host);
    assert!(!host.ingress().overlays.active());
    assert_eq!(host.dispatch_commands(&mut q, 32), 0);
    assert!(
        matches!(&take(&mut host)[..],[PlatformEvent::Completed(actual,Ok(PlatformResponse::Done))] if *actual==id)
    );
    assert_eq!(host.dispatch_commands(&mut q, 32), 1);
}
#[test]
fn deterministic_invite_order_status_and_soft_budget() {
    let (mut host, sdk, _) = fixture(1);
    for (fault, status) in [
        (Offline, CapabilityStatus::Offline),
        (RateLimited, CapabilityStatus::TemporarilyUnavailable),
        (PermissionDenied, CapabilityStatus::PermissionDenied),
        (Online, CapabilityStatus::Available),
    ] {
        sdk.inject(fault);
        pump(&mut host);
        assert_eq!(host.capabilities().get("store").capabilities.cloud, status)
    }
    let invite = JoinRequest {
        provider: "store".into(),
        lobby: "l".into(),
        join_descriptor: vec![1, 2],
    };
    sdk.inject(DelayMs(50));
    sdk.inject(InviteReceived(invite.clone()));
    sdk.inject(OverlayOpened);
    sdk.inject(OverlayClosed);
    pump(&mut host);
    assert_eq!(host.ingress().depth(), 0);
    sdk.advance(50);
    let mut times = [Duration::ZERO, Duration::from_millis(1)].into_iter();
    host.pump_with_clock(Default::default(), || times.next().unwrap())
        .unwrap();
    assert_eq!(host.stats().over_budget, 1);
    assert_eq!(host.ingress().overlays.sequence, 2);
    assert!(
        matches!(&take(&mut host)[..],[PlatformEvent::JoinRequested(r)] if r.request==invite && r.account_generation==0)
    );
    pump(&mut host);
    assert_eq!(host.ingress().depth(), 0);
}
#[test]
fn stale_initial_callback_does_not_block_later_completions() {
    let (mut host, sdk, mut q) = fixture(4);
    sdk.inject(StaleAccountCallback);
    let stale = q.try_push("store", 0, PlatformCommand::Refresh).unwrap();
    let next = q.try_push("store", 0, PlatformCommand::Refresh).unwrap();
    host.dispatch_commands(&mut q, 2);
    pump(&mut host);
    assert_eq!(host.stats().stale_callbacks, 1);
    assert!(matches!(&take(&mut host)[..], [PlatformEvent::Completed(id, Ok(_))] if *id == next));
    assert!(host.expire(&stale));
}

#[test]
fn account_generation_rejects_late_replies_and_old_commands() {
    let (mut host, sdk, mut q) = fixture(4);
    sdk.inject(OverlayOpened);
    pump(&mut host);
    for _ in 0..2 {
        q.try_push("store", 0, PlatformCommand::Refresh).unwrap();
    }
    host.dispatch_commands(&mut q, 1);
    sdk.switch_account();
    pump(&mut host);
    assert!(!host.ingress().overlays.active());
    assert_eq!(host.capabilities().get("store").account_generation, 1);
    host.dispatch_commands(&mut q, 1);
    let results = take(&mut host);
    assert_eq!(results.len(), 2);
    assert!(results.iter().all(|e| matches!(
        e,
        PlatformEvent::Completed(_, Err(PlatformError::StaleAccount))
    )));
    sdk.inject(StaleAccountCallback);
    let id = q.try_push("store", 1, PlatformCommand::Refresh).unwrap();
    host.dispatch_commands(&mut q, 1);
    pump(&mut host);
    assert_eq!(host.stats().stale_callbacks, 2);
    assert!(host.expire(&id));
}
fn pending(delivery: AchievementDelivery) -> AchievementOutbox {
    let mut out = AchievementOutbox::new("store", "player").unwrap();
    for _ in 0..10 {
        assert!(out.speculate(key(), 742, delivery).unwrap());
        out.rollback_from(738);
        let probe = out.prepare(1, CapabilityStatus::Available);
        assert!(probe.snapshot().entries.is_empty());
        out.cancel(probe).unwrap();
    }
    out.speculate(key(), 742, delivery).unwrap();
    out.confirm_through(742);
    let prepare = out.prepare(2, CapabilityStatus::Offline);
    let bytes = prepare.snapshot().encode_postcard().unwrap();
    assert!(
        out.committed(&prepare, 2, StorageDurability::Strict)
            .unwrap()
            .is_none()
    );
    AchievementOutbox::restore(
        "store",
        "player",
        AchievementOutboxSnapshot::decode_postcard(&bytes).unwrap(),
    )
    .unwrap()
}
#[test]
fn rollback_offline_restart_lost_ack_and_duplicate_queries() {
    let (mut host, sdk, mut q) = fixture(1);
    let mut out = pending(AchievementDelivery::QueryableUnlock);
    assert_eq!(sdk.physical_attempts(), 0);
    assert_eq!(out.entries()[0].state, AchievementState::Pending);
    let prepare = out.prepare(3, CapabilityStatus::Available);
    let persisted = prepare.snapshot().clone();
    let command = out
        .committed(&prepare, 3, StorageDurability::Strict)
        .unwrap()
        .unwrap();
    sdk.inject(DropCallbackAfterCommit);
    let id = q.try_push("store", 0, command).unwrap();
    host.dispatch_commands(&mut q, 1);
    pump(&mut host);
    assert!(host.expire(&id));
    take(&mut host);
    let mut out = AchievementOutbox::restore("store", "player", persisted).unwrap();
    assert_eq!(out.entries()[0].state, AchievementState::VerifyRemote);
    sdk.inject(DuplicateCallback(100));
    q.try_push("store", 0, PlatformCommand::Query(key()))
        .unwrap();
    host.dispatch_commands(&mut q, 1);
    pump(&mut host);
    pump(&mut host);
    assert_eq!(host.stats().duplicate_callbacks, 100);
    assert!(matches!(
        &take(&mut host)[..],
        [PlatformEvent::Completed(
            _,
            Ok(PlatformResponse::Unlocked(true))
        )]
    ));
    for _ in 0..=100 {
        out.complete(&key(), Some(true)).unwrap()
    }
    assert_eq!(out.entries()[0].state, AchievementState::AckPendingSave);
    let ack = out.prepare(4, CapabilityStatus::Available);
    out.committed(&ack, 4, StorageDurability::Strict).unwrap();
    let e = &out.entries()[0];
    assert_eq!(e.logical_unlocks, 1);
    assert_eq!(e.duplicate_callbacks, 100);
    assert_eq!(e.state, AchievementState::Acknowledged);
    assert_eq!(sdk.logical_unlocks(&key()), 1);
    assert_eq!(sdk.physical_attempts(), 1);
    assert!(
        !out.speculate(
            AchievementKey {
                authoritative_event_id: "other".into(),
                ..key()
            },
            911,
            e.delivery
        )
        .unwrap()
    );
}
#[test]
fn crash_recovery_never_blindly_retries_unverifiable_unlocks() {
    use AchievementDelivery::*;
    for delivery in [
        IdempotencyKey,
        NaturallyIdempotent,
        Unverifiable,
        QueryableUnlock,
    ] {
        let mut out = pending(delivery);
        for durability in [StorageDurability::Volatile, StorageDurability::Unknown] {
            let prepare = out.prepare(3, CapabilityStatus::Available);
            assert_eq!(
                out.committed(&prepare, 3, durability).err(),
                Some(OutboxError::NotDurable)
            );
        }
        let prepare = out.prepare(3, CapabilityStatus::Available);
        assert_eq!(
            out.committed(&prepare, 4, StorageDurability::Strict).err(),
            Some(OutboxError::StaleReceipt)
        );
        assert!(matches!(
            out.prepare(3, CapabilityStatus::Available),
            OutboxCommit::Busy
        ));
        out.committed(&prepare, 3, StorageDurability::Strict)
            .unwrap();
        out.complete(&key(), None).unwrap();
        assert_eq!(out.entries()[0].unknown_outcomes, 1);
        let retry = out.prepare(5, CapabilityStatus::Available);
        let command = out.committed(&retry, 5, StorageDurability::Strict).unwrap();
        assert_eq!(
            command.is_some(),
            matches!(delivery, IdempotencyKey | NaturallyIdempotent)
        );
        if delivery == Unverifiable {
            assert_eq!(out.entries()[0].state, AchievementState::UnknownOutcome)
        }
    }
}
#[test]
fn cloud_classification_is_clock_independent() {
    use CloudContent::*;
    use SyncDecision::*;
    let b = CloudContent::verified(b"base");
    let l = CloudContent::verified(b"local");
    let r = CloudContent::verified(b"remote");
    for (base, local, remote, want) in [
        (b, l, l, InSync),
        (b, l, b, UploadLocal),
        (b, b, r, DownloadCloud),
        (b, l, r, Conflict),
        (Absent, l, r, Conflict),
        (Absent, l, Absent, UploadLocal),
        (Absent, Absent, r, DownloadCloud),
        (b, b, Absent, Conflict),
        (b, Tombstone, b, UploadLocal),
        (b, b, Tombstone, DownloadCloud),
        (b, Unreadable, Corrupted, Quarantined),
        (b, l, Unreadable, Deferred),
    ] {
        assert_eq!(reconcile(base, local, remote), want);
    }
    struct Merge;
    impl CloudConflictResolver<u32> for Merge {
        fn merge(&self, b: &u32, l: &u32, r: &u32) -> Result<u32, CloudMergeError> {
            Ok(l + r - b)
        }
    }
    let mut versions = CloudConflict {
        base: None,
        local: 4,
        cloud: 6,
    };
    assert!(versions.resolve(&Merge).is_err());
    versions.base = Some(2);
    assert_eq!(versions.resolve(&Merge).unwrap(), 8);
}
#[test]
fn ownership_claims_are_atomic() {
    use CloudSyncOwnership::*;
    let mut reg = CloudOwnershipRegistry::default();
    let a = std::env::current_dir().unwrap();
    let b = a.join("b");
    assert!(reg.claim(&a, "a", NaraManaged, false).is_err());
    reg.claim(&a, "a", NaraManaged, true).unwrap();
    assert!(reg.claim(&a, "b", ProviderAutoCloud, false).is_err());
    assert!(reg.claim(&b, "a", ProviderAutoCloud, false).is_err());
    reg.claim(&b, "b", ProviderAutoCloud, false).unwrap();
}
#[test]
fn conditional_cloud_write_rejects_concurrent_edit_and_corrupted_read() {
    let (mut host, sdk, mut q) = fixture(4);
    let bytes = b"verified envelope".to_vec();
    let mut ledger = CloudSyncLedger {
        slot_id: "game".into(),
        ..Default::default()
    };
    let rev = LocalRevision {
        incarnation: 7,
        revision: 0,
    };
    let op = CloudSyncOperation {
        operation_id: "a".into(),
        direction: SyncDirection::Upload,
        baseline_local: rev,
        baseline_cloud: None,
        candidate_digest: Some(blake3::hash(&bytes).to_hex().to_string()),
        provider_id: "store".into(),
        account_generation: 0,
    };
    ledger
        .begin(
            op.clone(),
            CloudContent::verified(&bytes),
            CloudContent::Absent,
        )
        .unwrap();
    let persisted = ledger.encode_postcard().unwrap();
    let mut ledger = CloudSyncLedger::decode_postcard(&persisted).unwrap();
    sdk.inject(ConcurrentCloudEdit);
    q.try_push(
        "store",
        0,
        PlatformCommand::Cloud(ledger.upload(Some(bytes)).unwrap()),
    )
    .unwrap();
    host.dispatch_commands(&mut q, 1);
    pump(&mut host);
    assert!(matches!(
        &take(&mut host)[..],
        [PlatformEvent::Completed(_, Err(PlatformError::Conflict))]
    ));
    assert!(
        ledger
            .confirm(&op, LocalRevision { revision: 1, ..rev }, "e".into())
            .is_err()
    );
    assert_eq!(ledger.base(), CloudContent::Absent);
    sdk.inject(CorruptCloudPayload);
    q.try_push(
        "store",
        0,
        PlatformCommand::Cloud(CloudRequest::Get {
            slot: "game".into(),
        }),
    )
    .unwrap();
    host.dispatch_commands(&mut q, 1);
    pump(&mut host);
    assert!(
        matches!(&take(&mut host)[..],[PlatformEvent::Completed(_,Ok(PlatformResponse::Cloud{bytes:Some(b),..}))] if b!=b"remote edit")
    );
}

#[test]
fn remote_tombstones_and_download_receipts_are_version_bound() {
    let revision = LocalRevision {
        incarnation: 9,
        revision: 41,
    };
    let mut ledger = CloudSyncLedger {
        slot_id: "profile".into(),
        ..Default::default()
    };
    let bytes = b"checkpoint";
    let cloud = CloudContent::verified(bytes);
    let mut operation = CloudSyncOperation {
        direction: SyncDirection::Download,
        provider_id: "store".into(),
        account_generation: 2,
        operation_id: "read-1".into(),
        baseline_local: revision,
        baseline_cloud: Some("v1".into()),
        candidate_digest: Some(blake3::hash(bytes).to_hex().to_string()),
    };
    ledger
        .begin(operation.clone(), CloudContent::Absent, cloud)
        .unwrap();
    assert_eq!(
        ledger.decide(revision, CloudContent::Absent, cloud),
        SyncDecision::Deferred
    );
    assert!(ledger.confirm(&operation, revision, "v1".into()).is_err());
    let next = LocalRevision {
        revision: 42,
        ..revision
    };
    assert!(ledger.confirm(&operation, next, "stale".into()).is_err());
    ledger.confirm(&operation, next, "v1".into()).unwrap();
    assert_eq!(ledger.decide(next, cloud, cloud), SyncDecision::InSync);
    assert_eq!(
        ledger.decide(
            LocalRevision {
                incarnation: 10,
                ..next
            },
            cloud,
            cloud
        ),
        SyncDecision::Conflict
    );
    operation.operation_id = "delete-2".into();
    operation.baseline_local = LocalRevision {
        revision: 43,
        ..next
    };
    operation.direction = SyncDirection::Upload;
    operation.candidate_digest = None;
    ledger
        .begin(operation.clone(), CloudContent::Tombstone, cloud)
        .unwrap();
    assert!(
        matches!(ledger.upload(None).unwrap(),CloudRequest::Put{expected_etag:Some(tag),bytes:None,..} if tag=="v1")
    );
    assert!(ledger.upload(Some(bytes.to_vec())).is_err());
    ledger
        .confirm(&operation, operation.baseline_local, "v2".into())
        .unwrap();
    assert_eq!(ledger.base(), CloudContent::Tombstone);
}

#[test]
fn retry_uses_the_same_business_key_and_independent_request_ids() {
    for mode in [
        AchievementDelivery::IdempotencyKey,
        AchievementDelivery::NaturallyIdempotent,
    ] {
        let (mut host, sdk, mut queue) = fixture(1);
        let mut out = pending(mode);
        let mut previous = None;
        for attempt in 1..=3 {
            let plan = out.prepare(attempt, CapabilityStatus::Available);
            let command = out
                .committed(&plan, attempt, StorageDurability::Strict)
                .unwrap()
                .unwrap();
            if attempt < 3 {
                sdk.inject(DropCallbackAfterCommit)
            }
            let id = queue.try_push("store", 0, command).unwrap();
            assert_ne!(previous.as_ref(), Some(&id));
            host.dispatch_commands(&mut queue, 1);
            pump(&mut host);
            if attempt < 3 {
                assert!(host.expire(&id));
                out.complete(&key(), None).unwrap();
            } else {
                out.complete(&key(), Some(true)).unwrap();
            }
            previous = Some(id);
            assert_eq!(take(&mut host).len(), 1);
            assert_eq!(sdk.logical_unlocks(&key()), 1);
        }
        assert_eq!(sdk.physical_attempts(), 3);
        assert_eq!(out.entries()[0].logical_unlocks, 1);
    }
}

#[test]
fn outbox_rejects_stale_receipts_and_invalid_restored_identity() {
    let mut out = pending(AchievementDelivery::Unverifiable);
    let commit = out.prepare(1, CapabilityStatus::Available);
    let mut snapshot = commit.snapshot().clone();
    assert!(AchievementOutbox::restore("store", "other", snapshot.clone()).is_err());
    snapshot.entries.push(snapshot.entries[0].clone());
    assert!(AchievementOutbox::restore("store", "player", snapshot).is_err());
    let other = out.prepare(2, CapabilityStatus::Available);
    assert_eq!(other.try_snapshot(), Err(OutboxError::Busy));
    let mut foreign = pending(AchievementDelivery::Unverifiable);
    let foreign_commit = foreign.prepare(1, CapabilityStatus::Available);
    assert_eq!(
        out.committed(&foreign_commit, 1, StorageDurability::Strict)
            .err(),
        Some(OutboxError::StaleReceipt)
    );
    assert_eq!(
        out.committed(&commit, 2, StorageDurability::Strict).err(),
        Some(OutboxError::StaleReceipt)
    );
    assert!(matches!(
        foreign.prepare(2, CapabilityStatus::Available),
        OutboxCommit::Busy
    ));
    assert!(matches!(foreign.recover_writer(1), Err(OutboxError::Busy)));
    assert_eq!(
        out.committed(foreign_commit, 1, StorageDurability::Strict)
            .err(),
        Some(OutboxError::StaleReceipt)
    );
    let recovered = foreign.recover_writer(1).unwrap();
    foreign.cancel(recovered).unwrap();
    assert!(matches!(
        out.prepare(2, CapabilityStatus::Available),
        OutboxCommit::Busy
    ));
    out.committed(&commit, 1, StorageDurability::Strict)
        .unwrap();
}

#[test]
fn full_queue_retains_critical_cloud_results_under_invite_flood() {
    let (mut host, sdk, mut q) = fixture(1);
    sdk.inject(OverlayOpened);
    pump(&mut host);
    let id = q
        .try_push(
            "store",
            0,
            PlatformCommand::Cloud(CloudRequest::Put {
                slot: "s".into(),
                bytes: Some(vec![1]),
                expected_etag: None,
            }),
        )
        .unwrap();
    for _ in 0..64 {
        sdk.inject(InviteReceived(JoinRequest {
            provider: "store".into(),
            lobby: "l".into(),
            join_descriptor: vec![1],
        }))
    }
    host.dispatch_commands(&mut q, 1);
    sdk.inject(OverlayClosed);
    pump(&mut host);
    assert!(!host.ingress().overlays.active());
    assert!(
        matches!(&take(&mut host)[..],[PlatformEvent::Completed(actual,Ok(PlatformResponse::Cloud{etag:Some(_),..}))] if *actual==id)
    );
    for _ in 0..64 {
        pump(&mut host);
        assert!(matches!(
            &take(&mut host)[..],
            [PlatformEvent::JoinRequested(_)]
        ))
    }
}

#[test]
fn single_event_polls_progress_under_blocked_invites() {
    let (mut host, sdk, mut q) = fixture(1);
    sdk.inject(OverlayOpened);
    pump(&mut host);
    for i in 0..64 {
        sdk.inject(InviteReceived(JoinRequest {
            provider: "store".into(),
            lobby: i.to_string(),
            join_descriptor: vec![1],
        }));
    }
    let id = q
        .try_push("store", 0, PlatformCommand::Unlock(key()))
        .unwrap();
    host.dispatch_commands(&mut q, 1);
    sdk.inject(OverlayClosed);
    let poll = |host: &mut PlatformHost| {
        host.pump_with_clock(
            PlatformPollBudget {
                max_events: 1,
                ..Default::default()
            },
            || Duration::ZERO,
        )
        .unwrap()
    };
    poll(&mut host);
    poll(&mut host);
    assert!(!host.ingress().overlays.active());
    assert!(
        matches!(&take(&mut host)[..],[PlatformEvent::Completed(actual,Ok(PlatformResponse::Unlocked(true)))] if *actual==id)
    );
    for i in 0..64 {
        poll(&mut host);
        assert!(
            matches!(&take(&mut host)[..],[PlatformEvent::JoinRequested(r)] if r.lobby==i.to_string())
        );
    }
}

#[test]
fn staged_invites_are_revoked_before_projection_and_drain() {
    for restage in [false, true] {
        let (mut host, sdk, mut q) = fixture(2);
        sdk.inject(InviteReceived(JoinRequest {
            provider: "store".into(),
            lobby: "l".into(),
            join_descriptor: vec![1],
        }));
        pump(&mut host);
        let mut ingress = PlatformIngress::default();
        host.stage_ingress(&mut ingress);
        assert_eq!(ingress.depth(), 1);
        q.try_push("store", 0, PlatformCommand::Refresh).unwrap();
        host.dispatch_commands(&mut q, 1);
        sdk.switch_account();
        pump(&mut host);
        if restage {
            host.stage_ingress(&mut ingress);
        } else {
            assert!(ingress.drain().next().is_none());
            host.stage_ingress(&mut ingress);
        }
        assert!(matches!(
            ingress.drain().collect::<Vec<_>>().as_slice(),
            [PlatformEvent::Completed(
                _,
                Err(PlatformError::StaleAccount)
            )]
        ));
    }
}
#[test]
fn independent_confirmations_wait_for_the_next_outbox_batch() {
    let mut out = pending(AchievementDelivery::Unverifiable);
    let first = out.prepare(1, CapabilityStatus::Available);
    let mut next = key();
    next.achievement_id = "another".into();
    out.speculate(next, 743, AchievementDelivery::Unverifiable)
        .unwrap();
    out.confirm_through(743);
    let same = out.prepare(2, CapabilityStatus::Available);
    assert_eq!(same.try_snapshot(), Err(OutboxError::Busy));
    assert_eq!(first.snapshot().entries.len(), 1);
    assert!(
        matches!(out.committed(&first,1,StorageDurability::Strict),Ok(Some(PlatformCommand::Unlock(k))) if k==key())
    );
    assert_eq!(out.entries()[0].state, AchievementState::Staged);
    assert_eq!(
        out.prepare(3, CapabilityStatus::Available)
            .snapshot()
            .entries[0]
            .state,
        AchievementState::Pending
    );
}
#[test]
fn empty_cloud_slots_never_enter_the_queue() {
    let mut q = PlatformCommands::default();
    for request in [
        CloudRequest::Get {
            slot: String::new(),
        },
        CloudRequest::Put {
            slot: String::new(),
            expected_etag: None,
            bytes: None,
        },
    ] {
        assert_eq!(
            q.try_push("store", 0, PlatformCommand::Cloud(request)),
            Err(PlatformError::InvalidCloudSlot)
        );
    }
    assert_eq!(q.depth(), 0);
}

#[test]
fn concurrent_writer_cannot_overwrite_a_later_retry() {
    let mut out = pending(AchievementDelivery::Unverifiable);
    let a = out.prepare(1, CapabilityStatus::Available);
    let b = out.prepare(2, CapabilityStatus::Available);
    assert_eq!(b.try_snapshot(), Err(OutboxError::Busy));
    assert!(
        out.committed(&a, 1, StorageDurability::Strict)
            .unwrap()
            .is_some()
    );
    out.complete(&key(), Some(false)).unwrap();
    let c = out.prepare(3, CapabilityStatus::Offline);
    let bytes = c.snapshot().encode_postcard().unwrap();
    out.committed(&c, 3, StorageDurability::Strict).unwrap();
    assert_eq!(
        out.committed(&b, 2, StorageDurability::Strict).err(),
        Some(OutboxError::Busy)
    );
    let restored = AchievementOutbox::restore(
        "store",
        "player",
        AchievementOutboxSnapshot::decode_postcard(&bytes).unwrap(),
    )
    .unwrap();
    assert_eq!(restored.entries()[0].state, AchievementState::Pending);
}

#[test]
fn account_switch_and_host_drop_revoke_without_another_poll() {
    for case in 0..3 {
        let (mut host, sdk, mut commands) = fixture(2);
        sdk.inject(InviteReceived(JoinRequest {
            provider: "store".into(),
            lobby: "l".into(),
            join_descriptor: vec![1],
        }));
        pump(&mut host);
        let mut ingress = PlatformIngress::default();
        if case == 0 {
            commands
                .try_push("store", 0, PlatformCommand::Refresh)
                .unwrap();
            host.dispatch_commands(&mut commands, 1);
            sdk.switch_account();
            host.stage_ingress(&mut ingress);
            assert!(matches!(
                ingress.drain().collect::<Vec<_>>().as_slice(),
                [PlatformEvent::Completed(
                    _,
                    Err(PlatformError::StaleAccount)
                )]
            ));
        } else {
            host.stage_ingress(&mut ingress);
            assert_eq!(ingress.depth(), 1);
            if case == 1 {
                sdk.switch_account();
            } else {
                drop(host);
                fixture(2).0.stage_ingress(&mut ingress);
            }
            assert!(ingress.drain().next().is_none());
        }
    }
}

#[test]
fn clock_change_during_validation_replaces_all_account_state() {
    #[derive(Default)]
    struct Changing(AccountClock, std::cell::Cell<bool>);
    impl PlatformAdapter for Changing {
        fn provider(&self) -> String {
            "store".into()
        }
        fn account_clock(&self) -> AccountClock {
            self.0.clone()
        }
        fn capabilities(&self) -> PlatformCapabilities {
            if self.1.replace(false) {
                self.0.switch(|_| {});
                return PlatformCapabilities {
                    identity: CapabilityStatus::Available,
                    ..Default::default()
                };
            }
            Default::default()
        }
    }
    impl PlatformEventSource for Changing {
        fn poll(
            &mut self,
            _: PlatformPollBudget,
            sink: &mut PlatformEventSink<'_>,
        ) -> Result<(), PlatformError> {
            let g = self.account_generation();
            self.1.set(g == 0);
            sink.overlay(g, "player".into(), true)?;
            sink.join(
                g,
                JoinRequest {
                    provider: self.provider(),
                    lobby: "room".into(),
                    join_descriptor: vec![1],
                },
            )
        }
    }
    let mut host = PlatformHost::default();
    host.register(Box::<Changing>::default()).unwrap();
    pump(&mut host);
    assert_eq!(host.capabilities().get("store").account_generation, 1);
    assert!(!host.ingress().overlays.active());
    assert!(take(&mut host).is_empty());
    pump(&mut host);
    assert!(
        matches!(take(&mut host).as_slice(),[PlatformEvent::JoinRequested(join)] if join.is_current() && join.account_generation==1)
    );
}

#[test]
fn projected_completion_revoked_even_without_another_projection() {
    for project in [false, true] {
        let (mut host, sdk, mut q) = fixture(4);
        let id = q.try_push("store", 0, PlatformCommand::Refresh).unwrap();
        host.dispatch_commands(&mut q, 1);
        pump(&mut host);
        let mut ingress = PlatformIngress::default();
        host.stage_ingress(&mut ingress);
        assert_eq!(ingress.depth(), 1);
        sdk.switch_account();
        if project {
            pump(&mut host);
            host.stage_ingress(&mut ingress);
        }
        assert!(
            matches!(ingress.drain().next(),Some(PlatformEvent::Completed(actual,Err(PlatformError::StaleAccount))) if actual==id)
        );
    }
}
#[test]
fn dispatch_binds_after_service_lookup() {
    struct Switching(MockPlatformAdapter, bool);
    impl PlatformEventSource for Switching {
        fn poll(
            &mut self,
            _: PlatformPollBudget,
            _: &mut PlatformEventSink<'_>,
        ) -> Result<(), PlatformError> {
            Ok(())
        }
    }
    impl PlatformAdapter for Switching {
        fn provider(&self) -> String {
            "store".into()
        }
        fn account_clock(&self) -> AccountClock {
            self.0.account_clock()
        }
        fn capabilities(&self) -> PlatformCapabilities {
            if self.1 {
                self.0.switch_account();
            }
            PlatformCapabilities {
                achievements: CapabilityStatus::Available,
                ..Default::default()
            }
        }
        fn achievements(&mut self) -> Option<&mut dyn AchievementService> {
            if !self.1 {
                self.0.switch_account();
            }
            Some(&mut self.0)
        }
    }
    for switch_in_capabilities in [false, true] {
        let mut adapter = Switching(MockPlatformAdapter::new("store"), switch_in_capabilities);
        let command = PlatformCommand::Unlock(key());
        let id = PlatformCommands::default()
            .try_push("store", 0, command.clone())
            .unwrap();
        assert_eq!(
            command.dispatch(id, &mut adapter),
            Err(PlatformError::StaleAccount)
        );
        assert_eq!(adapter.0.physical_attempts(), 0);
        assert_eq!(adapter.0.logical_unlocks(&key()), 0);
    }
}

mod contracts;
mod transitions;
