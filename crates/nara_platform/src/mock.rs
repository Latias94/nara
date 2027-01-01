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
    // A callback predating generation zero has no representable request ID.
    Stale,
    Overlay(u64, bool),
    Invite(u64, JoinRequest),
}
type RemoteObject = (u64, Option<Vec<u8>>);

#[derive(Default)]
struct State {
    now: u64,
    sequence: u64,
    generation: u64,
    status: CapabilityStatus,
    events: [BTreeMap<(u64, u64), Callback>; 3],
    cursor: usize,
    delay: u64,
    duplicates: u32,
    drop_next: bool,
    corrupt: bool,
    edit: bool,
    stale: bool,
    unlocks: BTreeSet<(u64, AchievementKey)>,
    attempts: u64,
    cloud: BTreeMap<(u64, String), RemoteObject>,
    presence: BTreeMap<String, String>,
}
impl State {
    fn next_callback_key(&mut self) -> (u64, u64) {
        self.sequence = self
            .sequence
            .checked_add(1)
            .expect("mock callback sequence exhausted");
        (self.now.saturating_add(self.delay), self.sequence)
    }
    fn schedule(&mut self, event: Callback) {
        let key = self.next_callback_key();
        let queue = match event {
            Callback::Complete(..) | Callback::Stale => 0,
            Callback::Overlay(..) => 1,
            Callback::Invite(..) => 2,
        };
        self.events[queue].insert(key, event);
    }
    fn reply(
        &mut self,
        mut id: PlatformRequestId,
        result: Result<PlatformResponse, PlatformError>,
    ) {
        let duplicates = std::mem::take(&mut self.duplicates);
        let stale = std::mem::take(&mut self.stale);
        if std::mem::take(&mut self.drop_next) {
            return;
        }
        let callback = if stale && id.account_generation == 0 {
            Callback::Stale
        } else {
            if stale {
                id.account_generation -= 1;
            }
            Callback::Complete(id, result)
        };
        for _ in 0..=duplicates {
            self.schedule(callback.clone());
        }
    }
}
#[derive(Clone)]
pub struct MockPlatformAdapter {
    provider: String,
    state: Rc<RefCell<State>>,
    clock: crate::AccountClock,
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
        self.clock.switch(|generation| {
            let mut s = self.state.borrow_mut();
            s.generation = generation;
            s.presence.clear();
        });
    }
    pub fn physical_attempts(&self) -> u64 {
        self.state.borrow().attempts
    }
    pub fn logical_unlocks(&self, key: &AchievementKey) -> u64 {
        let state = self.state.borrow();
        u64::from(state.unlocks.contains(&(state.generation, key.clone())))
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
            InviteReceived(r) => s.schedule(Callback::Invite(g, r)),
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
        // Preserve due order per kind and rotate even across one-event polls.
        // A blocked kind cannot consume another kind's reserved capacity.
        let mut blocked = 0;
        let mut result = Ok(());
        while sink.remaining() > 0 && blocked < state.events.len() {
            let index = state.cursor;
            state.cursor = (index + 1) % state.events.len();
            blocked += 1;
            let Some(((due, _), callback)) = state.events[index].first_key_value() else {
                continue;
            };
            if *due > state.now {
                continue;
            }
            let (generation, delivery) = match callback {
                Callback::Complete(id, r) => {
                    (id.account_generation, sink.complete(id.clone(), r.clone()))
                }
                Callback::Stale => {
                    sink.queues.stats.stale_callbacks += 1;
                    (0, Ok(()))
                }
                Callback::Overlay(g, open) => (*g, sink.overlay(*g, "player".into(), *open)),
                Callback::Invite(g, request) => {
                    if !sink.can_accept_join(*g) {
                        continue;
                    }
                    (*g, sink.join(*g, request.clone()))
                }
            };
            if delivery == Err(PlatformError::QueueFull) {
                if generation <= sink.generation {
                    result = delivery;
                }
                continue;
            }
            state.events[index].pop_first();
            delivery?;
            blocked = 0;
        }
        result
    }
}
impl PlatformAdapter for MockPlatformAdapter {
    fn provider(&self) -> String {
        self.provider.clone()
    }
    fn account_clock(&self) -> crate::AccountClock {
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
        s.attempts = s.attempts.saturating_add(1);
        s.unlocks.insert((id.account_generation, key));
        s.reply(id, Ok(PlatformResponse::Unlocked(true)));
        Ok(())
    }
    fn query(&mut self, id: PlatformRequestId, key: AchievementKey) -> Result<(), PlatformError> {
        let mut s = self.state.borrow_mut();
        let unlocked = s.unlocks.contains(&(id.account_generation, key));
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
                if let Some(b) = &mut bytes
                    && std::mem::take(&mut s.corrupt)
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
                    v.0 = v.0.checked_add(1).ok_or(PlatformError::SequenceExhausted)?;
                    v.1 = Some(b"remote edit".to_vec())
                }
                let current = s.cloud.get(&key).map(|(v, _)| *v);
                if current.map(|v| v.to_string()) != expected_etag {
                    Err(PlatformError::Conflict)
                } else {
                    let v = current
                        .unwrap_or_default()
                        .checked_add(1)
                        .ok_or(PlatformError::SequenceExhausted)?;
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

#[test]
fn exhausted_cloud_versions_cannot_wrap_or_replace_the_payload() {
    let mut mock = MockPlatformAdapter::new("store");
    let key = (0, "save".to_owned());
    let object = (u64::MAX, Some(vec![1]));
    mock.state
        .borrow_mut()
        .cloud
        .insert(key.clone(), object.clone());
    for edit in [false, true] {
        if edit {
            mock.inject(MockFault::ConcurrentCloudEdit);
        }
        let request = CloudRequest::Put {
            slot: key.1.clone(),
            expected_etag: Some(u64::MAX.to_string()),
            bytes: Some(vec![2]),
        };
        let id = PlatformCommands::default()
            .try_push("store", 0, PlatformCommand::Cloud(request.clone()))
            .unwrap();
        assert_eq!(
            mock.submit(id, request),
            Err(PlatformError::SequenceExhausted)
        );
        assert_eq!(mock.state.borrow().cloud[&key], object);
    }
}
