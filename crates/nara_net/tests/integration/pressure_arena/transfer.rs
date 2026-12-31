use super::{build, duel, fixture::*};
use nara_net::{
    participant::AuthorityDomain, portable::PortableState, reelback_core::*,
    rollback::PortableSetup, sync_test::SyncLog,
};
fn portable() -> Sim {
    let mut sim = Sim::new(build()).unwrap();
    sim.inner
        .enable_portable(PortableSetup {
            manifest: duel::manifest(),
            state: PortableState {
                match_id: SEED,
                domain: AuthorityDomain::ArenaCommitted,
                delivered_through: 0,
                anchor: CheckpointAnchor {
                    basis: ChecksumBasis::new(SEED, BeforeFrame(0)),
                    running_prefix: [0; 32],
                },
                rng: [1; 4],
                identities: vec![],
            },
            limits: Default::default(),
            factory: Box::new(|_| Ok(build())),
        })
        .unwrap();
    sim
}
pub fn checkpoint() -> Vec<u8> {
    let mut sim = portable();
    for i in 0..120 {
        sim.step_standalone(BeforeFrame(i), &script(i)).unwrap();
    }
    let mut bytes = vec![];
    assert_eq!(
        sim.inner.encode_checkpoint(&mut bytes).unwrap(),
        BeforeFrame(sim.origin + 120)
    );
    bytes
}
pub fn catch_up(log: &SyncLog, bytes: &[u8]) {
    let mut join = portable();
    assert_eq!(
        join.inner.decode_checkpoint(bytes).unwrap(),
        BeforeFrame(join.origin + 120)
    );
    for tick in 120..=TICKS {
        if tick > 120 {
            join.step_standalone(BeforeFrame(tick - 1), &script(tick - 1))
                .unwrap();
        }
        assert_eq!(
            join.state_digest().unwrap(),
            log.samples[tick as usize - 1].1,
            "late join tick {tick}"
        );
    }
}
