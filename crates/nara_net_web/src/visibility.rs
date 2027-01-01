//! A fallback attempt owns the sole strong reference. Visibility callbacks
//! cannot keep its Worker alive or address a replacement with the same inner ID.
use nara_net::reelback_core::*;
use std::{
    cell::RefCell,
    rc::{Rc, Weak},
};

pub(crate) trait Visible: ClientTransport {
    fn visibility(&mut self, hidden: bool, now: Timestamp);
    fn resync(&mut self) -> bool;
}

#[derive(Clone)]
pub struct BrowserVisibilityHandle {
    id: u64,
    driver: Weak<RefCell<dyn Visible>>,
    page: Weak<RefCell<Page>>,
}

impl BrowserVisibilityHandle {
    fn active_page(&self) -> Option<BrowserVisibility> {
        let page = self.page.upgrade()?;
        let current = page
            .borrow_mut()
            .live_attempts()
            .last()
            .is_some_and(|handle| handle.id == self.id);
        (current && self.driver.strong_count() != 0).then_some(BrowserVisibility(page))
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
            if hidden {
                driver.borrow_mut().resync();
            }
            driver.borrow_mut().visibility(hidden, now);
        }
    }

    pub fn take_foreground_resync_needed(&self) -> bool {
        self.active_page()
            .is_some_and(|page| page.take_foreground_resync_needed())
    }
}

