//! A fallback attempt owns the sole strong reference. Visibility callbacks
//! cannot keep its Worker alive or address a replacement with the same inner ID.
use nara_net::reelback_core::*;
use std::{
    cell::{Cell, RefCell},
    rc::{Rc, Weak},
};

pub(crate) trait Visible: ClientTransport {
    fn visibility(&mut self, hidden: bool, now: Timestamp);
    fn resync(&mut self) -> bool;
}
#[derive(Clone)]
pub struct BrowserVisibilityHandle {
    driver: Weak<RefCell<dyn Visible>>,
    page: Weak<RefCell<Page>>,
    delivered: Rc<Cell<bool>>,
}
impl BrowserVisibilityHandle {
    fn active_page(&self) -> Option<BrowserVisibility> {
        let page = self.page.upgrade()?;
        let current = page
            .borrow_mut()
            .live_attempts()
            .last()
            .is_some_and(|handle| self.driver.ptr_eq(&handle.driver));
        current.then_some(BrowserVisibility(page))
    }
    pub fn is_active(&self) -> bool {
        self.active_page().is_some()
    }
    pub fn set_visibility(&self, hidden: bool, now: Timestamp) {
        if let Some(page) = self.active_page() {
            page.set_visibility(hidden, now);
        }
    }
    fn notify(&self, hidden: bool, now: Timestamp) {
        if let Some(driver) = self.driver.upgrade() {
            // Drain late Worker notices before beginning another hidden interval.
            if hidden && self.delivered.replace(false) {
                driver.borrow_mut().resync();
            }
            driver.borrow_mut().visibility(hidden, now);
        }
    }
    pub fn take_foreground_resync_needed(&self) -> bool {
        // Always drain late Worker signals while visible, even after a threshold receipt.
        if self
            .active_page()
            .is_none_or(|page| page.0.borrow().hidden_since.is_some())
            || !self
                .driver
                .upgrade()
                .is_some_and(|d| d.borrow_mut().resync())
        {
            return false;
        }
        !self.delivered.replace(true)
    }
}
#[derive(Default)]
struct Page {
    attempts: Vec<BrowserVisibilityHandle>,
    hidden_since: Option<Timestamp>,
}
impl Page {
    fn live_attempts(&mut self) -> &[BrowserVisibilityHandle] {
        self.attempts
            .retain(|handle| handle.driver.strong_count() != 0);
        &self.attempts
    }
}
#[derive(Clone, Default)]
pub struct BrowserVisibility(Rc<RefCell<Page>>);
impl BrowserVisibility {
    /// The newest live writer during a race, then the sole surviving winner.
    pub fn active(&self) -> Option<BrowserVisibilityHandle> {
        self.0.borrow_mut().live_attempts().last().cloned()
    }
    /// Forward `document.hidden` to every live attempt, including during reconnect.
    /// `hidden = true` is the inverse of `ClientTransport::notify_visibility(visible, now)`.
    pub fn set_visibility(&self, hidden: bool, now: Timestamp) {
        let attempts = {
            let mut page = self.0.borrow_mut();
            if hidden {
                page.hidden_since.get_or_insert(now);
            } else {
                page.hidden_since = None;
            }
            page.live_attempts().to_vec()
        };
        // Driver callbacks may inspect the page while handling the notification.
        for attempt in attempts {
            attempt.notify(hidden, now);
        }
    }
    pub fn take_foreground_resync_needed(&self) -> bool {
        self.active()
            .is_some_and(|active| active.take_foreground_resync_needed())
    }
    pub(crate) fn bind(&self, driver: impl Visible + 'static) -> Box<dyn ClientTransport> {
        let driver: Rc<RefCell<dyn Visible>> = Rc::new(RefCell::new(driver));
        let handle = BrowserVisibilityHandle {
            driver: Rc::downgrade(&driver),
            page: Rc::downgrade(&self.0),
            delivered: Rc::new(Cell::new(false)),
        };
        let hidden_since = {
            let mut page = self.0.borrow_mut();
            page.live_attempts();
            page.attempts.push(handle.clone());
            page.hidden_since
        };
        if let Some(since) = hidden_since {
            handle.notify(true, since);
        }
        Box::new(Attempt(driver))
    }
}
struct Attempt(Rc<RefCell<dyn Visible>>);
impl ClientTransport for Attempt {
    fn poll_client(
        &mut self,
        now: Timestamp,
        events: &mut Vec<ClientTransportEvent>,
        budget: PollBudget,
    ) -> PollOutcome {
        self.0.borrow_mut().poll_client(now, events, budget)
    }
    fn try_send(
        &mut self,
        message: OutboundMessage,
        now: Timestamp,
    ) -> Result<(), RejectedMessage> {
        self.0.borrow_mut().try_send(message, now)
    }
    fn disconnect(&mut self, reason: DisconnectReason) {
        self.0.borrow_mut().disconnect(reason)
    }
    fn flush(&mut self, now: Timestamp) {
        self.0.borrow_mut().flush(now)
    }
    fn notify_visibility(&mut self, visible: bool, now: Timestamp) {
        self.0.borrow_mut().notify_visibility(visible, now);
    }
    fn take_resync_needed(&mut self) -> bool {
        self.0.borrow_mut().take_resync_needed()
    }
    fn capabilities(&self) -> Option<TransportCapabilities> {
        self.0.borrow().capabilities()
    }
    fn payload_limits(&self) -> Option<PayloadLimits> {
        self.0.borrow().payload_limits()
    }
    fn telemetry(&self, now: Timestamp) -> Option<TransportTelemetry> {
        self.0.borrow().telemetry(now)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nara_net::drivers::FramedEndpoint;

    impl Visible for InMemoryClientDriver {
        fn visibility(&mut self, hidden: bool, now: Timestamp) {
            self.try_send(OutboundMessage::reliable_ordered(vec![hidden as u8]), now)
                .unwrap();
        }
        fn resync(&mut self) -> bool {
            let mut events = vec![];
            let _ = self.poll_client(Timestamp::ZERO, &mut events, PollBudget::default());
            events
                .iter()
                .any(|event| matches!(event, ClientTransportEvent::Message { .. }))
        }
    }
    struct Probe {
        client: InMemoryClientDriver,
        page: BrowserVisibility,
        observed: Rc<Cell<Option<(bool, Timestamp)>>>,
        pending: bool,
    }
    impl ClientTransport for Probe {
        fn poll_client(
            &mut self,
            now: Timestamp,
            events: &mut Vec<ClientTransportEvent>,
            budget: PollBudget,
        ) -> PollOutcome {
            self.client.poll_client(now, events, budget)
        }
        fn try_send(
            &mut self,
            message: OutboundMessage,
            now: Timestamp,
        ) -> Result<(), RejectedMessage> {
            self.client.try_send(message, now)
        }
        fn disconnect(&mut self, reason: DisconnectReason) {
            self.client.disconnect(reason);
        }
        fn flush(&mut self, now: Timestamp) {
            self.client.flush(now);
        }
        fn capabilities(&self) -> Option<TransportCapabilities> {
            self.client.capabilities()
        }
        fn payload_limits(&self) -> Option<PayloadLimits> {
            self.client.payload_limits()
        }
        fn telemetry(&self, now: Timestamp) -> Option<TransportTelemetry> {
            self.client.telemetry(now)
        }
        fn notify_visibility(&mut self, visible: bool, now: Timestamp) {
            // Reenter the page, including during initial hidden replay in bind.
            assert!(self.page.active().is_some());
            self.observed.set(Some((visible, now)));
            self.pending = visible;
        }
        fn take_resync_needed(&mut self) -> bool {
            std::mem::take(&mut self.pending)
        }
    }
    impl Visible for Probe {
        fn visibility(&mut self, hidden: bool, now: Timestamp) {
            self.notify_visibility(!hidden, now);
        }
        fn resync(&mut self) -> bool {
            self.take_resync_needed()
        }
    }

    #[test]
    fn attempt_forwards_visible_flag_timestamp_and_one_shot_resync() {
        let page = BrowserVisibility::default();
        let server = InMemoryServerDriver::new(Default::default(), SequentialAuthHook::default());
        let observed = Rc::new(Cell::new(None));
        let mut attempt = page.bind(Probe {
            client: server.connect_local_client(vec![]),
            page: page.clone(),
            observed: observed.clone(),
            pending: false,
        });
        for visible in [false, true] {
            let now = Timestamp(42 + u64::from(visible));
            attempt.notify_visibility(visible, now);
            assert_eq!(observed.get(), Some((visible, now)));
            assert_eq!(attempt.take_resync_needed(), visible);
            assert!(!attempt.take_resync_needed());
        }
    }

    #[test]
    fn first_candidate_wins_after_default_stagger_and_keeps_page_visibility() {
        let page = BrowserVisibility::default();
        let mut servers = [0, 1]
            .map(|_| InMemoryServerDriver::new(Default::default(), SequentialAuthHook::default()));
        let connectors = servers.each_ref().map(InMemoryServerDriver::connector);
        let observed = [0, 1].map(|_| Rc::new(Cell::new(None)));
        let policy = ReconnectPolicy::default();
        let stagger = policy.stagger_delay_us.unwrap() / 1000;
        let candidates = ["webtransport", "websocket"].map(|name| CandidateSpec::new(name, 5000));
        let fallback = FallbackTransportDriver::new(candidates.into(), policy, |index: usize| {
            Ok(page.bind(Probe {
                client: connectors[index].connect_local_client(vec![]),
                page: page.clone(),
                observed: observed[index].clone(),
                pending: false,
            }))
        })
        .unwrap();
        let mut driver = ClientAsDriver::new(fallback);
        assert!(poll(&mut driver, 0).is_empty());
        let first = page.active().unwrap();
        page.set_visibility(true, Timestamp(1));
        assert_eq!(observed[1].get(), None);
        assert!(poll(&mut driver, stagger).is_empty());
        let second = page.active().unwrap();
        assert_eq!(observed[1].get(), Some((false, Timestamp(1))));
        let hidden = Timestamp::from_millis(stagger);
        page.set_visibility(true, hidden);
        for signal in &observed {
            assert_eq!(signal.get(), Some((false, hidden)));
        }
        // Only the first server accepts the queued handshake.
        poll(&mut servers[0], stagger + 1);
        assert!(matches!(
            poll(&mut driver, stagger + 1).as_slice(),
            [TransportEvent::Connected { .. }]
        ));
        assert!(page.active().is_some());
        assert!(first.is_active());
        assert!(!second.is_active());
        assert_eq!(page.0.borrow().attempts.len(), 1);
        let foreground = Timestamp::from_millis(stagger + 2);
        page.set_visibility(false, foreground);
        assert_eq!(observed[0].get(), Some((true, foreground)));
        assert_eq!(observed[1].get(), Some((false, hidden)));
        assert!(page.take_foreground_resync_needed());
        assert!(!page.take_foreground_resync_needed());
        drop(driver);
        assert!(!page.take_foreground_resync_needed());
        assert!(page.0.borrow().attempts.is_empty());
    }

    #[test]
    fn handle_visibility_survives_rebind_and_old_writer_is_retired() {
        let mut server =
            InMemoryServerDriver::new(Default::default(), SequentialAuthHook::default());
        let page = BrowserVisibility::default();
        let mut connect = || {
            let client = server.connect_local_client(vec![]);
            assert!(poll(&mut server, 0).iter().any(|e| matches!(e, TransportEvent::Connected { session, .. } if *session == client.session_id())));
            page.bind(client)
        };
        let _old_driver = connect();
        let old = page.active().unwrap();
        old.set_visibility(true, Timestamp(7));
        let _new_driver = connect();
        assert!(!old.is_active());
        old.set_visibility(false, Timestamp(9));
        assert_eq!(page.0.borrow().hidden_since, Some(Timestamp(7)));
        let new = page.active().unwrap();
        assert_eq!(
            new.active_page().unwrap().0.borrow().hidden_since,
            Some(Timestamp(7))
        );
        new.set_visibility(false, Timestamp(10));
        assert_eq!(page.0.borrow().hidden_since, None);
    }
    #[test]
    fn foreground_receipt_groups_threshold_and_late_worker_ticks() {
        let mut server =
            InMemoryServerDriver::new(Default::default(), SequentialAuthHook::default());
        let page = BrowserVisibility::default();
        let client = server.connect_local_client(vec![]);
        let id = client.session_id();
        let _driver = page.bind(client);
        poll(&mut server, 0);
        let mut notify = || {
            server
                .try_send(
                    id,
                    OutboundMessage::reliable_ordered(vec![1]),
                    Timestamp::ZERO,
                )
                .unwrap();
            server.flush(Timestamp::ZERO);
        };
        let handle = page.active().unwrap();
        for threshold in [true, false, true] {
            handle.set_visibility(true, Timestamp(0));
            page.set_visibility(false, Timestamp(if threshold { 1000 } else { 1 }));
            if threshold {
                notify();
            }
            assert_eq!(handle.take_foreground_resync_needed(), threshold);
            assert!(!page.take_foreground_resync_needed());
            // HiddenCoalesced arrives after the visibility handler returned.
            notify();
            assert_eq!(page.take_foreground_resync_needed(), !threshold);
            handle.set_visibility(false, Timestamp(2000));
            notify();
            assert!(!handle.take_foreground_resync_needed());
            // No intervening take before the next hidden transition.
            notify();
        }
    }
    fn poll(driver: &mut impl TransportDriver, ms: u64) -> Vec<TransportEvent> {
        let mut out = vec![];
        let _ = driver.poll(Timestamp::from_millis(ms), &mut out, Default::default());
        out
    }
    fn specs() -> Vec<CandidateSpec> {
        vec![
            CandidateSpec::new("webtransport", 5),
            CandidateSpec::new("websocket", 5),
        ]
    }
    #[test]
    fn rejected_auth_is_terminal_even_at_attempt_timeout() {
        let mut server = InMemoryServerDriver::new(Default::default(), |_: &[u8]| Err(401));
        let connector = server.connector();
        let visibility = BrowserVisibility::default();
        let dials = Cell::new(0);
        let fallback =
            FallbackTransportDriver::new(specs(), ReconnectPolicy::default(), |index: usize| {
                assert_eq!(index, 0, "must not dial WS");
                dials.set(dials.get() + 1);
                Ok(visibility.bind(connector.connect_local_client(vec![])))
            })
            .unwrap();
        let mut endpoint = FramedEndpoint::wrap(ClientAsDriver::new(fallback), Default::default());
        // Keep the synchronous in-memory handshake queued until the deadline.
        let _ = endpoint.poll(
            Timestamp::ZERO,
            &mut vec![],
            PollBudget {
                max_events: 0,
                max_bytes: 0,
            },
        );
        let attempt = visibility.active().unwrap();
        poll(&mut server, 1);
        assert!(matches!(
            poll(&mut endpoint, 6).as_slice(),
            [TransportEvent::Disconnected {
                reason: DisconnectReason::AuthRejected(AuthRejectReason::Custom(401)),
                ..
            }]
        ));
        poll(&mut endpoint, 60_000);
        assert_eq!(dials.get(), 1);
        assert!(!attempt.is_active());
        assert!(visibility.active().is_none());
    }
    #[test]
    fn timed_out_attempt_cannot_signal_the_replacement() {
        let wt = InMemoryServerDriver::new(Default::default(), SequentialAuthHook::default());
        let mut ws = InMemoryServerDriver::new(Default::default(), SequentialAuthHook::default());
        let connectors = [wt.connector(), ws.connector()];
        let page = BrowserVisibility::default();
        let fallback = FallbackTransportDriver::new(
            specs(),
            ReconnectPolicy::no_reconnect(),
            |index: usize| Ok(page.bind(connectors[index].connect_local_client(vec![]))),
        )
        .unwrap();
        let mut endpoint = FramedEndpoint::wrap(ClientAsDriver::new(fallback), Default::default());
        // Keep the synchronous in-memory handshake queued until the deadline.
        let _ = endpoint.poll(
            Timestamp::ZERO,
            &mut vec![],
            PollBudget {
                max_events: 0,
                max_bytes: 0,
            },
        );
        let old = page.active().unwrap();
        let mut events = poll(&mut endpoint, 6);
        poll(&mut ws, 6);
        events.extend(poll(&mut endpoint, 7));
        assert!(matches!(
            events.as_slice(),
            [TransportEvent::Connected { .. }]
        ));
        assert!(!old.is_active());
        assert!(!old.take_foreground_resync_needed());
        old.set_visibility(false, Timestamp(7000));
        let current = page.active().unwrap();
        page.set_visibility(true, Timestamp(8000));
        assert!(!page.take_foreground_resync_needed());
        endpoint.flush(Timestamp(8000));
        assert!(
            matches!(poll(&mut ws,8).as_slice(),[TransportEvent::Message(m)] if m.payload.as_ref()==[1])
        );
        drop(endpoint);
        assert!(!current.is_active());
    }

    #[test]
    fn reconnect_reusing_inner_session_retires_outer_bulk() {
        use nara_net::drivers::BulkAnchor;
        use std::sync::Arc;
        let mut servers = [0, 1]
            .map(|_| InMemoryServerDriver::new(Default::default(), SequentialAuthHook::default()));
        let connectors = servers.each_ref().map(InMemoryServerDriver::connector);
        let page = BrowserVisibility::default();
        let mut dial = 0;
        let policy = ReconnectPolicy {
            initial_backoff_us: 1000,
            max_backoff_us: 1000,
            jitter_permille: 0,
            retry_on_remote_close: true,
            ..Default::default()
        };
        let fallback = FallbackTransportDriver::new(specs(), policy, |_| {
            let driver = connectors[dial].connect_local_client(vec![]);
            dial += 1;
            Ok(page.bind(driver))
        })
        .unwrap();
        let mut endpoint = FramedEndpoint::wrap(ClientAsDriver::new(fallback), Default::default());
        let connected = |events: Vec<TransportEvent>| {
            events
                .into_iter()
                .find_map(|e| match e {
                    TransportEvent::Connected { session, .. } => Some(session),
                    _ => None,
                })
                .unwrap()
        };
        assert!(poll(&mut endpoint, 0).is_empty());
        let inner = connected(poll(&mut servers[0], 0));
        let first = connected(poll(&mut endpoint, 0));
        let attempt = page.active().unwrap();
        let anchor = BulkAnchor {
            transfer_id: 42,
            basis: Default::default(),
            frame: BeforeFrame(1),
        };
        let bytes: Arc<[u8]> = vec![1; 1024].into();
        endpoint.queue_bulk(first, anchor, bytes.clone()).unwrap();
        servers[0].disconnect(inner, DisconnectReason::LocalClose(0));
        assert!(
            matches!(poll(&mut endpoint,1).as_slice(),[TransportEvent::Disconnected{session,..}] if *session==first)
        );
        assert!(!attempt.is_active());
        assert_eq!(endpoint.queued_bulk_bytes(None), 0);
        assert!(poll(&mut endpoint, 3).is_empty());
        assert_eq!(connected(poll(&mut servers[1], 3)), inner);
        let second = connected(poll(&mut endpoint, 3));
        assert_ne!(second, first);
        assert!(endpoint.queue_bulk(first, anchor, bytes.clone()).is_err());
        endpoint.queue_bulk(second, anchor, bytes).unwrap();
        assert_eq!(
            endpoint.send_queued_chunk(second, 42),
            Ok(nara_net::drivers::BulkSendStatus::Completed)
        );
        assert!(
            matches!(poll(&mut servers[1],4).as_slice(),[TransportEvent::Message(m)] if m.session==inner && m.lane==Lane::ReliableBulk)
        );
    }
}
