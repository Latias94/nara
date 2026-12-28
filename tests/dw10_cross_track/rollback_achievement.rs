use super::fixture::*;
use nara_app::{PreparedBatchError, SessionPauseMode};
use nara_platform::{mock::MockFault, *};
use nara_reflect::Schema;
use nara_save::{SaveDurability, SaveOperationId, SaveSlotKey};
use nara_test_support::{nara_platform, nara_save};

fn key() -> AchievementKey {
    AchievementKey {
        profile_id: PROFILE.into(),
        achievement_id: "boss-victory".into(),
        authoritative_event_id: "arena7:742".into(),
    }
}

fn persist(game: &mut Game, operation: u128) -> Option<PlatformCommand> {
    let plan = game.outbox.prepare(operation, game.capability());
    let progress = Progress {
        stars: 1,
        outbox: plan.snapshot().encode_postcard().unwrap(),
        note: "secret-save-marker".into(),
    };
    let receipt = game
        .store()
        .commit(
            &SaveSlotKey::new(SLOT).unwrap(),
            game.slot().observed_revision(),
            SaveOperationId(operation),
            &progress,
        )
        .unwrap();
    let reopened = game.slot();
    assert_eq!(reopened.observed_revision(), Some(receipt.revision));
    assert_eq!(reopened.snapshot(), Some(&progress));
    let durability = match receipt.durability {
        SaveDurability::Strict => StorageDurability::Strict,
        SaveDurability::Relaxed => StorageDurability::Relaxed,
        SaveDurability::Unknown => {
            // Windows can't certify directory fsync. Exercise the rejection before
            // simulating a provider's relaxed persistence ACK after verified reopen.
            let unverified = game.outbox.prepare(operation, game.capability());
            assert_eq!(
                game.outbox
                    .committed(
                        unverified,
                        receipt.operation_id.0,
                        StorageDurability::Unknown
                    )
                    .err(),
                Some(OutboxError::NotDurable)
            );
            StorageDurability::Relaxed
        }
        SaveDurability::Volatile => panic!("ephemeral save cannot release an unlock"),
    };
    game.outbox
        .committed(plan, receipt.operation_id.0, durability)
        .unwrap()
}

fn victory(game: &mut Game) {
    game.runtime.drive(STEP * 4).unwrap();
    assert_eq!(game.tick(), 742);
    game.effects
        .enqueue(game.tick(), key(), AchievementDelivery::QueryableUnlock);
    assert_eq!(game.effects.pending_count(), 1);
    assert_eq!(game.sdk.physical_attempts(), 0);
}

pub fn offline_victory(game: &mut Game) {
    let checkpoint = game.runtime.capture_fixed_timeline().unwrap();
    victory(game);
    let first = *game.telemetry().steps.last().unwrap();
    super::telemetry::submit_victory(game, first.frame_key);
    let obsolete = game.effects.prepare_through(742, 1).unwrap();
    game.runtime.restore_fixed_timeline(&checkpoint).unwrap();
    assert_eq!(game.tick(), 738);
    game.effects.rollback_from(game.tick() + 1);
    assert_eq!(game.effects.pending_count(), 0);
    assert_eq!(game.sdk.logical_unlocks(&key()), 0);
    victory(game);
    let replay = *game.telemetry().steps.last().unwrap();
    assert_eq!(
        (
            first.sim_tick,
            first.attempt,
            replay.sim_tick,
            replay.attempt
        ),
        (742, 0, 742, 1)
    );
    assert_ne!(first.frame_key, replay.frame_key);
    assert_eq!(
        game.effects.commit_prepared(obsolete.token),
        Err(PreparedBatchError::InvalidatedByRollback)
    );
    let authoritative = game.effects.prepare_through(742, 1).unwrap();
    let [record] = authoritative.records.as_slice() else {
        panic!("expected a single victory")
    };
    assert_eq!(record.key, obsolete.records[0].key);
    assert!(
        game.outbox
            .speculate(record.key.clone(), record.tick, record.payload)
            .unwrap()
    );
    game.outbox.confirm_through(742);
    game.sdk.inject(MockFault::Offline);
    game.pump();
    assert_eq!(game.capability(), CapabilityStatus::Offline);
    assert!(persist(game, 1).is_none());
    assert_eq!(
        game.effects.commit_prepared(authoritative.token).unwrap(),
        authoritative.records
    );
    assert!(game.effects.was_delivered(&key()));
    assert_eq!(game.outbox.entries()[0].state, AchievementState::Pending);
    assert_eq!(game.sdk.physical_attempts(), 0);
}