#[derive(Default)]
struct Page {
    // The newest live attempt owns the active handle during a race; Reelback
    // disconnects all losers on selection, exposing the sole winner regardless of dial order.
    attempts: Vec<BrowserVisibilityHandle>,
    hidden_since: Option<Timestamp>,
    interval: u64,
    consumed: Option<u64>,
    next_id: u64,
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
    /// Prefer this entry point for page-level DOM listeners so racing attempts stay synchronized.
    pub fn set_visibility(&self, hidden: bool, now: Timestamp) {
        let attempts = {
            let mut page = self.0.borrow_mut();
            if hidden == page.hidden_since.is_some() {
                return;
            }
            if hidden {
                page.interval = page.interval.wrapping_add(1);
                page.hidden_since = Some(now);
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

    /// Drain foreground-resync flags across every live attempt and return `true` at most once
    /// per hidden-to-visible interval.
    pub fn take_foreground_resync_needed(&self) -> bool {
        let (interval, attempts) = {
            let mut page = self.0.borrow_mut();
            if page.hidden_since.is_some() {
                return false;
            }
            (page.interval, page.live_attempts().to_vec())
        };
        let mut any_needed = false;
        for attempt in attempts {
            if let Some(driver) = attempt.driver.upgrade() {
                any_needed |= driver.borrow_mut().resync();
            }
        }
        if !any_needed {
            return false;
        }
        let mut page = self.0.borrow_mut();
        page.interval == interval && page.consumed.replace(interval) != Some(interval)
    }

    pub(crate) fn bind(&self, driver: impl Visible + 'static) -> Box<dyn ClientTransport> {
        let driver: Rc<RefCell<dyn Visible>> = Rc::new(RefCell::new(driver));
        let (handle, hidden_since) = {
            let mut page = self.0.borrow_mut();
            page.live_attempts();
            page.next_id = page.next_id.wrapping_add(1);
            let handle = BrowserVisibilityHandle {
                id: page.next_id,
                driver: Rc::downgrade(&driver),
                page: Rc::downgrade(&self.0),
            };
            page.attempts.push(handle.clone());
            (handle, page.hidden_since)
        };
        if let Some(since) = hidden_since {
            handle.notify(true, since);
        }
        Box::new(Attempt(driver, handle))
    }
}

struct Attempt(Rc<RefCell<dyn Visible>>, BrowserVisibilityHandle);

impl Attempt {
    fn retire(&self) {
        if let Some(page) = self.1.page.upgrade() {
            page.borrow_mut()
                .attempts
                .retain(|handle| handle.id != self.1.id);
        }
    }
}

impl Drop for Attempt {
    fn drop(&mut self) {
        self.retire();
    }
}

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
        self.retire();
        self.0.borrow_mut().disconnect(reason)
    }
    fn flush(&mut self, now: Timestamp) {
        self.0.borrow_mut().flush(now)
    }
    // Intentionally keep `ClientTransport::take_resync_needed` as `false` (default):
    // `FallbackTransportDriver::poll_connected`/`poll_racing` drains that one-shot getter into
    // a private field unreachable through `FramedEndpoint`. `BrowserVisibility` is the sole SSOT
    // owner of visibility transitions and foreground resync consumption.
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
    use std::cell::Cell;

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
        pending: Rc<Cell<bool>>,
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
            if visible {
                self.pending.set(true);
            }
        }
        fn take_resync_needed(&mut self) -> bool {
            self.pending.replace(false)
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
    fn poll_after_foreground_transition_preserves_resync_and_late_race_signal() {
        let page = BrowserVisibility::default();
        let mut servers = [0, 1]
            .map(|_| InMemoryServerDriver::new(Default::default(), SequentialAuthHook::default()));
        let connectors = servers.each_ref().map(InMemoryServerDriver::connector);
        let observed = [0, 1].map(|_| Rc::new(Cell::new(None)));
        let pending = [0, 1].map(|_| Rc::new(Cell::new(false)));
        let policy = ReconnectPolicy::default();
        let stagger = policy.stagger_delay_us.unwrap() / 1000;
        let candidates = ["webtransport", "websocket"].map(|name| CandidateSpec::new(name, 5000));
        let fallback = FallbackTransportDriver::new(candidates.into(), policy, |index: usize| {
            Ok(page.bind(Probe {
                client: connectors[index].connect_local_client(vec![]),
                page: page.clone(),
                observed: observed[index].clone(),
                pending: pending[index].clone(),
            }))
        })
        .unwrap();
        let mut driver = ClientAsDriver::new(fallback);
        assert!(poll(&mut driver, 0).is_empty());
        let first = page.active().unwrap();
        page.set_visibility(true, Timestamp(1));
        assert!(poll(&mut driver, stagger).is_empty());
        let second = page.active().unwrap();
        assert_eq!(observed[1].get(), Some((false, Timestamp(1))));
        // Foreground transition before promotion + late signal on candidate 0 only.
        page.set_visibility(false, Timestamp::from_millis(stagger + 1));
        pending[1].set(false);
        pending[0].set(true);
        // Polling during racing->connected promotion must NOT steal BrowserVisibility's resync flag.
        poll(&mut servers[0], stagger + 2);
        assert!(matches!(
            poll(&mut driver, stagger + 2).as_slice(),
            [TransportEvent::Connected { .. }]
        ));
        assert!(first.is_active());
        assert!(!second.is_active());
        assert!(page.take_foreground_resync_needed());
        assert!(!page.take_foreground_resync_needed());
        // Connected polling before take_foreground_resync_needed must also preserve resync.
        page.set_visibility(true, Timestamp::from_millis(stagger + 3));
        page.set_visibility(false, Timestamp::from_millis(stagger + 4));
        assert!(poll(&mut driver, stagger + 5).is_empty());
        assert!(page.take_foreground_resync_needed());
        assert!(!page.take_foreground_resync_needed());
    }

    #[test]
    fn late_worker_signal_on_non_newest_racing_attempt_is_drained_immediately() {
        let page = BrowserVisibility::default();
        let mut servers = [0, 1]
            .map(|_| InMemoryServerDriver::new(Default::default(), SequentialAuthHook::default()));
        let observed = [0, 1].map(|_| Rc::new(Cell::new(None)));
        let pending = [0, 1].map(|_| Rc::new(Cell::new(false)));
        let _wt = page.bind(Probe {
            client: servers[0].connect_local_client(vec![]),
            page: page.clone(),
            observed: observed[0].clone(),
            pending: pending[0].clone(),
        });
        let _ws = page.bind(Probe {
            client: servers[1].connect_local_client(vec![]),
            page: page.clone(),
            observed: observed[1].clone(),
            pending: pending[1].clone(),
        });
        page.set_visibility(true, Timestamp(10));
        page.set_visibility(false, Timestamp(20));
        // Only candidate 0 receives a late Worker HiddenCoalesced while candidate 1 is newest.
        pending[0].set(true);
        pending[1].set(false);
        assert!(page.take_foreground_resync_needed());
        assert!(!pending[0].get());
        // Dropping candidate 1 promotes candidate 0 without re-firing resync.
        drop(_ws);
        assert!(!page.take_foreground_resync_needed());
    }

    #[test]
    fn repeated_hidden_events_and_disconnect_do_not_rearm_the_worker() {
        let mut server =
            InMemoryServerDriver::new(Default::default(), SequentialAuthHook::default());
        let page = BrowserVisibility::default();
        let mut driver = page.bind(server.connect_local_client(vec![]));
        poll(&mut server, 0);
        let handle = page.active().unwrap();
        page.set_visibility(true, Timestamp(10));
        page.set_visibility(true, Timestamp(20));
        driver.flush(Timestamp(21));
        assert_eq!(poll(&mut server, 1).len(), 1);
        assert_eq!(page.0.borrow().hidden_since, Some(Timestamp(10)));
        driver.disconnect(DisconnectReason::LocalClose(0));
        assert!(!handle.is_active());
        handle.set_visibility(false, Timestamp(30));
        assert_eq!(page.0.borrow().hidden_since, Some(Timestamp(10)));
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
    fn racing_attempts_share_one_foreground_receipt_before_selection() {
        let mut servers = [0, 1]
            .map(|_| InMemoryServerDriver::new(Default::default(), SequentialAuthHook::default()));
        let page = BrowserVisibility::default();
        let bind = |server: &mut InMemoryServerDriver| {
            let client = server.connect_local_client(vec![]);
            let session = client.session_id();
            let driver = page.bind(client);
            poll(server, 0);
            (driver, session)
        };
        let (_wt, first) = bind(&mut servers[0]);
        let winner = page.active().unwrap();
        let (mut ws, second) = bind(&mut servers[1]);
        page.set_visibility(true, Timestamp::ZERO);
        let shown = Timestamp::from_millis(10_000);
        page.set_visibility(false, shown);
        for (server, session) in servers.iter_mut().zip([first, second]) {
            server
                .try_send(session, OutboundMessage::reliable_ordered(vec![1]), shown)
                .unwrap();
            server.flush(shown);
        }
        assert!(page.take_foreground_resync_needed());
        ws.disconnect(DisconnectReason::LocalClose(0));
        assert!(winner.is_active());
        assert!(!page.take_foreground_resync_needed());
        assert!(!winner.driver.upgrade().unwrap().borrow_mut().resync());
    }

    #[test]
    fn first_dial_winning_a_staggered_race_keeps_visibility_and_resync() {
        let mut wt = InMemoryServerDriver::new(Default::default(), SequentialAuthHook::default());
        let ws = InMemoryServerDriver::new(Default::default(), SequentialAuthHook::default());
        let connectors = [wt.connector(), ws.connector()];
        let page = BrowserVisibility::default();
        let policy = ReconnectPolicy {
            stagger_delay_us: Some(1000),
            ..ReconnectPolicy::no_reconnect()
        };
        let fallback = FallbackTransportDriver::new(specs(), policy, |index: usize| {
            Ok(page.bind(connectors[index].connect_local_client(vec![])))
        })
        .unwrap();
        let mut endpoint = FramedEndpoint::wrap(ClientAsDriver::new(fallback), Default::default());
        assert!(poll(&mut endpoint, 0).is_empty());
        let first = page.active().unwrap();
        assert!(poll(&mut endpoint, 1).is_empty());
        let second = page.active().unwrap();
        assert!(!first.is_active());
        let events = poll(&mut wt, 1);
        let [TransportEvent::Connected { session, .. }] = events.as_slice() else {
            panic!("expected first transport to connect");
        };
        assert!(matches!(
            poll(&mut endpoint, 2).as_slice(),
            [TransportEvent::Connected { .. }]
        ));
        assert!(first.is_active());
        assert!(!second.is_active());
        page.set_visibility(true, Timestamp(3000));
        second.set_visibility(false, Timestamp(4000));
        assert_eq!(page.0.borrow().hidden_since, Some(Timestamp(3000)));
        endpoint.flush(Timestamp(5000));
        assert!(
            matches!(poll(&mut wt,5).as_slice(),[TransportEvent::Message(m)] if m.payload.as_ref()==[1])
        );
        wt.try_send(
            *session,
            OutboundMessage::reliable_ordered(vec![1]),
            Timestamp(6000),
        )
        .unwrap();
        wt.flush(Timestamp(6000));
        assert!(!page.take_foreground_resync_needed());
        page.set_visibility(false, Timestamp(7000));
        assert!(page.take_foreground_resync_needed());
        assert!(!first.take_foreground_resync_needed());
        drop(endpoint);
        assert!(page.0.borrow().attempts.is_empty());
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
