use super::*;
use std::sync::{
    Arc, Barrier,
    atomic::{AtomicBool, Ordering},
};

fn invite(lobby: &str) -> JoinRequest {
    JoinRequest {
        provider: "store".into(),
        lobby: lobby.into(),
        join_descriptor: vec![1],
    }
}

struct Provider {
    sdk: MockPlatformAdapter,
    inconsistent: Arc<AtomicBool>,
    switch_on_poll: bool,
}
impl Provider {
    fn new(sdk: MockPlatformAdapter) -> Self {
        Self {
            sdk,
            inconsistent: Arc::default(),
            switch_on_poll: false,
        }
    }
}
impl PlatformAdapter for Provider {
    fn provider(&self) -> String {
        self.sdk.provider()
    }
    fn account_clock(&self) -> AccountClock {
        self.sdk.account_clock()
    }
    fn capabilities(&self) -> PlatformCapabilities {
        PlatformCapabilities {
            achievements: CapabilityStatus::Available,
            cloud: if self.inconsistent.load(Ordering::Acquire) {
                CapabilityStatus::Available
            } else {
                CapabilityStatus::Unavailable
            },
            ..Default::default()
        }
    }
    fn achievements(&mut self) -> Option<&mut dyn AchievementService> {
        Some(&mut self.sdk)
    }
}
impl PlatformEventSource for Provider {
    fn poll(
        &mut self,
        budget: PlatformPollBudget,
        sink: &mut PlatformEventSink<'_>,
    ) -> Result<(), PlatformError> {
        if std::mem::take(&mut self.switch_on_poll) {
            self.sdk.inject(InviteReceived(invite("old")));
            self.sdk.switch_account();
            self.sdk.inject(InviteReceived(invite("new")));
            self.sdk.inject(OverlayOpened);
        }
        self.sdk.poll(budget, sink)
    }
}

#[test]
fn paused_install_revokes_projected_credentials_even_if_it_unwinds() {
    for unwind in [false, true] {
        let (mut host, sdk, mut commands) = fixture(4);
        let mut provider = Provider::new(sdk.clone());
        sdk.inject(InviteReceived(invite("old")));
        pump(&mut host);
        let PlatformEvent::JoinRequested(join) = take(&mut host).pop().unwrap() else {
            panic!()
        };
        sdk.inject(InviteReceived(invite("also old")));
        commands
            .try_push("store", 0, PlatformCommand::Refresh)
            .unwrap();
        host.dispatch_commands(&mut commands, 1);
        pump(&mut host);
        let mut ingress = PlatformIngress::default();
        host.stage_ingress(&mut ingress);
        let clock = sdk.account_clock();
        let installed = Barrier::new(2);
        let release = Barrier::new(2);
        let changed = provider.inconsistent.clone();
        std::thread::scope(|scope| {
            let thread = scope.spawn(|| {
                clock.switch(|_| {
                    changed.store(true, Ordering::Release);
                    installed.wait();
                    release.wait();
                    assert!(!unwind, "interrupted installation");
                })
            });
            installed.wait();
            let generation = clock.generation();
            let current = join.is_current();
            let events: Vec<_> = ingress.drain().collect();
            let validation = adapter::validate(&mut provider);
            release.wait();
            assert_eq!(thread.join().is_err(), unwind);
            assert_eq!(generation, 0);
            assert!(!current);
            assert!(matches!(
                &events[..],
                [PlatformEvent::Completed(
                    _,
                    Err(PlatformError::StaleAccount)
                )]
            ));
            assert_eq!(validation, Err(PlatformError::StaleAccount));
        });
        assert!(!join.is_current());
        changed.store(false, Ordering::Release);
        if unwind {
            assert_eq!(
                adapter::validate(&mut provider),
                Err(PlatformError::InvalidAdapter)
            );
        } else {
            assert_eq!(
                adapter::validate(&mut provider).unwrap().account_generation,
                1
            );
        }
    }
}

#[test]
fn switch_during_poll_retries_new_invite_and_overlay_once() {
    let mut host = PlatformHost::new(4);
    let mut provider = Provider::new(MockPlatformAdapter::new("store"));
    provider.switch_on_poll = true;
    host.register(Box::new(provider)).unwrap();
    pump(&mut host);
    assert!(take(&mut host).is_empty());
    assert!(!host.ingress().overlays.active());
    pump(&mut host);
    assert!(
        matches!(&take(&mut host)[..], [PlatformEvent::JoinRequested(join)] if join.is_current() && join.account_generation == 1 && join.lobby == "new")
    );
    assert_eq!(
        host.ingress().overlays.owners().collect::<Vec<_>>(),
        [("store", "player", 1)]
    );
    pump(&mut host);
    assert!(take(&mut host).is_empty());
    assert_eq!(host.ingress().overlays.sequence, 1);
    assert_eq!(host.stats().stale_callbacks, 1);
}

#[test]
fn staging_a_new_generation_requires_fresh_validation_before_dispatch() {
    let mut host = PlatformHost::new(4);
    let sdk = MockPlatformAdapter::new("store");
    let provider = Provider::new(sdk.clone());
    let inconsistent = provider.inconsistent.clone();
    host.register(Box::new(provider)).unwrap();
    sdk.switch_account();
    inconsistent.store(true, Ordering::Release);
    let mut commands = PlatformCommands::default();
    let mut assert_revoked = |host: &mut PlatformHost| {
        host.stage_ingress(&mut PlatformIngress::default());
        commands
            .try_push("store", 1, PlatformCommand::Unlock(key()))
            .unwrap();
        host.dispatch_commands(&mut commands, 1);
        assert_eq!(sdk.physical_attempts(), 0);
        assert!(host.capabilities().providers().next().is_none());
        assert!(matches!(
            &take(host)[..],
            [PlatformEvent::Completed(
                _,
                Err(PlatformError::InvalidAdapter)
            )]
        ));
    };
    assert_revoked(&mut host);
    assert_eq!(
        host.pump_with_clock(Default::default(), || Duration::ZERO),
        Err(PlatformError::InvalidAdapter)
    );
    assert_revoked(&mut host);
    inconsistent.store(false, Ordering::Release);
    assert_revoked(&mut host);
    pump(&mut host);
    commands
        .try_push("store", 1, PlatformCommand::Unlock(key()))
        .unwrap();
    host.dispatch_commands(&mut commands, 1);
    assert_eq!(sdk.physical_attempts(), 1);
}

#[test]
fn sustained_completions_share_single_event_polls_with_invites() {
    let (mut host, sdk, mut commands) = fixture(16);
    sdk.inject(InviteReceived(invite("room")));
    let mut joins = 0;
    for _ in 0..6 {
        commands
            .try_push("store", 0, PlatformCommand::Refresh)
            .unwrap();
        host.dispatch_commands(&mut commands, 1);
        host.pump_with_clock(
            PlatformPollBudget {
                max_events: 1,
                ..Default::default()
            },
            || Duration::ZERO,
        )
        .unwrap();
        let events = take(&mut host);
        assert_eq!(events.len(), 1);
        joins += usize::from(matches!(events[0], PlatformEvent::JoinRequested(_)));
    }
    assert_eq!(joins, 1);
}