fn restart(game: &mut Game) {
    let progress = game.store().load::<Progress>(SLOT).unwrap();
    let snapshot = AchievementOutboxSnapshot::decode_postcard(&progress.outbox).unwrap();
    game.outbox = AchievementOutbox::restore(STORE, PROFILE, snapshot).unwrap();
    game.platform = PlatformHost::new(8);
    game.platform.register(Box::new(game.sdk.clone())).unwrap();
    game.commands = PlatformCommands::new(8);
}

pub fn reconnect(game: &mut Game) {
    restart(game);
    assert_eq!(game.outbox.entries()[0].state, AchievementState::Pending);
    game.sdk.inject(MockFault::Online);
    game.pump();
    let unlock = persist(game, 2).unwrap();
    game.sdk.inject(MockFault::DropCallbackAfterCommit);
    let id = game.dispatch(unlock);
    assert_eq!(game.pump().depth(), 0);
    assert!(game.platform.expire(&id));
    assert_eq!(game.sdk.logical_unlocks(&key()), 1);
    restart(game);
    assert_eq!(
        game.outbox.entries()[0].state,
        AchievementState::VerifyRemote
    );
    game.sdk.inject(MockFault::DuplicateCallback(100));
    let response = game.request(PlatformCommand::Query(key())).unwrap();
    let PlatformResponse::Unlocked(unlocked) = response else {
        panic!("unexpected query result")
    };
    game.outbox.complete(&key(), Some(unlocked)).unwrap();
    assert_eq!(game.pump().depth(), 0);
    assert_eq!(game.platform.stats().duplicate_callbacks, 100);
    assert!(persist(game, 3).is_none());
    restart(game);
    let [entry] = game.outbox.entries() else {
        panic!("wrong outbox length")
    };
    assert_eq!(entry.state, AchievementState::Acknowledged);
    assert_eq!(entry.logical_unlocks, 1);
    assert_eq!(game.sdk.physical_attempts(), 1);
    assert_eq!(game.sdk.logical_unlocks(&key()), 1);
}

#[test]
fn rolled_back_batch_cannot_ack_replayed_victory() {
    let mut game = Game::new(SessionPauseMode::SinglePlayer);
    offline_victory(&mut game);
    reconnect(&mut game);
}

#[test]
fn speculative_replays_never_repeat_a_settled_unlock() {
    // Each seed has one authoritative victory and a different pattern of
    // predictions, rewinds and late duplicates over a 10,000-tick match.
    for seed in 1..=100_u64 {
        let mut state = seed;
        let mut game = Game::new(SessionPauseMode::MultiplayerKeepSim);
        let event = key();
        let mut settled = false;
        let winner = 500 + seed * 83;
        for tick in 1..=10_000 {
            state = state.wrapping_mul(6364136223846793005).wrapping_add(1);
            if tick == winner || state >> 60 == 0 {
                game.effects
                    .enqueue(tick, event.clone(), AchievementDelivery::QueryableUnlock);
                if tick != winner {
                    game.effects
                        .rollback_from(tick.saturating_sub((state >> 32) % 8));
                }
            }
            if game.effects.pending_count() != 0 {
                let batch = game.effects.prepare_through(tick, 1).unwrap();
                let [effect] = batch.records.as_slice() else {
                    panic!("unexpected batch size")
                };
                assert_eq!(effect.tick, winner);
                assert!(!settled);
                assert!(
                    game.outbox
                        .speculate(effect.key.clone(), effect.tick, effect.payload)
                        .unwrap()
                );
                game.outbox.confirm_through(tick);
                assert!(persist(&mut game, 1).is_none());
                game.effects.commit_prepared(batch.token).unwrap();
                let command = persist(&mut game, 2).unwrap();
                let response = game.request(command).unwrap();
                assert!(matches!(response, PlatformResponse::Unlocked(true)));
                game.outbox.complete(&event, Some(true)).unwrap();
                settled = true;
            }
        }
        assert!(settled);
        assert_eq!(game.effects.delivery_sequence(), 1);
        assert_eq!(game.sdk.physical_attempts(), 1);
        assert_eq!(game.sdk.logical_unlocks(&event), 1);
    }
}
