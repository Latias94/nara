//! Deterministic SDK model. Keep a cloned handle to inject faults while the host owns the adapter.
use crate::*;
use std::{
    cell::RefCell,
    collections::{BTreeMap, BTreeSet},
    rc::Rc,
};
#[derive(Clone)]
pub enum MockFault {
    Offline,
    Online,
    DelayMs(u64),
    DuplicateCallback(u32),
    DropCallbackAfterCommit,
    CorruptCloudPayload,
    ConcurrentCloudEdit,
    StaleAccountCallback,
    OverlayOpened,
    OverlayClosed,
    InviteReceived(JoinRequest),
    PermissionDenied,
    RateLimited,
}
#[derive(Clone)]
enum Callback {
    Complete(PlatformRequestId, Result<PlatformResponse, PlatformError>),
    Overlay(u64, bool),
}
type RemoteObject = (u64, Option<Vec<u8>>);

#[derive(Default)]
struct State {
    now: u64,
    sequence: u64,
    generation: u64,
    status: CapabilityStatus,
    events: BTreeMap<(u64, u64), Callback>,
    invites: BTreeMap<(u64, u64), (u64, JoinRequest)>,
    delay: u64,
    duplicates: u32,
    drop_next: bool,
    corrupt: bool,
    edit: bool,
    stale: bool,
    unlocks: BTreeSet<AchievementKey>,
    attempts: u64,
    cloud: BTreeMap<(u64, String), RemoteObject>,
    presence: BTreeMap<String, String>,
}
impl State {
    fn schedule(&mut self, event: Callback) {
        self.sequence += 1;
        self.events
            .insert((self.now.saturating_add(self.delay), self.sequence), event);
    }
    fn reply(
        &mut self,
        mut id: PlatformRequestId,
        result: Result<PlatformResponse, PlatformError>,
    ) {
        let duplicates = std::mem::take(&mut self.duplicates);
        if std::mem::take(&mut self.stale) {
            id.account_generation = id.account_generation.wrapping_sub(1)
        }
        if !std::mem::take(&mut self.drop_next) {
            for _ in 0..=duplicates {
                self.schedule(Callback::Complete(id.clone(), result.clone()))
            }
        }
    }
}
#[derive(Clone)]
pub struct MockPlatformAdapter {
    provider: String,
    state: Rc<RefCell<State>>,
    clock: std::sync::Arc<std::sync::atomic::AtomicU64>,
}
impl MockPlatformAdapter {
    pub fn new(provider: impl Into<String>) -> Self {
        Self {
            provider: provider.into(),
            clock: Default::default(),
            state: Rc::new(RefCell::new(State {
                status: CapabilityStatus::Available,
                ..Default::default()
            })),
        }
    }
    pub fn advance(&self, ms: u64) {
        let mut s = self.state.borrow_mut();
        s.now = s.now.saturating_add(ms)
    }
    pub fn switch_account(&self) {
        let mut s = self.state.borrow_mut();
        s.generation += 1;
        self.clock
            .store(s.generation, std::sync::atomic::Ordering::Release);
        s.presence.clear()
    }
    pub fn physical_attempts(&self) -> u64 {
        self.state.borrow().attempts
    }
    pub fn logical_unlocks(&self, key: &AchievementKey) -> u64 {
        u64::from(self.state.borrow().unlocks.contains(key))
    }
    pub fn latest_presence(&self, user: &str) -> Option<String> {
        self.state.borrow().presence.get(user).cloned()
    }
    pub fn inject(&self, fault: MockFault) {
        use MockFault::*;
        let mut s = self.state.borrow_mut();
        let g = s.generation;
        match fault {
            Offline => s.status = CapabilityStatus::Offline,
            Online => s.status = CapabilityStatus::Available,
            PermissionDenied => s.status = CapabilityStatus::PermissionDenied,
            RateLimited => s.status = CapabilityStatus::TemporarilyUnavailable,
            DelayMs(ms) => s.delay = ms,
            DuplicateCallback(n) => s.duplicates = n,
            DropCallbackAfterCommit => s.drop_next = true,
            CorruptCloudPayload => s.corrupt = true,
            ConcurrentCloudEdit => s.edit = true,
            StaleAccountCallback => s.stale = true,
            OverlayOpened => s.schedule(Callback::Overlay(g, true)),
            OverlayClosed => s.schedule(Callback::Overlay(g, false)),
            InviteReceived(r) => {
                s.sequence += 1;
                let index = (s.now.saturating_add(s.delay), s.sequence);
                s.invites.insert(index, (g, r));
            }
        }
    }
}
impl PlatformEventSource for MockPlatformAdapter {
    fn poll(
        &mut self,
        _: PlatformPollBudget,
        sink: &mut PlatformEventSink<'_>,
    ) -> Result<(), PlatformError> {
        let mut state = self.state.borrow_mut();
        // Preserve due order within each queue without charging blocked invites.
        while sink.remaining() > 0
            && state
                .events
                .first_key_value()
                .is_some_and(|((due, _), _)| *due <= state.now)
        {
            match state.events.pop_first().expect("due callback").1 {
                Callback::Complete(id, r) => sink.complete(id, r)?,
                Callback::Overlay(g, open) => sink.overlay(g, "player".into(), open)?,
            }
        }
        while let Some(((due, _), (generation, _))) = state.invites.first_key_value()
            && *due <= state.now
            && sink.can_accept_join(*generation)
        {
            let (_, (g, r)) = state.invites.pop_first().expect("due invite");
            sink.join(g, r)?;
        }
        Ok(())
    }
}
impl PlatformAdapter for MockPlatformAdapter {
    fn provider(&self) -> String {
        self.provider.clone()
    }
    fn account_clock(&self) -> std::sync::Arc<std::sync::atomic::AtomicU64> {
        self.clock.clone()
    }
    fn capabilities(&self) -> PlatformCapabilities {
        let c = self.state.borrow().status;
        PlatformCapabilities {
            identity: c,
            achievements: c,
            presence: c,
            lobby: c,
            cloud: c,
            overlay: CapabilityStatus::Available,
        }
    }
    fn identity(&mut self) -> Option<&mut dyn UserIdentityService> {
        Some(self)
    }
    fn achievements(&mut self) -> Option<&mut dyn AchievementService> {
        Some(self)
    }
    fn presence(&mut self) -> Option<&mut dyn PresenceService> {
        Some(self)
    }
    fn lobby(&mut self) -> Option<&mut dyn LobbyService> {
        Some(self)
    }
    fn cloud(&mut self) -> Option<&mut dyn CloudStorageService> {
        Some(self)
    }
}
impl UserIdentityService for MockPlatformAdapter {
    fn refresh(&mut self, id: PlatformRequestId) -> Result<(), PlatformError> {
        let identity = format!("player-{}", id.account_generation);
        self.state
            .borrow_mut()
            .reply(id, Ok(PlatformResponse::Identity(identity)));
        Ok(())
    }
}
impl AchievementService for MockPlatformAdapter {
    fn unlock(&mut self, id: PlatformRequestId, key: AchievementKey) -> Result<(), PlatformError> {
        let mut s = self.state.borrow_mut();
        s.attempts += 1;
        s.unlocks.insert(key);
        s.reply(id, Ok(PlatformResponse::Unlocked(true)));
        Ok(())
    }
    fn query(&mut self, id: PlatformRequestId, key: AchievementKey) -> Result<(), PlatformError> {
        let mut s = self.state.borrow_mut();
        let unlocked = s.unlocks.contains(&key);
        s.reply(id, Ok(PlatformResponse::Unlocked(unlocked)));
        Ok(())
    }
}
impl LobbyService for MockPlatformAdapter {
    fn invite(&mut self, id: PlatformRequestId, _: String, _: String) -> Result<(), PlatformError> {
        self.state
            .borrow_mut()
            .reply(id, Ok(PlatformResponse::Done));
        Ok(())
    }
}
impl PresenceService for MockPlatformAdapter {
    fn update(&mut self, id: PlatformRequestId, p: UpdatePresence) -> Result<(), PlatformError> {
        let mut s = self.state.borrow_mut();
        s.presence.insert(p.user, p.status);
        s.reply(id, Ok(PlatformResponse::Done));
        Ok(())
    }
}
impl CloudStorageService for MockPlatformAdapter {
    fn submit(
        &mut self,
        id: PlatformRequestId,
        request: CloudRequest,
    ) -> Result<(), PlatformError> {
        let mut s = self.state.borrow_mut();
        request.validate()?;
        let generation = id.account_generation;
        let reply = match request {
            CloudRequest::Get { slot } => {
                let (etag, mut bytes) = s
                    .cloud
                    .get(&(generation, slot))
                    .map(|(v, b)| (Some(v.to_string()), b.clone()))
                    .unwrap_or_default();
                if std::mem::take(&mut s.corrupt)
                    && let Some(b) = &mut bytes
                {
                    b.push(0xff)
                }
                Ok(PlatformResponse::Cloud { etag, bytes })
            }
            CloudRequest::Put {
                slot,
                expected_etag,
                bytes,
            } => {
                let key = (generation, slot);
                if std::mem::take(&mut s.edit) {
                    let v = s.cloud.entry(key.clone()).or_default();
                    v.0 += 1;
                    v.1 = Some(b"remote edit".to_vec())
                }
                let current = s.cloud.get(&key).map(|(v, _)| *v);
                if current.map(|v| v.to_string()) != expected_etag {
                    Err(PlatformError::Conflict)
                } else {
                    let v = current.unwrap_or_default() + 1;
                    s.cloud.insert(key, (v, bytes));
                    Ok(PlatformResponse::Cloud {
                        etag: Some(v.to_string()),
                        bytes: None,
                    })
                }
            }
        };
        s.reply(id, reply);
        Ok(())
    }
}
