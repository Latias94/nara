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
            .borrow()
            .active
            .as_ref()
            .is_some_and(|h| Rc::ptr_eq(&h.delivered, &self.delivered));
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
    active: Option<BrowserVisibilityHandle>,
    hidden_since: Option<Timestamp>,
}
#[derive(Clone, Default)]
pub struct BrowserVisibility(Rc<RefCell<Page>>);
impl BrowserVisibility {
    pub fn active(&self) -> Option<BrowserVisibilityHandle> {
        self.0
            .borrow()
            .active
            .clone()
            .filter(BrowserVisibilityHandle::is_active)
    }
    /// Use for page-level notifications, including while reconnecting.
    pub fn set_visibility(&self, hidden: bool, now: Timestamp) {
        let mut page = self.0.borrow_mut();
        if hidden {
            page.hidden_since.get_or_insert(now);
        } else {
            page.hidden_since = None;
        }
        if let Some(active) = &page.active {
            active.notify(hidden, now);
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
        let mut page = self.0.borrow_mut();
        if let Some(since) = page.hidden_since {
            handle.notify(true, since);
        }
        page.active = Some(handle);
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
