use super::{fixture::*, rollback_achievement};
use nara_app::{SessionPauseMode, tasks::block_on};
use nara_platform::{mock::MockFault, *};
use nara_save::{manager::*, *};
use nara_test_support::{nara_platform, nara_save};

#[derive(Debug, PartialEq)]
struct Export {
    revision: SaveRevision,
    digest: [u8; 32],
    bytes: Vec<u8>,
    value: Progress,
}
impl Export {
    fn local_revision(&self) -> LocalRevision {
        LocalRevision {
            incarnation: self.revision.incarnation,
            revision: self.revision.revision,
        }
    }
}
fn export(game: &Game) -> Export {
    let VerifiedExport::Snapshot {
        revision,
        content_digest,
        bytes,
        value,
        source,
    } = block_on(
        game.store()
            .export_verified_async::<Progress>(&SaveSlotKey::new(SLOT).unwrap()),
    )
    .unwrap()
    else {
        panic!("no local save")
    };
    assert_eq!(source, SaveRecoverySource::Primary);
    assert_eq!(&bytes[..6], b"NSAV\x01\0");
    assert_eq!(content_digest, *blake3::hash(&bytes).as_bytes());
    Export {
        revision,
        digest: content_digest,
        bytes,
        value,
    }
}
fn put(
    game: &mut Game,
    expected_etag: Option<String>,
    bytes: Vec<u8>,
) -> Result<String, PlatformError> {
    let response = game.request(PlatformCommand::Cloud(CloudRequest::Put {
        slot: SLOT.into(),
        expected_etag,
        bytes: Some(bytes),
    }))?;
    let PlatformResponse::Cloud {
        etag: Some(etag), ..
    } = response
    else {
        panic!("missing version")
    };
    Ok(etag)
}
fn get(game: &mut Game) -> (String, Vec<u8>) {
    let response = game
        .request(PlatformCommand::Cloud(CloudRequest::Get {
            slot: SLOT.into(),
        }))
        .unwrap();
    let PlatformResponse::Cloud {
        etag: Some(etag),
        bytes: Some(bytes),
    } = response
    else {
        panic!("missing cloud save")
    };
    (etag, bytes)
}
fn import(expected: SaveRevision, bytes: Vec<u8>, id: u128) -> ManagedImportRequest {
    ManagedImportRequest {
        expected_revision: Some(expected),
        operation_id: SaveOperationId(id),
        bytes,
        policy: ManagedImportPolicy::RequireUnchanged,
    }
}
struct MergeStars;
impl CloudConflictResolver<Progress> for MergeStars {
    fn merge(
        &self,
        base: &Progress,
        local: &Progress,
        remote: &Progress,
    ) -> Result<Progress, CloudMergeError> {
        if remote.outbox != base.outbox || remote.note != base.note {
            return Err(CloudMergeError);
        }
        let delta = remote
            .stars
            .checked_sub(base.stars)
            .ok_or(CloudMergeError)?;
        Ok(Progress {
            stars: local.stars.checked_add(delta).ok_or(CloudMergeError)?,
            ..local.clone()
        })
    }
}

pub fn resolve(game: &mut Game) {
    let mut ownership = CloudOwnershipRegistry::default();
    let path = game.directory.path();
    ownership
        .claim(path, SLOT, CloudSyncOwnership::NaraManaged, true)
        .unwrap();
    assert!(
        ownership
            .claim(path, SLOT, CloudSyncOwnership::ProviderAutoCloud, false)
            .is_err()
    );
    let base = export(game);
    let mut ledger = CloudSyncLedger {
        slot_id: SLOT.into(),
        ..Default::default()
    };
    let initial = CloudSyncOperation {
        operation_id: "initial-victory".into(),
        direction: SyncDirection::Upload,
        baseline_local: base.local_revision(),
        baseline_cloud: None,
        candidate_digest: Some(blake3::Hash::from(base.digest).to_hex().to_string()),
        provider_id: STORE.into(),
        account_generation: 0,
    };
    ledger
        .begin(
            initial.clone(),
            CloudContent::Verified(base.digest),
            CloudContent::Absent,
        )
        .unwrap();
    game.store().save("sync-ledger", &ledger).unwrap();
    let mut ledger = game.store().load::<CloudSyncLedger>("sync-ledger").unwrap();
    let upload = ledger.upload(Some(base.bytes.clone())).unwrap();
    let PlatformResponse::Cloud {
        etag: Some(version),
        ..
    } = game.request(PlatformCommand::Cloud(upload)).unwrap()
    else {
        panic!("missing initial etag")
    };
    ledger
        .confirm(&initial, base.local_revision(), version.clone())
        .unwrap();
    assert_eq!(ledger.base(), CloudContent::Verified(base.digest));
    let mut stale = game.slot();
    let mut local = game.slot();
    let mut progress = base.value.clone();
    progress.stars += 2;
    local.checkpoint_blocking(progress).unwrap();
    let before = export(game);
    let mut peer = base.value.clone();
    peer.stars += 4;
    let remote_bytes = SaveStore::<FileSaveBackend>::encode_snapshot(&peer).unwrap();
    let new_version = put(game, Some(version.clone()), remote_bytes.clone()).unwrap();
    assert_eq!(
        put(game, Some(version), before.bytes.clone()),
        Err(PlatformError::Conflict)
    );
    let base_content = ledger.base();
    let local_content = CloudContent::Verified(before.digest);
    let (_, bytes) = get(game);
    let remote = decode_typed_snapshot::<Progress>(&bytes).unwrap();
    assert_eq!(remote, peer);
    let remote_content = CloudContent::verified(&bytes);
    for skew_ms in [0, 86_400_000, 31_536_000_000] {
        game.sdk.advance(skew_ms);
        let (etag, data) = get(game);
        assert_eq!(etag, new_version);
        assert_eq!(data, remote_bytes);
        assert_eq!(
            ledger.decide(
                before.local_revision(),
                local_content,
                CloudContent::verified(&data)
            ),
            SyncDecision::Conflict
        );
    }
    game.sdk.inject(MockFault::CorruptCloudPayload);
    let (_, corrupt) = get(game);
    assert!(decode_typed_snapshot::<Progress>(&corrupt).is_err());
    assert_eq!(
        reconcile(base_content, local_content, CloudContent::Corrupted),
        SyncDecision::Quarantined
    );
    local
        .try_import_verified(import(before.revision, corrupt, 101))
        .unwrap();
    assert!(local.flush_blocking().is_err());
    assert_eq!(export(game), before);
    assert_eq!(get(game).1, remote_bytes);
    let merged = CloudConflict {
        base: Some(base.value),
        local: before.value.clone(),
        cloud: remote,
    }
    .resolve(&MergeStars)
    .unwrap();
    assert_eq!(merged.stars, 7);
    let candidate = SaveStore::<FileSaveBackend>::encode_snapshot(&merged).unwrap();
    stale
        .try_import_verified(import(base.revision, candidate.clone(), 102))
        .unwrap();
    assert!(matches!(
        stale.flush_blocking(),
        Err(SaveError::Conflict { .. })
    ));
    assert_eq!(export(game), before);
    local
        .try_import_verified(import(before.revision, candidate, 103))
        .unwrap();
    local.flush_blocking().unwrap();
    let after = export(game);
    assert_eq!(after.value, merged);
    assert_ne!(after.revision, before.revision);
    put(game, Some(new_version), after.bytes.clone()).unwrap();
    let (_, synced) = get(game);
    assert_eq!(decode_typed_snapshot::<Progress>(&synced).unwrap(), merged);
    assert_eq!(
        reconcile(
            remote_content,
            CloudContent::Verified(after.digest),
            CloudContent::verified(&synced)
        ),
        SyncDecision::InSync
    );
}

#[test]
fn conflicting_cloud_versions_survive_corruption_and_stale_cas() {
    let mut game = Game::new(SessionPauseMode::SinglePlayer);
    rollback_achievement::offline_victory(&mut game);
    game.sdk.inject(MockFault::Online);
    game.pump();
    resolve(&mut game);
}
